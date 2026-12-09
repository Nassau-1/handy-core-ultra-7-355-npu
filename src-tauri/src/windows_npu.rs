//! Bundled, explicit Intel NPU backend. Errors never select a different device.
use crate::commands::transcription::NpuLoadStatus;
use log::{info, warn};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

pub const MODEL_ID: &str = "openvino-turbo-int8-npu";
pub const NEMOTRON_MODEL_ID: &str = "nemotron-35-npu-pilot";
pub const NEMOTRON_STREAM_MODEL_ID: &str = "nemotron-35-npu-ten-minute";

pub fn is_nemotron_model(model_id: &str) -> bool {
    matches!(model_id, NEMOTRON_MODEL_ID | NEMOTRON_STREAM_MODEL_ID)
}

pub fn is_npu_model(model_id: &str) -> bool {
    model_id == MODEL_ID || is_nemotron_model(model_id)
}

pub fn nemotron_dir_for(app: &AppHandle, model_id: &str) -> Result<PathBuf, String> {
    if crate::managed::enabled() {
        crate::managed::require_allowed(model_id)?;
        return app
            .path()
            .app_local_data_dir()
            .map(|p| p.join("managed-models").join(crate::managed::payload_id()))
            .map_err(|e| e.to_string());
    }
    let directory = match model_id {
        NEMOTRON_MODEL_ID => "nemotron-npu-pilot",
        NEMOTRON_STREAM_MODEL_ID => "nemotron-npu-streaming",
        _ => return Err("Unknown local Nemotron model".into()),
    };
    app.path()
        .app_local_data_dir()
        .map(|p| p.join(directory))
        .map_err(|e| e.to_string())
}

pub fn nemotron_available_for(app: &AppHandle, model_id: &str) -> bool {
    if crate::managed::enabled() {
        return nemotron_dir_for(app, model_id)
            .is_ok_and(|root| crate::managed::payload_complete(&root))
            && nemotron_worker_for(app, model_id).is_ok_and(|worker| worker.is_file());
    }
    nemotron_dir_for(app, model_id).is_ok_and(|root| {
        let common = [
            "worker/nemotron-npu.exe",
            "artifact/predictor.xml",
            "artifact/predictor.bin",
            "artifact/joint.xml",
            "artifact/joint.bin",
            "artifact/frontend.npz",
            "artifact/metadata.json",
            "tokenizer/tokenizer.json",
            "tokenizer/processor_config.json",
        ];
        let encoders: &[&str] = if model_id == NEMOTRON_STREAM_MODEL_ID {
            &["encoder_stream", "subsampler_first", "subsampler_step"]
        } else {
            &["encoder"]
        };
        common.iter().all(|file| root.join(file).is_file())
            && encoders.iter().all(|name| {
                ["xml", "bin"]
                    .iter()
                    .all(|extension| root.join(format!("artifact/{name}.{extension}")).is_file())
            })
    })
}

fn nemotron_worker_for(app: &AppHandle, model_id: &str) -> Result<PathBuf, String> {
    if crate::managed::enabled() {
        crate::managed::require_allowed(model_id)?;
        app.path()
            .resource_dir()
            .map(|p| p.join("resources/npu/worker/nemotron-npu.exe"))
            .map_err(|e| e.to_string())
    } else {
        nemotron_dir_for(app, model_id).map(|p| p.join("worker/nemotron-npu.exe"))
    }
}
/// Largest single request the NPU worker accepts.
const MAX_AUDIO_SAMPLES: usize = 16_000 * 600;
/// Longest dictation accepted overall; it is transcribed in several requests.
const MAX_TOTAL_SAMPLES: usize = 16_000 * 3600;
/// Look for a quiet cut point within this much audio before each request limit.
const SPLIT_SEARCH_SAMPLES: usize = 16_000 * 40;
const LOAD_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
static WORKER: OnceLock<Mutex<Option<Worker>>> = OnceLock::new();
static READY: AtomicBool = AtomicBool::new(false);
static ACTIVE_LOAD: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);
static LOAD_STATUS: OnceLock<Mutex<Option<NpuLoadStatus>>> = OnceLock::new();

pub fn load_status() -> Option<NpuLoadStatus> {
    LOAD_STATUS
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map(|status| status.clone())
        .unwrap_or(None)
}

fn progress(app: &AppHandle, stage: &str, started: Instant, active: bool, error: Option<&str>) {
    let status = NpuLoadStatus {
        stage: stage.to_string(),
        elapsed_ms: started.elapsed().as_millis().min(u32::MAX as u128) as u32,
        active,
        error: error.map(str::to_string),
    };
    if let Ok(mut stored) = LOAD_STATUS.get_or_init(|| Mutex::new(None)).lock() {
        *stored = Some(status.clone());
    }
    let _ = app.emit("npu-load-progress", status);
}

/// Independent of WORKER: cancellation must be possible while its mutex is busy.
pub fn cancel_load() -> bool {
    if let Ok(active) = ACTIVE_LOAD.lock() {
        if let Some(cancel) = active.as_ref() {
            cancel.store(true, Ordering::Release);
            return true;
        }
    }
    false
}

struct ActiveLoad;
impl Drop for ActiveLoad {
    fn drop(&mut self) {
        if let Ok(mut active) = ACTIVE_LOAD.lock() {
            *active = None;
        }
    }
}

fn slot() -> &'static Mutex<Option<Worker>> {
    WORKER.get_or_init(|| Mutex::new(None))
}

pub fn model_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .resource_dir()
        .map(|p| p.join("resources/npu/model"))
        .map_err(|e| e.to_string())
}

pub fn bundled_model_available(app: &AppHandle) -> bool {
    model_dir(app).is_ok_and(|p| {
        [
            "openvino_encoder_model.xml",
            "openvino_encoder_model.bin",
            "openvino_decoder_model.xml",
            "openvino_decoder_model.bin",
            "generation_config.json",
        ]
        .iter()
        .all(|f| p.join(f).is_file())
    })
}

pub fn is_ready() -> bool {
    READY.load(Ordering::Acquire)
}

struct Worker {
    child: Child,
    max_samples: usize,
    requests: mpsc::Sender<Vec<u8>>,
    responses: mpsc::Receiver<Result<Value, String>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        READY.store(false, Ordering::Release);
        // Do not wait indefinitely if Windows refuses termination.
        if self.child.kill().is_ok() {
            let _ = self.child.wait();
        }
    }
}

impl Worker {
    fn spawn(
        app: &AppHandle,
        model_id: &str,
        cancel: &AtomicBool,
        started: Instant,
    ) -> Result<Self, String> {
        let resources = app.path().resource_dir().map_err(|e| e.to_string())?;
        let nemotron = is_nemotron_model(model_id);
        let exe = if nemotron {
            nemotron_worker_for(app, model_id)?
        } else {
            resources.join("resources/npu/worker/handy-npu-worker.exe")
        };
        if !exe.is_file() {
            return Err("NPU runtime missing. Repair Handy from Company Portal.".into());
        }
        if !(if nemotron {
            nemotron_available_for(app, model_id)
        } else {
            bundled_model_available(app)
        }) {
            if crate::managed::enabled() {
                return Err("The approved model is missing or incomplete. Open Handy and download it from the model setup screen.".into());
            }
            return Err(
                "Bundled NPU runtime/model missing. Repair the installation from Company Portal."
                    .into(),
            );
        }
        let cache = app
            .path()
            .app_local_data_dir()
            .map_err(|e| e.to_string())?
            .join(match model_id {
                NEMOTRON_STREAM_MODEL_ID => "npu-cache/2026.2.1-nemotron-ea30d66-stream64-v1",
                NEMOTRON_MODEL_ID => "npu-cache/2026.2.1-nemotron-ea30d66-4096",
                _ => "npu-cache/2026.2.1-turbo-4929ae83",
            });
        std::fs::create_dir_all(&cache).map_err(|e| e.to_string())?;
        let mut command = Command::new(exe);
        if nemotron {
            let root = nemotron_dir_for(app, model_id)?;
            command
                .arg("--artifact")
                .arg(root.join("artifact"))
                .arg("--model")
                .arg(root.join("tokenizer"))
                .arg("--cache")
                .arg(cache)
                .arg("--worker");
        } else {
            command.args([model_dir(app)?, cache]);
        }
        let mut child = command
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Cannot launch NPU runtime: {e}"))?;
        if let Some(mut stderr) = child.stderr.take() {
            std::thread::spawn(move || {
                let mut buffer = [0u8; 2048];
                let mut logged = 0;
                while let Ok(count) = stderr.read(&mut buffer) {
                    if count == 0 {
                        break;
                    }
                    // Drain continuously, but cap native diagnostics at 64 KiB per worker.
                    let keep = count.min(65536usize.saturating_sub(logged));
                    if keep > 0 {
                        warn!("NPU runtime: {}", String::from_utf8_lossy(&buffer[..keep]));
                        logged += keep;
                    }
                }
            });
        }
        let mut stdin = child.stdin.take().ok_or("Missing worker stdin")?;
        let (requests, frames) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for frame in frames {
                if stdin.write_all(&frame).and_then(|_| stdin.flush()).is_err() {
                    break;
                }
            }
        });
        let stdout = child.stdout.take().ok_or("Missing worker stdout")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let response = line
                    .map_err(|e| e.to_string())
                    .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()));
                if tx.send(response).is_err() {
                    break;
                }
            }
        });
        let mut worker = Self {
            child,
            max_samples: MAX_AUDIO_SAMPLES,
            requests,
            responses: rx,
        };
        let mut stage = "starting".to_string();
        let mut tick = Instant::now();
        let ready = wait_response(&worker.responses, LOAD_TIMEOUT, Some(cancel), |message| {
            if let Some(next) = message
                .and_then(|value| value.get("stage"))
                .and_then(Value::as_str)
            {
                stage = next.to_string();
                info!(
                    "NPU load stage={} elapsed_ms={}",
                    stage,
                    started.elapsed().as_millis()
                );
                tick = Instant::now() - Duration::from_secs(1);
            }
            if tick.elapsed() >= Duration::from_secs(1) {
                progress(app, &stage, started, true, None);
                tick = Instant::now();
            }
        })?;
        if ready.get("ready").and_then(Value::as_bool) != Some(true)
            || ready.get("device").and_then(Value::as_str) != Some("NPU")
        {
            return Err(format!(
                "Intel NPU initialization failed: {}",
                ready
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("invalid device response")
            ));
        }
        worker.max_samples = ready
            .get("max_samples")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0 && *n <= MAX_AUDIO_SAMPLES)
            .unwrap_or(MAX_AUDIO_SAMPLES);
        info!("{} ready: OpenVINO device=NPU (no fallback)", model_id);
        Ok(worker)
    }

    fn response(&self, timeout: Duration) -> Result<Value, String> {
        wait_response(&self.responses, timeout, None, |_| {})
    }

    fn transcribe(&mut self, audio: &[f32], language: Option<&str>) -> Result<String, String> {
        if audio.len() > self.max_samples {
            return Err(format!("This NPU model supports at most {:.1} seconds per dictation; audio was not truncated.", self.max_samples as f64 / 16_000.0));
        }
        let header = json!({"samples": audio.len(), "language": language_token(language), "translate": false});
        let mut frame = header.to_string().into_bytes();
        frame.push(b'\n');
        for sample in audio {
            frame.extend_from_slice(&sample.to_le_bytes());
        }
        // Writing large audio frames must not bypass the inference deadline.
        self.requests
            .send(frame)
            .map_err(|e| format!("NPU worker write failed: {e}"))?;
        let response = self.response(REQUEST_TIMEOUT)?;
        if response.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("NPU inference failed")
                .to_string());
        }
        response
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "NPU worker returned no text".into())
    }
}

fn wait_response(
    responses: &mpsc::Receiver<Result<Value, String>>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    mut on_progress: impl FnMut(Option<&Value>),
) -> Result<Value, String> {
    let started = Instant::now();
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err("NPU model loading cancelled".into());
        }
        let remaining = timeout.checked_sub(started.elapsed()).ok_or(
            "Intel NPU worker timed out; see the NPU runtime diagnostics in the application log",
        )?;
        match responses.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(value) => {
                let value = value?;
                if value.get("stage").is_some() {
                    on_progress(Some(&value));
                } else {
                    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                        return Err("NPU model loading cancelled".into());
                    }
                    return Ok(value);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => on_progress(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(
                "Intel NPU worker exited before replying; see the NPU runtime diagnostics in the application log".into()),
        }
    }
}

fn language_token(language: Option<&str>) -> Option<String> {
    language
        .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_lowercase()))
        .map(|s| format!("<|{s}|>"))
}

pub fn load(app: &AppHandle, model_id: &str) -> Result<(), String> {
    if !is_npu_model(model_id) {
        return Err("Unknown NPU model".into());
    }
    let mut guard = slot().lock().map_err(|_| "NPU worker lock poisoned")?;
    if guard.is_none() {
        let cancel = Arc::new(AtomicBool::new(false));
        *ACTIVE_LOAD
            .lock()
            .map_err(|_| "NPU cancellation lock poisoned")? = Some(cancel.clone());
        let _active_load = ActiveLoad;
        let started = Instant::now();
        progress(app, "starting", started, true, None);
        let result = Worker::spawn(app, model_id, &cancel, started);
        // Serialize the final ready commit with cancellation; never publish a cancelled worker.
        let mut active = ACTIVE_LOAD
            .lock()
            .map_err(|_| "NPU cancellation lock poisoned")?;
        let result = if cancel.load(Ordering::Acquire) {
            drop(result);
            Err("NPU model loading cancelled".to_string())
        } else {
            result
        };
        *active = None;
        drop(active);
        match result {
            Ok(worker) => {
                *guard = Some(worker);
                READY.store(true, Ordering::Release);
                progress(app, "ready", started, false, None);
            }
            Err(error) => {
                let stage = if cancel.load(Ordering::Acquire) {
                    "cancelled"
                } else {
                    "failed"
                };
                progress(app, stage, started, false, Some(&error));
                return Err(error);
            }
        }
    }
    Ok(())
}

pub fn unload() {
    cancel_load();
    if let Ok(mut guard) = slot().lock() {
        *guard = None;
    }
}

pub fn transcribe(audio: &[f32], language: Option<&str>) -> Result<String, String> {
    if audio.is_empty() {
        return Ok(String::new());
    }
    if audio.len() > MAX_TOTAL_SAMPLES || audio.iter().any(|x| !x.is_finite() || x.abs() > 1.01) {
        return Err("NPU audio must be normalized 16 kHz PCM, at most 60 minutes".into());
    }
    let mut guard = slot().lock().map_err(|_| "NPU worker lock poisoned")?;
    let worker = guard.as_mut().ok_or("NPU model is not loaded")?;
    // The worker accepts a bounded request; longer dictations are cut at the
    // quietest point near the limit and the texts are joined in order.
    let mut texts = Vec::new();
    let mut result = Ok(());
    for chunk in split_at_silence(audio, worker.max_samples) {
        match worker.transcribe(chunk, language) {
            Ok(text) => {
                let text = text.trim();
                if !text.is_empty() {
                    texts.push(text.to_owned());
                }
            }
            Err(error) => {
                result = Err(error);
                break;
            }
        }
    }
    if let Err(error) = result {
        *guard = None;
        return Err(error);
    }
    Ok(texts.join(" "))
}

/// Split `audio` into pieces of at most `limit` samples. Each cut is placed on
/// the lowest-energy 100 ms frame within the last `SPLIT_SEARCH_SAMPLES` of the
/// piece, so words are rarely cut in half. No audio is dropped.
fn split_at_silence(audio: &[f32], limit: usize) -> Vec<&[f32]> {
    const FRAME: usize = 1_600;
    let mut pieces = Vec::new();
    let mut rest = audio;
    while rest.len() > limit {
        let window_start = limit.saturating_sub(SPLIT_SEARCH_SAMPLES.min(limit / 2));
        let mut cut = limit;
        let mut lowest = f32::MAX;
        let mut at = window_start;
        while at + FRAME <= limit {
            let energy: f32 = rest[at..at + FRAME].iter().map(|x| x * x).sum();
            if energy < lowest {
                lowest = energy;
                cut = at + FRAME / 2;
            }
            at += FRAME;
        }
        let (head, tail) = rest.split_at(cut);
        pieces.push(head);
        rest = tail;
    }
    if !rest.is_empty() {
        pieces.push(rest);
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_audio_is_split_losslessly_at_the_quietest_frame() {
        let limit = 16_000 * 600;
        let mut audio = vec![0.5f32; limit + 16_000 * 65];
        // Quiet gap 20 s before the limit.
        for sample in &mut audio[limit - 16_000 * 20..limit - 16_000 * 20 + 3_200] {
            *sample = 0.0;
        }
        let pieces = split_at_silence(&audio, limit);
        assert_eq!(pieces.len(), 2);
        assert!(pieces.iter().all(|p| p.len() <= limit));
        assert_eq!(pieces.iter().map(|p| p.len()).sum::<usize>(), audio.len());
        let cut = pieces[0].len();
        assert!(cut > limit - 16_000 * 20 && cut < limit - 16_000 * 20 + 3_200);
        assert_eq!(split_at_silence(&audio[..limit], limit).len(), 1);
    }

    #[test]
    fn cancellation_interrupts_a_silent_worker() {
        let (_tx, rx) = mpsc::channel();
        let flag = Arc::new(AtomicBool::new(false));
        let other = flag.clone();
        let started = Instant::now();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            other.store(true, Ordering::Release);
        });
        let error = wait_response(&rx, Duration::from_secs(30), Some(&flag), |_| {}).unwrap_err();
        thread.join().unwrap();
        assert!(error.contains("cancelled"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn progress_does_not_replace_ready_or_extend_deadline() {
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(json!({"stage":"compiling"}))).unwrap();
        tx.send(Ok(json!({"ready":true,"device":"NPU"}))).unwrap();
        let mut stages = 0;
        let result = wait_response(&rx, Duration::from_secs(1), None, |event| {
            if event.is_some() {
                stages += 1;
            }
        })
        .unwrap();
        assert_eq!(stages, 1);
        assert_eq!(result["ready"], true);
        let started = Instant::now();
        let error = wait_response(&rx, Duration::from_millis(60), None, |_| {
            let _ = tx.send(Ok(json!({"stage":"compiling"})));
        })
        .unwrap_err();
        assert!(error.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn exited_worker_and_bad_json_are_errors() {
        let (tx, rx) = mpsc::channel();
        tx.send(Err("invalid JSON".into())).unwrap();
        assert!(wait_response(&rx, Duration::from_secs(1), None, |_| {})
            .unwrap_err()
            .contains("invalid JSON"));
        drop(tx);
        assert!(wait_response(&rx, Duration::from_secs(1), None, |_| {})
            .unwrap_err()
            .contains("exited"));
    }
    #[test]
    fn languages_are_validated() {
        assert_eq!(language_token(Some("fr")), Some("<|fr|>".into()));
        assert_eq!(language_token(Some("auto")), None);
        assert_eq!(language_token(Some("fr\n")), None);
    }
    #[test]
    fn npu_models_are_explicitly_identified() {
        assert!(is_npu_model(MODEL_ID));
        assert!(is_npu_model(NEMOTRON_MODEL_ID));
        assert!(is_npu_model(NEMOTRON_STREAM_MODEL_ID));
        assert!(is_nemotron_model(NEMOTRON_STREAM_MODEL_ID));
        assert!(!is_nemotron_model(MODEL_ID));
        assert!(!is_npu_model("nemotron-streaming-gguf"));
        assert!(!is_npu_model(""));
    }
    #[test]
    fn invalid_audio_is_rejected_before_worker_access() {
        assert!(transcribe(&[f32::NAN], Some("fr")).is_err());
        assert!(transcribe(&[2.0], Some("fr")).is_err());
    }
}
