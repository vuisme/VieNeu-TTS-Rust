//! Local loopback IPC backend for the standalone `VieNeu TTS Rust` desktop app.
//!
//! Design principles:
//! - Completely decoupled from `vieneu-cli` — zero CLI flags, zero user-facing API keys.
//! - Per-launch random session token injected into `index.html` via `?s=<token>` and
//!   checked on `/api/*` so other local processes cannot call the engine.
//! - Strictly **CPU by default** (`want_cuda = false`) and **20s automatic RAM & GPU/VRAM
//!   release** (`idle_timeout_secs = 20`, calling `trim_process_memory()` when idle).
//! - Instant zero-model startup: loads the 33 Vietnamese preset voices immediately from
//!   local assets or the embedded `voices_v3_turbo.json` fallback before any model download.

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Path as AxumPath, Query, Request, State},
    http::{HeaderName, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{delete, get, post},
};
use base64::Engine as _;
use futures_util::stream::{self, Stream};
use rand::{RngCore, SeedableRng, rngs::StdRng};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::{
    collections::VecDeque,
    convert::Infallible,
    io::Write as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, mpsc, oneshot};
use vieneu_tts::{
    BackendPreference, DownloadOptions, DownloadProgressCallback, DownloadProgressEvent,
    ModelVariant, OrtDownloadFlavor, PresetVoiceInfo, SeaG2pPipeline, SynthParams,
    VOICE_MODEL_ENHANCED, VieNeuEngine, VoiceProfile, WinJobObject, candle_has_compiled_gpu,
    cpu_threads, default_base_checkpoint_dir, default_codec_dir,
    default_enhanced_checkpoint_dir, default_nano_checkpoint_dir, default_q8_gguf_path,
    detect_system_memory_mb, download_models_with_options, has_cuda_onnx_provider,
    host_simd_label, is_unity_speed, is_variant_ready, load_preset_voice_catalog_for_variant,
    load_saved_voice, max_expected_frames, phonemize_text_with_emotions, plan_prosody_chunks,
    read_wav_any_mono_f32, resample_sinc_mono, resolve_ffmpeg, resolve_onnxruntime_lib,
    resolve_sea_g2p_dict, sanitize_voice_id, syllable_count, synth_opts::SynthOverrides,
    time_stretch_wsola, trim_process_memory, variant_sample_rate, vietnamese_to_slug, voices_dir,
    write_wav_pcm16_mono,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_DOWNLOAD_LOGS: usize = 80;
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 20;
const SYNTH_CANCELLED_ERR: &str = "__VIENEU_CANCELLED__";

const UI_INDEX_HTML: &str = include_str!("../ui/index.html");
const UI_STYLES_CSS: &str = include_str!("../ui/styles.css");
const UI_ICONS_JS: &str = include_str!("../ui/icons.js");
const UI_APP_JS: &str = include_str!("../ui/app.js");
const UI_FAVICON_SVG: &str = include_str!("../ui/favicon.svg");
const BUNDLED_VOICES_JSON: &str = include_str!("../../../assets/voices_v3_turbo.json");

// ============================================================================
// Runtime Configuration, Persistent Settings & Shared State
// ============================================================================

const SETTINGS_FILE_NAME: &str = "desktop_settings.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct PersistedUiPrefs {
    pub theme: Option<String>,
    pub selected_voice: Option<String>,
    pub speed: Option<f32>,
    pub format: Option<String>,
    pub prosody: Option<String>,
    pub style: Option<String>,
    pub emotion: Option<String>,
    pub emotion_strength: Option<f32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub top_k: Option<usize>,
    pub repetition_penalty: Option<f32>,
    pub max_chars: Option<usize>,
    pub clone_candidates: Option<usize>,
    pub nano_steps: Option<usize>,
    pub nano_cfg: Option<f32>,
    pub nano_sway: Option<f32>,
}

impl PersistedUiPrefs {
    pub fn merge_from(&mut self, patch: PersistedUiPrefs) {
        if let Some(t) = patch.theme
            && matches!(t.as_str(), "dark" | "light")
        {
            self.theme = Some(t);
        }
        if let Some(v) = patch.selected_voice {
            let trimmed = v.trim();
            if !trimmed.is_empty() && trimmed.len() <= 128 {
                self.selected_voice = Some(trimmed.to_string());
            }
        }
        if let Some(v) = patch.speed
            && v.is_finite()
        {
            self.speed = Some(v.clamp(0.5, 2.0));
        }
        if let Some(f) = patch.format
            && matches!(f.as_str(), "wav" | "mp3" | "flac" | "opus" | "aac")
        {
            self.format = Some(f);
        }
        if let Some(p) = patch.prosody
            && matches!(p.as_str(), "auto" | "expressive" | "off")
        {
            self.prosody = Some(p);
        }
        if let Some(s) = patch.style
            && matches!(s.as_str(), "auto" | "tu_nhien" | "tin_tuc" | "doc_truyen")
        {
            self.style = Some(s);
        }
        if let Some(e) = patch.emotion {
            let trimmed = e.trim();
            if !trimmed.is_empty() && trimmed.len() <= 40 {
                self.emotion = Some(trimmed.to_string());
            }
        }
        if let Some(v) = patch.emotion_strength
            && v.is_finite()
        {
            self.emotion_strength = Some(v.clamp(0.0, 2.0));
        }
        if let Some(v) = patch.temperature
            && v.is_finite()
        {
            self.temperature = Some(v.clamp(0.0, 1.5));
        }
        if let Some(v) = patch.top_p
            && v.is_finite()
        {
            self.top_p = Some(v.clamp(0.1, 1.0));
        }
        if let Some(v) = patch.top_k {
            self.top_k = Some(v.min(100));
        }
        if let Some(v) = patch.repetition_penalty
            && v.is_finite()
        {
            self.repetition_penalty = Some(v.clamp(1.0, 2.0));
        }
        if let Some(v) = patch.max_chars {
            self.max_chars = Some(v.clamp(60, 400));
        }
        if let Some(v) = patch.clone_candidates {
            self.clone_candidates = Some(v.clamp(1, 4));
        }
        if let Some(v) = patch.nano_steps {
            self.nano_steps = Some(v.clamp(1, 64));
        }
        if let Some(v) = patch.nano_cfg
            && v.is_finite()
        {
            self.nano_cfg = Some(v.clamp(0.0, 10.0));
        }
        if let Some(v) = patch.nano_sway
            && v.is_finite()
        {
            self.nano_sway = Some(v.clamp(-2.0, 2.0));
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedDesktopSettings {
    pub device: String,
    pub auto_release_ram: bool,
    pub active_model: Option<String>,
    pub ui: PersistedUiPrefs,
}

impl Default for PersistedDesktopSettings {
    fn default() -> Self {
        Self {
            device: "cpu".to_string(),
            auto_release_ram: true,
            active_model: None,
            ui: PersistedUiPrefs::default(),
        }
    }
}

pub fn load_persisted_settings(home: &Path) -> PersistedDesktopSettings {
    let path = home.join(SETTINGS_FILE_NAME);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return PersistedDesktopSettings::default();
    };
    serde_json::from_str::<PersistedDesktopSettings>(raw.trim_start_matches('\u{feff}'))
        .unwrap_or_default()
}

pub fn save_persisted_settings(home: &Path, settings: &PersistedDesktopSettings) {
    let _ = std::fs::create_dir_all(home);
    let path = home.join(SETTINGS_FILE_NAME);
    let tmp = home.join(format!("{SETTINGS_FILE_NAME}.tmp"));
    let Ok(bytes) = serde_json::to_vec_pretty(settings) else {
        return;
    };
    if std::fs::write(&tmp, &bytes).is_ok() {
        if std::fs::rename(&tmp, &path).is_err() {
            // On Windows, `rename` fails if destination already exists.
            let _ = std::fs::remove_file(&path);
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::write(&path, &bytes);
                let _ = std::fs::remove_file(&tmp);
            }
        }
    } else {
        let _ = std::fs::write(&path, &bytes);
    }
}

#[derive(Clone)]
pub struct WorkerConfig {
    pub home: PathBuf,
    pub variant: ModelVariant,
    pub backend: BackendPreference,
    pub want_cuda: bool,
    pub idle_timeout_secs: u64,
}

impl WorkerConfig {
    pub fn default_for_home(home: PathBuf) -> Self {
        let variant = pick_best_installed_variant(&home);
        let backend = if matches!(variant, ModelVariant::Nano) {
            BackendPreference::Onnx
        } else {
            BackendPreference::Auto
        };
        Self {
            home,
            variant,
            backend,
            want_cuda: false, // CPU by default
            idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS, // Auto-release RAM & GPU after 20s idle
        }
    }

    /// Loads saved user settings from `<home>/desktop_settings.json` with safe hardware & model
    /// fallbacks so restarting the app preserves GPU/CPU mode, active model, auto-release RAM,
    /// and UI preferences.
    pub fn load_for_home(home: PathBuf) -> (Self, PersistedUiPrefs) {
        let saved = load_persisted_settings(&home);
        let mut cfg = Self::default_for_home(home.clone());

        if let Some(ref model_id) = saved.active_model
            && let Ok(parsed) = parse_model_choice(&home, model_id)
        {
            let pref_backend = if matches!(parsed, ModelVariant::Nano) {
                BackendPreference::Onnx
            } else {
                BackendPreference::Auto
            };
            if is_variant_ready(&home, &parsed, pref_backend) {
                cfg.variant = parsed;
                cfg.backend = pref_backend;
            }
        }

        cfg.idle_timeout_secs = if saved.auto_release_ram {
            DEFAULT_IDLE_TIMEOUT_SECS
        } else {
            0
        };

        if saved.device.eq_ignore_ascii_case("gpu") && !matches!(cfg.variant, ModelVariant::Nano) {
            let gpu = crate::cuda_runtime::inspect_gpu_support(&home);
            if gpu.gpu_ready
                && (has_cuda_onnx_provider(&home)
                    || crate::cuda_runtime::ensure_windows_cuda_loaded(&home).is_ok())
            {
                cfg.want_cuda = true;
            }
        }

        (cfg, saved.ui)
    }
}

pub fn pick_best_installed_variant(home: &Path) -> ModelVariant {
    if is_variant_ready(home, &ModelVariant::Base, BackendPreference::Auto) {
        ModelVariant::Base
    } else if is_variant_ready(home, &ModelVariant::TurboQ8Gguf, BackendPreference::Candle) {
        ModelVariant::TurboQ8Gguf
    } else if is_variant_ready(home, &ModelVariant::Enhanced, BackendPreference::Auto) {
        ModelVariant::Enhanced
    } else if is_variant_ready(home, &ModelVariant::Nano, BackendPreference::Onnx) {
        ModelVariant::Nano
    } else {
        ModelVariant::Base
    }
}

pub fn variant_to_label(variant: &ModelVariant) -> String {
    match variant {
        ModelVariant::Base => "base".to_string(),
        ModelVariant::Enhanced => "enhanced".to_string(),
        ModelVariant::TurboQ8Gguf => "q8".to_string(),
        ModelVariant::Nano => "nano".to_string(),
        ModelVariant::Custom(p) => {
            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                format!("custom:{name}")
            } else {
                p.to_string_lossy().to_string()
            }
        }
    }
}

pub fn variant_to_title(variant: &ModelVariant) -> String {
    match variant {
        ModelVariant::TurboQ8Gguf => "v3-Turbo Q8".to_string(),
        ModelVariant::Base => "v3-Turbo Base".to_string(),
        ModelVariant::Nano => "v3-Nano 24 kHz".to_string(),
        ModelVariant::Enhanced => "v3-Turbo Enhanced".to_string(),
        ModelVariant::Custom(p) => p
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.replace("--", "/"))
            .unwrap_or_else(|| "Model tuỳ chỉnh".to_string()),
    }
}

pub fn default_downloads_dir(home: &Path) -> PathBuf {
    let user_home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    if let Some(uh) = user_home {
        return uh.join("Downloads").join("VieNeu-TTS-Rust");
    }
    home.join("exports")
}

pub fn generate_session_token() -> String {
    let mut buf = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

pub struct DesktopMeta {
    pub variant: ModelVariant,
    pub backend_pref: BackendPreference,
    pub want_cuda: bool,
    pub idle_timeout_secs: u64,
    pub backend_label: String,
    pub sample_rate: u32,
    pub is_nano: bool,
    pub default_voice: String,
    pub preset_infos: Vec<PresetVoiceInfo>,
    pub model_loaded: Arc<AtomicBool>,
    pub last_error: Option<String>,
    pub fallback_notice: Option<String>,
}

pub struct HeartbeatTracker {
    last_ping: Mutex<Instant>,
    closed: AtomicBool,
    saw_ping: AtomicBool,
}

#[allow(dead_code)]
impl HeartbeatTracker {
    pub fn new() -> Self {
        Self {
            last_ping: Mutex::new(Instant::now()),
            closed: AtomicBool::new(false),
            saw_ping: AtomicBool::new(false),
        }
    }

    pub fn ping(&self) {
        if let Ok(mut g) = self.last_ping.lock() {
            *g = Instant::now();
        }
        self.saw_ping.store(true, Ordering::Release);
    }

    pub fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn saw_any_ping(&self) -> bool {
        self.saw_ping.load(Ordering::Acquire)
    }

    pub fn idle_since_last_ping(&self) -> Duration {
        self.last_ping
            .lock()
            .map(|t| t.elapsed())
            .unwrap_or_default()
    }
}

#[derive(Clone, Serialize)]
pub struct SynthProgressSnapshot {
    pub job_id: String,
    pub state: String,
    pub percent: f64,
    pub stage: String,
    pub generated_secs: f64,
}

struct SynthTrackerInner {
    snapshot: SynthProgressSnapshot,
    cancel_flag: Option<Arc<AtomicBool>>,
}

pub struct SynthTracker {
    inner: Mutex<SynthTrackerInner>,
    events: broadcast::Sender<String>,
}

impl SynthTracker {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(128);
        Self {
            inner: Mutex::new(SynthTrackerInner {
                snapshot: SynthProgressSnapshot {
                    job_id: String::new(),
                    state: "idle".to_string(),
                    percent: 0.0,
                    stage: String::new(),
                    generated_secs: 0.0,
                },
                cancel_flag: None,
            }),
            events,
        }
    }

    pub fn snapshot(&self) -> SynthProgressSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .clone()
    }

    fn emit(&self, snap: &SynthProgressSnapshot) {
        if let Ok(json_str) = serde_json::to_string(snap) {
            let _ = self.events.send(json_str);
        }
    }

    pub fn begin(&self, job_id: &str) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = inner.cancel_flag.take() {
            prev.store(true, Ordering::Release);
        }
        inner.cancel_flag = Some(cancel.clone());
        inner.snapshot = SynthProgressSnapshot {
            job_id: job_id.to_string(),
            state: "loading".to_string(),
            percent: 4.0,
            stage: "Đang chuẩn bị…".to_string(),
            generated_secs: 0.0,
        };
        let snap = inner.snapshot.clone();
        drop(inner);
        self.emit(&snap);
        cancel
    }

    pub fn update(
        &self,
        job_id: &str,
        state: &str,
        percent: f64,
        stage: &str,
        generated_secs: f64,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.snapshot.job_id != job_id {
            return;
        }
        if inner.snapshot.state == "cancelled" {
            return;
        }
        inner.snapshot.state = state.to_string();
        inner.snapshot.percent = percent.clamp(0.0, 100.0);
        inner.snapshot.stage = stage.to_string();
        inner.snapshot.generated_secs = generated_secs.max(0.0);
        let snap = inner.snapshot.clone();
        drop(inner);
        self.emit(&snap);
    }

    pub fn finish(&self, job_id: &str, state: &str, percent: f64, stage: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.snapshot.job_id != job_id {
            return;
        }
        inner.cancel_flag = None;
        inner.snapshot.state = state.to_string();
        inner.snapshot.percent = percent.clamp(0.0, 100.0);
        inner.snapshot.stage = stage.to_string();
        let snap = inner.snapshot.clone();
        drop(inner);
        self.emit(&snap);
    }

    pub fn cancel(&self, job_id: Option<&str>) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(target_id) = job_id.map(str::trim).filter(|s| !s.is_empty())
            && inner.snapshot.job_id != target_id
        {
            return false;
        }
        let Some(flag) = inner.cancel_flag.take() else {
            return false;
        };
        flag.store(true, Ordering::Release);
        inner.snapshot.state = "cancelled".to_string();
        inner.snapshot.stage = "Đang huỷ…".to_string();
        let snap = inner.snapshot.clone();
        drop(inner);
        self.emit(&snap);
        true
    }
}

#[derive(Clone)]
pub struct DesktopState {
    pub session_token: String,
    pub home: PathBuf,
    pub downloads_dir: PathBuf,
    pub meta: Arc<RwLock<DesktopMeta>>,
    pub ui_prefs: Arc<RwLock<PersistedUiPrefs>>,
    pub tx: mpsc::Sender<EngineCmd>,
    pub downloads: Arc<DownloadManager>,
    pub synth_tracker: Arc<SynthTracker>,
    pub telemetry: Arc<crate::telemetry::HardwareMonitor>,
    pub heartbeat: Arc<HeartbeatTracker>,
}

impl DesktopState {
    pub fn new(
        home: PathBuf,
        downloads_dir: PathBuf,
        session_token: String,
        cfg: &WorkerConfig,
        tx: mpsc::Sender<EngineCmd>,
        model_loaded: Arc<AtomicBool>,
    ) -> (Self, Arc<RwLock<DesktopMeta>>) {
        let saved_ui = load_persisted_settings(&home).ui;
        let preset_infos = load_presets_with_fallback(&home, &cfg.variant);
        let default_voice = pick_default_voice(&preset_infos);
        let is_nano = cfg.variant.is_nano_path(&home);
        let sample_rate = variant_sample_rate(&home, &cfg.variant);
        let backend_label = if cfg.want_cuda {
            "GPU (Tăng tốc)".to_string()
        } else {
            "CPU".to_string()
        };
        let meta = Arc::new(RwLock::new(DesktopMeta {
            variant: cfg.variant.clone(),
            backend_pref: cfg.backend,
            want_cuda: cfg.want_cuda,
            idle_timeout_secs: cfg.idle_timeout_secs,
            backend_label,
            sample_rate,
            is_nano,
            default_voice,
            preset_infos,
            model_loaded,
            last_error: None,
            fallback_notice: None,
        }));
        let state = Self {
            session_token,
            home,
            downloads_dir,
            meta: meta.clone(),
            ui_prefs: Arc::new(RwLock::new(saved_ui)),
            tx,
            downloads: Arc::new(DownloadManager::new()),
            synth_tracker: Arc::new(SynthTracker::new()),
            telemetry: Arc::new(crate::telemetry::HardwareMonitor::new()),
            heartbeat: Arc::new(HeartbeatTracker::new()),
        };
        (state, meta)
    }

    pub fn read_meta(&self) -> std::sync::RwLockReadGuard<'_, DesktopMeta> {
        self.meta.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn read_ui_prefs(&self) -> PersistedUiPrefs {
        self.ui_prefs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn persist_settings(&self) {
        let (device, auto_release_ram, active_model) = {
            let m = self.read_meta();
            (
                if m.want_cuda { "gpu" } else { "cpu" }.to_string(),
                m.idle_timeout_secs > 0,
                Some(variant_to_label(&m.variant)),
            )
        };
        let ui = self.read_ui_prefs();
        save_persisted_settings(
            &self.home,
            &PersistedDesktopSettings {
                device,
                auto_release_ram,
                active_model,
                ui,
            },
        );
    }
}

fn parse_preset_infos_str(raw: &str) -> Result<Vec<PresetVoiceInfo>, String> {
    let val: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("Tệp voices JSON lỗi: {e}"))?;
    let default_name = val.get("default_voice").and_then(Value::as_str);
    let Some(obj) = val.get("presets").and_then(Value::as_object) else {
        return Err("Thiếu trường `presets` trong voices JSON.".to_string());
    };
    let mut infos = Vec::with_capacity(obj.len());
    for (name, v) in obj {
        if v.get("speaker_emb").and_then(Value::as_array).is_none() {
            continue;
        }
        let description = v
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let gender = v
            .get("gender")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let region = v
            .get("region")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let style = v
            .get("style")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let featured = v
            .get("featured")
            .and_then(Value::as_u64)
            .and_then(|n| if n > 0 { Some(n as u32) } else { None });
        let aliases: Vec<String> = v
            .get("aliases")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty() && *s != name.as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let code_frames = v
            .get("codes")
            .and_then(Value::as_array)
            .map(|a| a.len())
            .or_else(|| v.get("style").and_then(Value::as_array).map(|a| a.len()))
            .unwrap_or(0);
        infos.push(PresetVoiceInfo {
            id: vietnamese_to_slug(name),
            name: name.clone(),
            description,
            gender,
            region,
            style,
            featured,
            aliases,
            code_frames,
            is_default: default_name == Some(name.as_str()),
        });
    }
    infos.sort_by(|a, b| {
        let ra = a.featured.unwrap_or(u32::MAX);
        let rb = b.featured.unwrap_or(u32::MAX);
        ra.cmp(&rb).then_with(|| a.name.cmp(&b.name))
    });
    Ok(infos)
}

pub fn load_presets_with_fallback(home: &Path, variant: &ModelVariant) -> Vec<PresetVoiceInfo> {
    if let Ok(list) = load_preset_voice_catalog_for_variant(home, variant)
        && !list.is_empty()
    {
        return list;
    }
    if !variant.is_nano_path(home)
        && let Ok(list) = parse_preset_infos_str(BUNDLED_VOICES_JSON)
    {
        return list;
    }
    Vec::new()
}

pub fn ensure_bundled_voices_seeded(home: &Path) {
    if vieneu_tts::resolve_preset_voices_json(home).is_some() {
        return;
    }
    let assets_dir = home.join("assets");
    let target = assets_dir.join("voices_v3_turbo.json");
    if !target.is_file() && std::fs::create_dir_all(&assets_dir).is_ok() {
        let _ = std::fs::write(&target, BUNDLED_VOICES_JSON);
    }
}

fn pick_default_voice(presets: &[PresetVoiceInfo]) -> String {
    presets
        .iter()
        .find(|p| p.is_default)
        .or_else(|| presets.first())
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "Hải Đăng".to_string())
}

// ============================================================================
// Dedicated Engine Worker Thread (CPU default + 20s Auto RAM/GPU Release)
// ============================================================================

pub struct SpeechOutput {
    pub wav_samples: Vec<f32>,
    pub sample_rate: u32,
    pub synth_ms: u64,
    pub seconds: f64,
    pub rtf: f64,
    pub secs_score: Option<f32>,
}

pub struct G2pChunkOut {
    pub normalized: String,
    pub phonemes: String,
    pub syllables: usize,
    pub frame_cap: usize,
    pub context: String,
    pub emotion: String,
    pub style_weights: [f32; 3],
    pub varispeed: f32,
    pub acoustic: String,
    pub gap_secs: f64,
}

pub enum EngineCmd {
    Synthesize {
        text: String,
        voice: String,
        custom_profile: Option<VoiceProfile>,
        params: SynthParams,
        speed: f32,
        seed: Option<u64>,
        cancel: Arc<AtomicBool>,
        progress: Option<(Arc<SynthTracker>, String)>,
        reply: oneshot::Sender<Result<SpeechOutput, String>>,
    },
    G2p {
        text: String,
        params: SynthParams,
        reply: oneshot::Sender<Result<Vec<G2pChunkOut>, String>>,
    },
    CloneTest {
        ref_path: PathBuf,
        text: String,
        params: SynthParams,
        reply: oneshot::Sender<Result<SpeechOutput, String>>,
    },
    CloneSave {
        ref_path: PathBuf,
        name: String,
        denoise: bool,
        use_ref_codes: bool,
        reply: oneshot::Sender<Result<VoiceProfile, String>>,
    },
    Reconfigure {
        new_cfg: WorkerConfig,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Unload {
        reply: oneshot::Sender<bool>,
    },
}

fn sync_meta_from_engine(meta: &Arc<RwLock<DesktopMeta>>, cfg: &WorkerConfig, engine: &VieNeuEngine) {
    let presets = engine.list_preset_voice_infos();
    let default_voice = pick_default_voice(&presets);
    if let Ok(mut m) = meta.write() {
        m.variant = cfg.variant.clone();
        m.backend_pref = cfg.backend;
        m.want_cuda = cfg.want_cuda;
        m.idle_timeout_secs = cfg.idle_timeout_secs;
        m.backend_label = engine.backend_label.clone();
        m.sample_rate = engine.sample_rate();
        m.is_nano = cfg.variant.is_nano_path(&cfg.home);
        if !presets.is_empty() {
            m.default_voice = default_voice;
            m.preset_infos = presets;
        }
        m.model_loaded.store(true, Ordering::Release);
        m.last_error = None;
    }
}

fn sync_meta_unloaded(meta: &Arc<RwLock<DesktopMeta>>, cfg: &WorkerConfig, err: Option<String>) {
    let presets = load_presets_with_fallback(&cfg.home, &cfg.variant);
    let default_voice = pick_default_voice(&presets);
    if let Ok(mut m) = meta.write() {
        m.variant = cfg.variant.clone();
        m.backend_pref = cfg.backend;
        m.want_cuda = cfg.want_cuda;
        m.idle_timeout_secs = cfg.idle_timeout_secs;
        m.backend_label = if cfg.want_cuda {
            "GPU (Tăng tốc)".to_string()
        } else {
            "CPU".to_string()
        };
        m.sample_rate = variant_sample_rate(&cfg.home, &cfg.variant);
        m.is_nano = cfg.variant.is_nano_path(&cfg.home);
        if !presets.is_empty() {
            m.default_voice = default_voice;
            m.preset_infos = presets;
        }
        m.model_loaded.store(false, Ordering::Release);
        m.last_error = err;
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HardwareRecommendation {
    pub model_id: &'static str,
    pub model_title: &'static str,
    pub approx_size: &'static str,
    pub tier_label: &'static str,
    pub reason: String,
}

pub fn recommend_model_for_hardware(
    ram_total_mb: Option<u64>,
    ram_avail_mb: Option<u64>,
    logical_cores: usize,
    simd_label: &str,
    has_gpu_hw: bool,
) -> HardwareRecommendation {
    let simd_upper = simd_label.to_ascii_uppercase();
    let lacks_fast_simd = !simd_upper.is_empty()
        && !simd_upper.contains("UNKNOWN")
        && !simd_upper.contains("AVX")
        && !simd_upper.contains("NEON")
        && !simd_upper.contains("APPLE")
        && !simd_upper.contains("SVE");
    let low_ram = ram_total_mb.is_some_and(|t| t < 3800);
    let very_low_avail = ram_avail_mb.is_some_and(|a| a < 1000);
    let few_cores = logical_cores <= 2;

    if low_ram || very_low_avail || few_cores {
        return HardwareRecommendation {
            model_id: "nano",
            model_title: "Bản Siêu nhẹ (v3-Nano)",
            approx_size: "~240 MB",
            tier_label: "Máy cấu hình tiết kiệm",
            reason: "Máy ít RAM — khuyên dùng Bản Siêu nhẹ để đọc mượt và ổn định."
                .to_string(),
        };
    }

    if lacks_fast_simd {
        return HardwareRecommendation {
            model_id: "q8",
            model_title: "Bản Gọn nhẹ (v3-Turbo Q8)",
            approx_size: "~186 MB",
            tier_label: "CPU đời cũ",
            reason: "CPU đời cũ — khuyên dùng Bản Gọn nhẹ (~186 MB) để xử lý nhanh hơn."
                .to_string(),
        };
    }

    let high_ram_gpu = has_gpu_hw && ram_total_mb.unwrap_or(8192) >= 11_500;
    let strong_cpu = ram_total_mb.unwrap_or(0) >= 15_500 && logical_cores >= 8;
    if high_ram_gpu || strong_cpu {
        return HardwareRecommendation {
            model_id: "base",
            model_title: "Bản Chuẩn (v3-Turbo Base)",
            approx_size: "~520 MB",
            tier_label: "Máy cấu hình mạnh",
            reason: "Khuyên dùng Bản Chuẩn 48 kHz cho giọng tự nhiên và trong trẻo nhất."
                .to_string(),
        };
    }

    HardwareRecommendation {
        model_id: "base",
        model_title: "Bản Chuẩn (v3-Turbo Base)",
        approx_size: "~520 MB",
        tier_label: "Máy phổ thông",
        reason: "Khuyên dùng Bản Chuẩn 48 kHz (~0.7 GB RAM, tự dọn bộ nhớ sau khi đọc)."
            .to_string(),
    }
}

/// Ordered fallback plan when loading a model:
/// 1) Native Candle GPU (CUDA / Metal) when compiled and ready.
/// 2) ONNX Runtime CUDA (supports CUDA 12 & CUDA 13 providers) if available.
/// 3) Guaranteed CPU fallback (`Candle CPU` -> `ONNX CPU` -> `Auto CPU`).
pub fn plan_backend_fallback_tiers(
    want_cuda: bool,
    is_nano: bool,
    candle_gpu_compiled: bool,
    candle_ready: bool,
    onnx_ready: bool,
    onnx_cuda_provider: bool,
) -> Vec<(BackendPreference, bool, &'static str)> {
    if is_nano {
        return vec![(BackendPreference::Onnx, false, "onnx_cpu")];
    }
    if !want_cuda {
        let pref = if candle_ready {
            BackendPreference::Candle
        } else if onnx_ready {
            BackendPreference::Onnx
        } else {
            BackendPreference::Auto
        };
        return vec![(pref, false, "cpu")];
    }
    let mut tiers = Vec::new();
    if candle_gpu_compiled && candle_ready {
        tiers.push((BackendPreference::Candle, true, "candle_gpu"));
    }
    if onnx_ready && onnx_cuda_provider {
        tiers.push((BackendPreference::Onnx, true, "onnx_gpu"));
    }
    if candle_ready {
        tiers.push((BackendPreference::Candle, false, "candle_cpu"));
    } else if onnx_ready {
        tiers.push((BackendPreference::Onnx, false, "onnx_cpu"));
    } else {
        tiers.push((BackendPreference::Auto, false, "auto_cpu"));
    }
    tiers
}

/// Normalizes either `owner/repo` or a full `https://huggingface.co/owner/repo[/tree/rev]` URL.
pub fn normalize_hf_repo_input(raw: &str) -> Result<(String, Option<String>), String> {
    let mut s = raw.trim();
    if s.is_empty() {
        return Err("Vui lòng nhập HuggingFace repo (owner/repo) hoặc URL.".to_string());
    }
    if let Some(q_idx) = s.find('?') {
        s = &s[..q_idx];
    }
    if let Some(h_idx) = s.find('#') {
        s = &s[..h_idx];
    }
    s = s.trim_end_matches('/');
    let mut detected_rev: Option<String> = None;

    for prefix in [
        "https://huggingface.co/",
        "http://huggingface.co/",
        "https://www.huggingface.co/",
        "huggingface.co/",
        "https://hf-mirror.com/",
        "http://hf-mirror.com/",
        "hf-mirror.com/",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_matches('/');
            break;
        }
    }

    let parts: Vec<&str> = s.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return Err(
            "Repo HuggingFace phải có dạng `owner/repo` (ví dụ: `pnnbao-ump/VieNeu-TTS-v3-turbo`)."
                .to_string(),
        );
    }
    let owner = parts[0].trim();
    let repo = parts[1].trim();
    if owner.is_empty()
        || repo.is_empty()
        || owner.contains("..")
        || repo.contains("..")
        || owner.contains('\\')
        || repo.contains('\\')
        || owner.chars().any(char::is_whitespace)
        || repo.chars().any(char::is_whitespace)
    {
        return Err("Tên repo HuggingFace không hợp lệ.".to_string());
    }
    if parts.len() >= 4 && matches!(parts[2], "tree" | "blob" | "resolve") {
        let rev = parts[3].trim();
        if !rev.is_empty() && !rev.contains("..") {
            detected_rev = Some(rev.to_string());
        }
    }
    Ok((format!("{owner}/{repo}"), detected_rev))
}

fn ensure_engine_loaded<'a>(
    slot: &'a mut Option<VieNeuEngine>,
    cfg: &mut WorkerConfig,
    meta: &Arc<RwLock<DesktopMeta>>,
) -> Result<&'a mut VieNeuEngine, String> {
    if slot.is_none() {
        let is_nano = cfg.variant.is_nano_path(&cfg.home);
        let candle_ready = !is_nano && is_variant_ready(&cfg.home, &cfg.variant, BackendPreference::Candle);
        let onnx_ready = is_variant_ready(&cfg.home, &cfg.variant, BackendPreference::Onnx);
        let any_ready = candle_ready
            || onnx_ready
            || is_variant_ready(&cfg.home, &cfg.variant, cfg.backend);
        if !any_ready {
            let (ram_total, ram_avail) = match detect_system_memory_mb() {
                Some((t, a)) => (Some(t), Some(a)),
                None => (None, None),
            };
            let gpu = crate::cuda_runtime::inspect_gpu_support(&cfg.home);
            let rec = recommend_model_for_hardware(
                ram_total,
                ram_avail,
                std::thread::available_parallelism().map(|n| n.get()).unwrap_or(cpu_threads()),
                host_simd_label(),
                gpu.gpu_driver_present || gpu.gpu_ready,
            );
            let msg = format!(
                "Model \"{}\" chưa được tải về máy. Đề xuất cho máy bạn: {} ({}) — mở tab Quản lý Model để tải.",
                variant_to_title(&cfg.variant),
                rec.model_title,
                rec.approx_size
            );
            if let Ok(mut m) = meta.write() {
                m.last_error = Some(msg.clone());
            }
            return Err(msg);
        }

        let onnx_cuda = has_cuda_onnx_provider(&cfg.home);
        let tiers = plan_backend_fallback_tiers(
            cfg.want_cuda,
            is_nano,
            candle_has_compiled_gpu(),
            candle_ready,
            onnx_ready,
            onnx_cuda,
        );
        let mut last_err: Option<String> = None;
        let mut gpu_failed_reason: Option<String> = None;

        for (pref, try_cuda, tier_name) in tiers {
            if tier_name == "candle_gpu" {
                if let Err(e) = crate::cuda_runtime::ensure_windows_cuda_loaded(&cfg.home) {
                    gpu_failed_reason = Some(e.clone());
                    last_err = Some(e);
                    continue;
                }
            }
            match VieNeuEngine::load_variant_with_backend(&cfg.home, &cfg.variant, pref, 0, try_cuda)
            {
                Ok(eng) => {
                    let on_gpu = eng.backend_label.contains("CUDA") || eng.backend_label.contains("Metal");
                    if tier_name == "candle_gpu" && !on_gpu && onnx_ready && onnx_cuda {
                        // Candle silently fell back to CPU even though ONNX CUDA is available; try ONNX CUDA next.
                        gpu_failed_reason = Some("Native Candle CUDA không khởi tạo được trên GPU này.".to_string());
                        drop(eng);
                        continue;
                    }
                    let notice = match tier_name {
                        "candle_gpu" if on_gpu => None,
                        "onnx_gpu" if on_gpu => Some(
                            "Native Candle GPU chưa khả dụng — đã tự động chuyển sang ONNX Runtime GPU (CUDA).".to_string(),
                        ),
                        "onnx_gpu" | "onnx_cpu" if cfg.want_cuda => Some(
                            "Không khởi tạo được GPU/CUDA — đã tự động fallback sang ONNX CPU ổn định.".to_string(),
                        ),
                        _ if cfg.want_cuda && !on_gpu => Some(match gpu_failed_reason {
                            Some(ref r) => format!("GPU/CUDA chưa sẵn sàng ({r}) — đã tự động chuyển về chế độ CPU ổn định."),
                            None => "Không khởi tạo được GPU/CUDA — đã tự động chuyển về chế độ CPU ổn định.".to_string(),
                        }),
                        _ => None,
                    };
                    cfg.backend = pref;
                    cfg.want_cuda = on_gpu;
                    sync_meta_from_engine(meta, cfg, &eng);
                    if let Ok(mut m) = meta.write() {
                        m.fallback_notice = notice;
                    }
                    *slot = Some(eng);
                    return Ok(slot.as_mut().expect("engine just loaded"));
                }
                Err(e) => {
                    if try_cuda {
                        gpu_failed_reason = Some(e.clone());
                    }
                    last_err = Some(e);
                }
            }
        }

        let err_msg = last_err.unwrap_or_else(|| "Không thể nạp model giọng đọc.".to_string());
        if let Ok(mut m) = meta.write() {
            m.last_error = Some(err_msg.clone());
        }
        return Err(err_msg);
    }
    Ok(slot.as_mut().expect("engine just loaded"))
}

fn release_engine(slot: &mut Option<VieNeuEngine>, meta: &Arc<RwLock<DesktopMeta>>) -> bool {
    let was_loaded = slot.take().is_some();
    trim_process_memory();
    if let Ok(m) = meta.read() {
        m.model_loaded.store(false, Ordering::Release);
    }
    was_loaded
}

fn normalize_peak(samples: &mut [f32]) {
    let peak = samples.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
    if peak > 0.891 {
        let scale = 0.891 / peak;
        for x in samples {
            *x *= scale;
        }
    }
}

fn make_rng(seed: Option<u64>) -> StdRng {
    match seed {
        Some(s) => StdRng::seed_from_u64(s),
        None => StdRng::from_entropy(),
    }
}

fn run_g2p_with_pipeline(
    g2p: &SeaG2pPipeline,
    text: &str,
    params: &SynthParams,
    steer_strength: Option<f32>,
) -> Vec<G2pChunkOut> {
    let planned = plan_prosody_chunks(
        g2p,
        text,
        params.max_chars,
        [1.0, 0.0, 0.0],
        params.prosody_mode,
        params.style_override,
        params.emotion_override,
        steer_strength,
    );
    planned
        .into_iter()
        .map(|chunk| {
            let phonemes = phonemize_text_with_emotions(g2p, &chunk.text);
            let syllables = syllable_count(&phonemes);
            let frame_cap = max_expected_frames(&phonemes);
            G2pChunkOut {
                normalized: chunk.text,
                phonemes,
                syllables,
                frame_cap,
                context: chunk.context_label.to_string(),
                emotion: chunk.emotion.as_str().to_string(),
                style_weights: chunk.style_weights,
                varispeed: chunk.varispeed,
                acoustic: chunk.acoustic.as_str().to_string(),
                gap_secs: chunk.post_gap_secs,
            }
        })
        .collect()
}

pub fn spawn_engine_worker(
    initial_cfg: WorkerConfig,
    meta: Arc<RwLock<DesktopMeta>>,
    model_loaded: Arc<AtomicBool>,
) -> mpsc::Sender<EngineCmd> {
    let (tx, mut rx) = mpsc::channel::<EngineCmd>(32);
    std::thread::Builder::new()
        .name("vieneu-desktop-worker".to_string())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("desktop worker runtime");
            rt.block_on(async move {
                let mut cfg = initial_cfg;
                let mut slot: Option<VieNeuEngine> = None;
                let mut last_used = Instant::now();
                model_loaded.store(false, Ordering::Release);

                let run_with_gpu_fallback = |slot: &mut Option<VieNeuEngine>,
                                             cfg: &mut WorkerConfig,
                                             meta: &Arc<RwLock<DesktopMeta>>,
                                             f: &dyn Fn(&mut VieNeuEngine) -> Result<SpeechOutput, String>|
                 -> Result<SpeechOutput, String> {
                    let first_err = {
                        let eng = ensure_engine_loaded(slot, cfg, meta)?;
                        match f(eng) {
                            Ok(o) => return Ok(o),
                            Err(e) => e,
                        }
                    };
                    if first_err == SYNTH_CANCELLED_ERR {
                        return Err(first_err);
                    }
                    if !cfg.want_cuda {
                        return Err(first_err);
                    }
                    let is_nano = cfg.variant.is_nano_path(&cfg.home);
                    let onnx_ready = is_variant_ready(&cfg.home, &cfg.variant, BackendPreference::Onnx);
                    let try_onnx_cuda = !is_nano
                        && !matches!(cfg.backend, BackendPreference::Onnx)
                        && onnx_ready
                        && has_cuda_onnx_provider(&cfg.home);
                    let _ = release_engine(slot, meta);
                    let notice = if try_onnx_cuda {
                        cfg.backend = BackendPreference::Onnx;
                        cfg.want_cuda = true;
                        "GPU Native gặp lỗi khi chạy — đã tự động chuyển sang ONNX Runtime GPU (CUDA).".to_string()
                    } else {
                        cfg.want_cuda = false;
                        "GPU gặp lỗi khi chạy — đã tự động chuyển về chế độ CPU ổn định.".to_string()
                    };
                    let eng = ensure_engine_loaded(slot, cfg, meta)?;
                    if let Ok(mut m) = meta.write() {
                        m.fallback_notice = Some(notice);
                    }
                    f(eng)
                };

                loop {
                    let cmd_opt = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await;
                    match cmd_opt {
                        Ok(Some(cmd)) => match cmd {
                            EngineCmd::Synthesize {
                                text,
                                voice,
                                custom_profile,
                                params,
                                speed,
                                seed,
                                cancel,
                                progress,
                                reply,
                            } => {
                                if cancel.load(Ordering::Acquire) {
                                    let _ = reply.send(Err(SYNTH_CANCELLED_ERR.to_string()));
                                    continue;
                                }
                                if let Some((ref tracker, ref job_id)) = progress {
                                    if slot.is_none() {
                                        tracker.update(job_id, "loading", 8.0, "Đang nạp model…", 0.0);
                                    } else {
                                        tracker.update(job_id, "running", 10.0, "Đang chuẩn bị…", 0.0);
                                    }
                                }
                                let is_nano = cfg.variant.is_nano_path(&cfg.home);
                                let op = |eng: &mut VieNeuEngine| -> Result<SpeechOutput, String> {
                                    if cancel.load(Ordering::Acquire) {
                                        return Err(SYNTH_CANCELLED_ERR.to_string());
                                    }
                                    let (speaker_emb, ref_codes, nano_style, raw_ref_emb, is_cloning) =
                                        if let Some(ref prof) = custom_profile {
                                            (
                                                prof.speaker_emb.clone(),
                                                prof.codes.clone(),
                                                prof.nano_style.clone(),
                                                prof.raw_ref_emb.clone(),
                                                true,
                                            )
                                        } else {
                                            let query = if voice.trim().is_empty() {
                                                None
                                            } else {
                                                Some(voice.trim())
                                            };
                                            let preset = eng.resolve_preset_voice(query).ok_or_else(|| {
                                                format!("Không tìm thấy giọng \"{voice}\" trong thư viện.")
                                            })?;
                                            (
                                                preset.speaker_emb.clone(),
                                                preset.codes.clone(),
                                                preset.nano_style.clone(),
                                                None,
                                                false,
                                            )
                                        };
                                    let sr = eng.sample_rate();
                                    let mut synth_params = params.clone();
                                    if is_nano || !is_cloning {
                                        synth_params.nano_speed = speed.clamp(0.5, 2.0);
                                    }
                                    let mut rng = make_rng(seed);
                                    let started = Instant::now();
                                    if let Some((ref tracker, ref job_id)) = progress {
                                        tracker.update(job_id, "running", 12.0, "Đang tạo giọng…", 0.0);
                                    }
                                    let mut wav = if !is_cloning {
                                        let words = text.split_whitespace().count().max(3) as f64;
                                        let est_samples = ((words / 3.2) * sr as f64
                                            / speed.clamp(0.5, 2.0) as f64)
                                            .max(sr as f64 * 1.4);
                                        let mut collected = Vec::<f32>::new();
                                        let mut last_emit = Instant::now()
                                            .checked_sub(Duration::from_millis(200))
                                            .unwrap_or_else(Instant::now);
                                        eng.infer_stream_text_with_voice(
                                            &text,
                                            &speaker_emb,
                                            ref_codes.as_deref(),
                                            nano_style.as_deref(),
                                            &synth_params,
                                            &mut rng,
                                            |sub| {
                                                if cancel.load(Ordering::Acquire) {
                                                    return Err(SYNTH_CANCELLED_ERR.to_string());
                                                }
                                                collected.extend_from_slice(sub);
                                                if let Some((ref tracker, ref job_id)) = progress
                                                    && last_emit.elapsed() >= Duration::from_millis(90)
                                                {
                                                    let ratio =
                                                        (collected.len() as f64 / est_samples).max(0.0);
                                                    let shaped = if ratio <= 0.75 {
                                                        ratio
                                                    } else {
                                                        0.75 + 0.25
                                                            * (1.0 - (-(ratio - 0.75) * 1.8).exp())
                                                    };
                                                    let pct = (12.0 + shaped * 82.0).clamp(12.0, 94.0);
                                                    let gen_secs =
                                                        collected.len() as f64 / sr.max(1) as f64;
                                                    tracker.update(
                                                        job_id,
                                                        "running",
                                                        pct,
                                                        "Đang tạo giọng…",
                                                        gen_secs,
                                                    );
                                                    last_emit = Instant::now();
                                                }
                                                Ok(())
                                            },
                                        )?;
                                        collected
                                    } else {
                                        let mut cloned_wav = eng
                                            .infer_text_with_voice_and_ref_cancellable(
                                                &text,
                                                &speaker_emb,
                                                ref_codes.as_deref(),
                                                nano_style.as_deref(),
                                                raw_ref_emb.as_deref(),
                                                &synth_params,
                                                true,
                                                &mut rng,
                                                &cancel,
                                                |done, total| {
                                                    if let Some((ref tracker, ref job_id)) = progress
                                                    {
                                                        let pct = 12.0
                                                            + (done as f64 / total.max(1) as f64)
                                                                * 80.0;
                                                        tracker.update(
                                                            job_id,
                                                            "running",
                                                            pct.clamp(12.0, 92.0),
                                                            &format!(
                                                                "Đang tạo đoạn {done}/{total}…"
                                                            ),
                                                            0.0,
                                                        );
                                                    }
                                                },
                                            )?;
                                        if !is_nano && !is_unity_speed(speed) {
                                            cloned_wav =
                                                time_stretch_wsola(&cloned_wav, sr, speed);
                                        }
                                        cloned_wav
                                    };
                                    if cancel.load(Ordering::Acquire) {
                                        return Err(SYNTH_CANCELLED_ERR.to_string());
                                    }
                                    let synth_ms = started.elapsed().as_millis() as u64;
                                    normalize_peak(&mut wav);
                                    let seconds = wav.len() as f64 / sr as f64;
                                    let rtf = if seconds > 0.0 {
                                        (synth_ms as f64 / 1000.0) / seconds
                                    } else {
                                        0.0
                                    };
                                    Ok(SpeechOutput {
                                        wav_samples: wav,
                                        sample_rate: sr,
                                        synth_ms,
                                        seconds,
                                        rtf,
                                        secs_score: None,
                                    })
                                };
                                let res = run_with_gpu_fallback(&mut slot, &mut cfg, &meta, &op);
                                last_used = Instant::now();
                                let _ = reply.send(res);
                            }
                            EngineCmd::G2p {
                                text,
                                params,
                                reply,
                            } => {
                                let res = if let Some(eng) = slot.as_ref() {
                                    let steer = eng.steer_strength(&params);
                                    Ok(run_g2p_with_pipeline(eng.g2p(), &text, &params, steer))
                                } else if let Some(dict_path) = resolve_sea_g2p_dict(&cfg.home) {
                                    SeaG2pPipeline::open(&dict_path)
                                        .map(|pipe| run_g2p_with_pipeline(&pipe, &text, &params, None))
                                } else {
                                    Err("Chưa tải từ điển G2P (sẽ có sẵn sau khi tải model giọng đọc)."
                                        .to_string())
                                };
                                if slot.is_some() {
                                    last_used = Instant::now();
                                }
                                let _ = reply.send(res);
                            }
                            EngineCmd::CloneTest {
                                ref_path,
                                text,
                                params,
                                reply,
                            } => {
                                let op = |eng: &mut VieNeuEngine| -> Result<SpeechOutput, String> {
                                    let profile = eng.enroll_voice_profile(
                                        &ref_path,
                                        "preview-clone",
                                        params.denoise,
                                        params.use_ref_codes,
                                    )?;
                                    let sr = eng.sample_rate();
                                    let mut rng = make_rng(None);
                                    let started = Instant::now();
                                    let mut wav = eng.infer_text_with_voice_and_ref(
                                        &text,
                                        &profile.speaker_emb,
                                        profile.codes.as_deref(),
                                        profile.nano_style.as_deref(),
                                        profile.raw_ref_emb.as_deref(),
                                        &params,
                                        true,
                                        &mut rng,
                                    )?;
                                    let synth_ms = started.elapsed().as_millis() as u64;
                                    normalize_peak(&mut wav);
                                    let secs_score = eng
                                        .measure_similarity_to_emb(&wav, sr, profile.rerank_emb())
                                        .ok();
                                    let seconds = wav.len() as f64 / sr as f64;
                                    let rtf = if seconds > 0.0 {
                                        (synth_ms as f64 / 1000.0) / seconds
                                    } else {
                                        0.0
                                    };
                                    Ok(SpeechOutput {
                                        wav_samples: wav,
                                        sample_rate: sr,
                                        synth_ms,
                                        seconds,
                                        rtf,
                                        secs_score,
                                    })
                                };
                                let res = run_with_gpu_fallback(&mut slot, &mut cfg, &meta, &op);
                                let _ = std::fs::remove_file(&ref_path);
                                last_used = Instant::now();
                                let _ = reply.send(res);
                            }
                            EngineCmd::CloneSave {
                                ref_path,
                                name,
                                denoise,
                                use_ref_codes,
                                reply,
                            } => {
                                let first_res = {
                                    match ensure_engine_loaded(&mut slot, &mut cfg, &meta) {
                                        Ok(eng) => eng.enroll_voice_profile(
                                            &ref_path,
                                            &name,
                                            denoise,
                                            use_ref_codes,
                                        ),
                                        Err(e) => Err(e),
                                    }
                                };
                                let res = match first_res {
                                    Ok(p) => Ok(p),
                                    Err(e) if cfg.want_cuda => {
                                        let _ = release_engine(&mut slot, &meta);
                                        cfg.want_cuda = false;
                                        match ensure_engine_loaded(&mut slot, &mut cfg, &meta) {
                                            Ok(eng) => {
                                                if let Ok(mut m) = meta.write() {
                                                    m.fallback_notice = Some(
                                                        "GPU gặp lỗi khi nhân bản giọng — đã tự động chuyển về CPU ổn định.".to_string(),
                                                    );
                                                }
                                                eng.enroll_voice_profile(
                                                    &ref_path,
                                                    &name,
                                                    denoise,
                                                    use_ref_codes,
                                                )
                                            }
                                            Err(_) => Err(e),
                                        }
                                    }
                                    Err(e) => Err(e),
                                };
                                let _ = std::fs::remove_file(&ref_path);
                                last_used = Instant::now();
                                let _ = reply.send(res);
                            }
                            EngineCmd::Reconfigure { new_cfg, reply } => {
                                let needs_reload = cfg.variant != new_cfg.variant
                                    || cfg.backend != new_cfg.backend
                                    || cfg.want_cuda != new_cfg.want_cuda;
                                cfg = new_cfg;
                                if needs_reload {
                                    let _ = release_engine(&mut slot, &meta);
                                    sync_meta_unloaded(&meta, &cfg, None);
                                } else if let Ok(mut m) = meta.write() {
                                    m.idle_timeout_secs = cfg.idle_timeout_secs;
                                }
                                last_used = Instant::now();
                                let _ = reply.send(Ok(()));
                            }
                            EngineCmd::Unload { reply } => {
                                let was_loaded = release_engine(&mut slot, &meta);
                                let _ = reply.send(was_loaded);
                            }
                        },
                        Ok(None) => {
                            // Channel closed; exit cleanly and free memory.
                            let _ = release_engine(&mut slot, &meta);
                            break;
                        }
                        Err(_) => {
                            // Periodic idle sweep: release RAM & GPU/VRAM automatically.
                            if slot.is_some()
                                && cfg.idle_timeout_secs > 0
                                && last_used.elapsed() >= Duration::from_secs(cfg.idle_timeout_secs)
                            {
                                let _ = release_engine(&mut slot, &meta);
                            }
                        }
                    }
                }
            });
        })
        .expect("spawn vieneu-desktop-worker thread");
    tx
}

// ============================================================================
// Download Manager with SSE Real-Time Progress
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct DownloadSnapshot {
    pub state: String, // "idle" | "running" | "completed" | "failed"
    pub target: Option<String>,
    pub phase: String,
    pub repo: Option<String>,
    pub file: Option<String>,
    pub file_index: usize,
    pub file_total: usize,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub percent: Option<f64>,
    pub speed_bps: f64,
    pub message: String,
    pub error: Option<String>,
    pub logs: Vec<String>,
}

struct DownloadInner {
    snapshot: DownloadSnapshot,
    last_file_key: String,
    last_bytes: u64,
    last_time: Option<Instant>,
    logs: VecDeque<String>,
}

pub struct DownloadManager {
    inner: Mutex<DownloadInner>,
    events: broadcast::Sender<String>,
}

impl DownloadManager {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(128);
        Self {
            inner: Mutex::new(DownloadInner {
                snapshot: DownloadSnapshot {
                    state: "idle".to_string(),
                    target: None,
                    phase: "idle".to_string(),
                    repo: None,
                    file: None,
                    file_index: 0,
                    file_total: 0,
                    downloaded_bytes: 0,
                    total_bytes: None,
                    percent: None,
                    speed_bps: 0.0,
                    message: "Sẵn sàng tải model.".to_string(),
                    error: None,
                    logs: Vec::new(),
                },
                last_file_key: String::new(),
                last_bytes: 0,
                last_time: None,
                logs: VecDeque::new(),
            }),
            events,
        }
    }

    pub fn snapshot(&self) -> DownloadSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .clone()
    }

    pub fn is_running(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .state
            == "running"
    }

    fn emit(&self, snap: &DownloadSnapshot) {
        if let Ok(json_str) = serde_json::to_string(snap) {
            let _ = self.events.send(json_str);
        }
    }

    fn try_begin(&self, target: &str, message: &str) -> Result<(), String> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.snapshot.state == "running" {
            return Err("Đang có một tiến trình tải model khác chạy. Vui lòng đợi hoàn tất.".to_string());
        }
        inner.logs.clear();
        inner.logs.push_back(message.to_string());
        inner.last_file_key.clear();
        inner.last_bytes = 0;
        inner.last_time = Some(Instant::now());
        inner.snapshot = DownloadSnapshot {
            state: "running".to_string(),
            target: Some(target.to_string()),
            phase: "starting".to_string(),
            repo: None,
            file: None,
            file_index: 0,
            file_total: 0,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: Some(0.0),
            speed_bps: 0.0,
            message: message.to_string(),
            error: None,
            logs: inner.logs.iter().cloned().collect(),
        };
        let snap = inner.snapshot.clone();
        drop(inner);
        self.emit(&snap);
        Ok(())
    }

    fn on_progress(&self, ev: DownloadProgressEvent) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.snapshot.state != "running" {
            return;
        }
        let file_key = format!(
            "{}:{}",
            ev.repo.as_deref().unwrap_or(""),
            ev.file.as_deref().unwrap_or(&ev.phase)
        );
        let now = Instant::now();
        let speed_bps = if file_key != inner.last_file_key {
            inner.last_file_key = file_key;
            inner.last_bytes = ev.downloaded_bytes;
            inner.last_time = Some(now);
            0.0
        } else if let Some(prev_t) = inner.last_time {
            let dt = now.duration_since(prev_t).as_secs_f64();
            if dt >= 0.15 {
                let db = ev.downloaded_bytes.saturating_sub(inner.last_bytes) as f64;
                let inst = db / dt;
                inner.last_bytes = ev.downloaded_bytes;
                inner.last_time = Some(now);
                if inner.snapshot.speed_bps > 0.0 {
                    inner.snapshot.speed_bps * 0.55 + inst * 0.45
                } else {
                    inst
                }
            } else {
                inner.snapshot.speed_bps
            }
        } else {
            inner.last_time = Some(now);
            0.0
        };

        let percent = match (ev.total_bytes, ev.file_total) {
            (Some(tot), _) if tot > 0 => {
                Some(((ev.downloaded_bytes as f64 / tot as f64) * 100.0).clamp(0.0, 100.0))
            }
            (_, total) if total > 0 && ev.phase == "done" => Some(100.0),
            (_, total) if total > 0 => Some(
                (((ev.file_index.saturating_sub(1)) as f64 / total as f64) * 100.0)
                    .clamp(0.0, 99.0),
            ),
            _ => inner.snapshot.percent,
        };

        if inner.logs.back().map(String::as_str) != Some(ev.message.as_str()) {
            if inner.logs.len() >= MAX_DOWNLOAD_LOGS {
                inner.logs.pop_front();
            }
            inner.logs.push_back(ev.message.clone());
        }

        inner.snapshot.phase = ev.phase;
        inner.snapshot.repo = ev.repo;
        inner.snapshot.file = ev.file;
        inner.snapshot.file_index = ev.file_index;
        inner.snapshot.file_total = ev.file_total;
        inner.snapshot.downloaded_bytes = ev.downloaded_bytes;
        inner.snapshot.total_bytes = ev.total_bytes;
        inner.snapshot.percent = percent;
        inner.snapshot.speed_bps = speed_bps;
        inner.snapshot.message = ev.message;
        inner.snapshot.logs = inner.logs.iter().cloned().collect();
        let snap = inner.snapshot.clone();
        drop(inner);
        self.emit(&snap);
    }

    fn finish_ok(&self, message: String) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.logs.len() >= MAX_DOWNLOAD_LOGS {
            inner.logs.pop_front();
        }
        inner.logs.push_back(message.clone());
        inner.snapshot.state = "completed".to_string();
        inner.snapshot.phase = "done".to_string();
        inner.snapshot.percent = Some(100.0);
        inner.snapshot.speed_bps = 0.0;
        inner.snapshot.message = message;
        inner.snapshot.error = None;
        inner.snapshot.logs = inner.logs.iter().cloned().collect();
        let snap = inner.snapshot.clone();
        drop(inner);
        self.emit(&snap);
    }

    fn finish_err(&self, err: String) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.logs.len() >= MAX_DOWNLOAD_LOGS {
            inner.logs.pop_front();
        }
        inner.logs.push_back(format!("Lỗi: {err}"));
        inner.snapshot.state = "failed".to_string();
        inner.snapshot.phase = "error".to_string();
        inner.snapshot.speed_bps = 0.0;
        inner.snapshot.message = err.clone();
        inner.snapshot.error = Some(err);
        inner.snapshot.logs = inner.logs.iter().cloned().collect();
        let snap = inner.snapshot.clone();
        drop(inner);
        self.emit(&snap);
    }
}

// ============================================================================
// Filesystem & Voice Helpers
// ============================================================================

fn path_size_bytes(path: &Path) -> u64 {
    if !path.exists() {
        return 0;
    }
    if path.is_file() {
        return std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    }
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total = total.saturating_add(path_size_bytes(&p));
            } else if p.is_file() {
                total = total.saturating_add(std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0));
            }
        }
    }
    total
}

fn has_safetensors_in_dir(dir: &Path) -> bool {
    dir.join("update").join("model.safetensors").is_file() || dir.join("model.safetensors").is_file()
}

fn has_onnx_turbo_in_dir(dir: &Path) -> bool {
    for sub in ["onnx_update", "onnx_int8", "onnx"] {
        let d = dir.join(sub);
        if d.join("vieneu_prefill.onnx").is_file() && d.join("vieneu_v3_heads.npz").is_file() {
            return true;
        }
    }
    dir.join("vieneu_prefill.onnx").is_file() && dir.join("vieneu_v3_heads.npz").is_file()
}

fn base_model_exclusive_bytes(base_dir: &Path) -> u64 {
    let mut total = 0u64;
    for sub in ["update", "onnx_update", "onnx_int8", "onnx"] {
        total = total.saturating_add(path_size_bytes(&base_dir.join(sub)));
    }
    for f in [
        "model.safetensors",
        "config.json",
        "tokenizer.json",
        "vieneu_prefill.onnx",
        "vieneu_v3_heads.npz",
    ] {
        total = total.saturating_add(path_size_bytes(&base_dir.join(f)));
    }
    total
}

fn clone_aux_bytes(home: &Path) -> u64 {
    let mut total = 0u64;
    let base_dir = default_base_checkpoint_dir(home);
    let enh_dir = default_enhanced_checkpoint_dir(home);
    let nano_dir = default_nano_checkpoint_dir(home);
    for (dir, files) in [
        (base_dir, &["speaker_encoder.onnx", "denoiser.onnx"][..]),
        (enh_dir, &["speaker_encoder.onnx", "denoiser.onnx"][..]),
        (
            nano_dir,
            &[
                "speaker_encoder.onnx",
                "codec_encoder.onnx",
                "reference_encoder.onnx",
            ][..],
        ),
    ] {
        for f in files {
            total = total.saturating_add(path_size_bytes(&dir.join(f)));
        }
    }
    total
}

fn clone_aux_assets_ready(home: &Path, variant: &ModelVariant) -> bool {
    if resolve_onnxruntime_lib(home).is_none() {
        return false;
    }
    let ckpt = variant.resolve_checkpoint_dir(home);
    let dir = if ckpt.is_file() {
        ckpt.parent().map(Path::to_path_buf).unwrap_or(ckpt)
    } else {
        ckpt
    };
    if variant.is_nano_path(home) {
        dir.join("speaker_encoder.onnx").is_file()
            && dir.join("codec_encoder.onnx").is_file()
            && dir.join("reference_encoder.onnx").is_file()
    } else {
        let base_dir = default_base_checkpoint_dir(home);
        (dir.join("speaker_encoder.onnx").is_file()
            || base_dir.join("speaker_encoder.onnx").is_file())
            && (dir.join("denoiser.onnx").is_file() || base_dir.join("denoiser.onnx").is_file())
    }
}

fn validate_custom_slug(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 160 {
        return Err("Tên thư mục model tuỳ chỉnh không hợp lệ.".to_string());
    }
    if s.contains('/') || s.contains('\\') || s.contains("..") || s.contains('\0') {
        return Err("Tên thư mục model không được chứa ký tự điều hướng đường dẫn.".to_string());
    }
    if matches!(
        s,
        "vieneu-tts-v3-turbo"
            | "vienue-v3-turbo-enhanced"
            | "vieneu-tts-v3-nano"
            | "moss-audio-tokenizer-nano"
            | "preclean"
    ) {
        return Err("Không thể xoá thư mục hệ thống qua mục custom.".to_string());
    }
    Ok(s.to_string())
}

fn remove_file_counting(p: &Path) -> u64 {
    if !p.is_file() {
        return 0;
    }
    let sz = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    if std::fs::remove_file(p).is_ok() {
        sz
    } else {
        0
    }
}

fn remove_dir_counting(p: &Path) -> u64 {
    if !p.is_dir() {
        return 0;
    }
    let sz = path_size_bytes(p);
    if std::fs::remove_dir_all(p).is_ok() {
        sz
    } else {
        0
    }
}

fn slugify_name(name: &str) -> String {
    let base = vietnamese_to_slug(name);
    if base.is_empty() {
        format!("voice_{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
    } else {
        base.chars().take(64).collect()
    }
}

fn list_custom_voices(home: &Path) -> Vec<Value> {
    let dir = voices_dir(home);
    let mut items = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return items;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file()
            || !p
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Ok(prof) = VoiceProfile::load_from_file(&p) {
            items.push(json!({
                "id": stem,
                "name": prof.name,
                "model": prof.model,
                "created_at": prof.created_at,
                "embedding_dim": prof.speaker_emb.len(),
                "code_frames": prof.codes.as_ref().map(|c| c.len()).unwrap_or(0),
            }));
        }
    }
    items.sort_by(|a, b| {
        let an = a["name"].as_str().unwrap_or("");
        let bn = b["name"].as_str().unwrap_or("");
        an.cmp(bn)
    });
    items
}

fn encode_wav_pcm16_bytes(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        let q = (s.clamp(-1.0, 1.0) * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
        out.extend_from_slice(&q.to_le_bytes());
    }
    out
}

fn encode_audio_bytes(
    home: &Path,
    samples: &[f32],
    sample_rate: u32,
    format: &str,
) -> Result<(Vec<u8>, String), String> {
    match format {
        "wav" => Ok((
            encode_wav_pcm16_bytes(samples, sample_rate),
            "audio/wav".to_string(),
        )),
        "mp3" | "opus" | "flac" | "aac" => {
            let ffmpeg = resolve_ffmpeg(home).ok_or_else(|| {
                "Định dạng nén này cần FFmpeg trên máy. Bạn có thể chọn WAV để xuất ngay không cần cài thêm."
                    .to_string()
            })?;
            let id = uuid::Uuid::new_v4();
            let in_wav = std::env::temp_dir().join(format!("vieneu-studio-in-{id}.wav"));
            let (ext, codec_args, mime): (&str, &[&str], &'static str) = match format {
                "mp3" => ("mp3", &["-c:a", "libmp3lame", "-b:a", "192k"], "audio/mpeg"),
                "opus" => ("ogg", &["-c:a", "libopus", "-b:a", "96k"], "audio/ogg"),
                "flac" => ("flac", &["-c:a", "flac"], "audio/flac"),
                "aac" => ("m4a", &["-c:a", "aac", "-b:a", "160k"], "audio/mp4"),
                _ => unreachable!(),
            };
            let out_file = std::env::temp_dir().join(format!("vieneu-studio-out-{id}.{ext}"));
            write_wav_pcm16_mono(&in_wav, samples, sample_rate)?;

            let job = WinJobObject::new().map_err(|e| format!("Lỗi khởi tạo tiến trình: {e}"))?;
            let mut cmd = std::process::Command::new(&ffmpeg);
            cmd.arg("-y")
                .arg("-i")
                .arg(&in_wav)
                .args(codec_args)
                .arg(&out_file)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("Không chạy được FFmpeg: {e}"))?;
            let _ = job.assign_std_child(&child);
            let status = child
                .wait()
                .map_err(|e| format!("Lỗi chờ FFmpeg: {e}"))?;
            let _ = std::fs::remove_file(&in_wav);
            if !status.success() {
                let _ = std::fs::remove_file(&out_file);
                return Err(format!("FFmpeg không xuất được định dạng `{format}`."));
            }
            let bytes = std::fs::read(&out_file)
                .map_err(|e| format!("Không đọc được tệp `{format}`: {e}"))?;
            let _ = std::fs::remove_file(&out_file);
            Ok((bytes, mime.to_string()))
        }
        other => Err(format!("Định dạng `{other}` chưa được hỗ trợ.")),
    }
}

fn err_json(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "message": msg.into(),
            }
        })),
    )
        .into_response()
}

fn build_status_json(state: &DesktopState) -> Value {
    let home = &state.home;
    let base_dir = default_base_checkpoint_dir(home);
    let q8_path = default_q8_gguf_path(home);
    let enh_dir = default_enhanced_checkpoint_dir(home);
    let nano_dir = default_nano_checkpoint_dir(home);
    let codec_dir = default_codec_dir(home);
    let runtime_dir = home.join("runtime");
    let models_root = home.join("models");

    let (
        variant,
        backend_pref,
        want_cuda,
        idle_timeout_secs,
        backend_label,
        sample_rate,
        is_nano,
        model_loaded,
        last_error,
        fallback_notice,
    ) = {
        let m = state.read_meta();
        (
            m.variant.clone(),
            m.backend_pref,
            m.want_cuda,
            m.idle_timeout_secs,
            m.backend_label.clone(),
            m.sample_rate,
            m.is_nano,
            m.model_loaded.load(Ordering::Acquire),
            m.last_error.clone(),
            m.fallback_notice.clone(),
        )
    };

    let model_ready = is_variant_ready(home, &variant, backend_pref)
        || is_variant_ready(home, &variant, BackendPreference::Candle)
        || is_variant_ready(home, &variant, BackendPreference::Onnx);
    let clone_ready = clone_aux_assets_ready(home, &variant);
    let turbo_clone_ready = clone_aux_assets_ready(home, &ModelVariant::Base);
    let ffmpeg_ready = resolve_ffmpeg(home).is_some();
    let gpu = crate::cuda_runtime::inspect_gpu_support(home);

    let (ram_total_mb, ram_avail_mb) = match detect_system_memory_mb() {
        Some((t, a)) => (Some(t), Some(a)),
        None => (None, None),
    };
    let logical_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or_else(|_| cpu_threads());
    let physical_cores = cpu_threads();
    let simd_label = host_simd_label();
    let rec = recommend_model_for_hardware(
        ram_total_mb,
        ram_avail_mb,
        logical_cores,
        simd_label,
        gpu.gpu_driver_present || gpu.gpu_ready,
    );

    let q8_ready = is_variant_ready(home, &ModelVariant::TurboQ8Gguf, BackendPreference::Candle);
    let base_candle_ready =
        is_variant_ready(home, &ModelVariant::Base, BackendPreference::Candle)
            && has_safetensors_in_dir(&base_dir);
    let base_onnx_ready = is_variant_ready(home, &ModelVariant::Base, BackendPreference::Onnx)
        && has_onnx_turbo_in_dir(&base_dir);
    let enh_candle_ready =
        is_variant_ready(home, &ModelVariant::Enhanced, BackendPreference::Candle)
            && has_safetensors_in_dir(&enh_dir);
    let enh_onnx_ready = is_variant_ready(home, &ModelVariant::Enhanced, BackendPreference::Onnx)
        && has_onnx_turbo_in_dir(&enh_dir);
    let nano_ready = is_variant_ready(home, &ModelVariant::Nano, BackendPreference::Onnx);

    let codec_bytes = path_size_bytes(&codec_dir);
    let q8_bytes = path_size_bytes(&q8_path);
    let base_bytes = base_model_exclusive_bytes(&base_dir)
        + if base_candle_ready || base_onnx_ready {
            codec_bytes
        } else {
            0
        };
    let enh_bytes = path_size_bytes(&enh_dir);
    let nano_bytes = path_size_bytes(&nano_dir);
    let clone_bytes = clone_aux_bytes(home);

    let badge_for = |id: &str, default_badge: &str| -> String {
        if rec.model_id == id {
            "Khuyên dùng".to_string()
        } else {
            default_badge.to_string()
        }
    };

    let mut models = vec![
        json!({
            "id": "base",
            "title": "Bản Chuẩn · v3-Turbo Base",
            "subtitle": "Giọng tự nhiên, rõ nét nhất · ~0.7 GB RAM khi đọc",
            "badge": badge_for("base", "Chất lượng cao"),
            "approx_size": "~520 MB",
            "sample_rate": 48000,
            "ready": base_candle_ready || base_onnx_ready,
            "disk_bytes": base_bytes,
            "active": matches!(variant, ModelVariant::Base),
            "recommended": rec.model_id == "base",
            "recommend_reason": if rec.model_id == "base" { rec.reason.clone() } else { String::new() },
            "requires_token": false,
        }),
        json!({
            "id": "q8",
            "title": "Bản Gọn nhẹ · v3-Turbo Q8",
            "subtitle": "Tải nhanh, tiết kiệm dung lượng ổ đĩa",
            "badge": badge_for("q8", "Gọn nhẹ"),
            "approx_size": "~186 MB",
            "sample_rate": 48000,
            "ready": q8_ready,
            "disk_bytes": q8_bytes,
            "active": matches!(variant, ModelVariant::TurboQ8Gguf),
            "recommended": rec.model_id == "q8",
            "recommend_reason": if rec.model_id == "q8" { rec.reason.clone() } else { String::new() },
            "requires_token": false,
        }),
        json!({
            "id": "nano",
            "title": "Bản Siêu nhẹ · v3-Nano",
            "subtitle": "Dành cho máy ít RAM hoặc CPU đời cũ",
            "badge": badge_for("nano", "Máy yếu"),
            "approx_size": "~240 MB",
            "sample_rate": 24000,
            "ready": nano_ready,
            "disk_bytes": nano_bytes,
            "active": matches!(variant, ModelVariant::Nano),
            "recommended": rec.model_id == "nano",
            "recommend_reason": if rec.model_id == "nano" { rec.reason.clone() } else { String::new() },
            "requires_token": false,
        }),
        json!({
            "id": "enhanced",
            "title": "Bản Nâng cao · Enhanced",
            "subtitle": "Kho mở rộng trên HuggingFace (cần mã truy cập)",
            "badge": "HuggingFace",
            "approx_size": "~520 MB",
            "sample_rate": 48000,
            "ready": enh_candle_ready || enh_onnx_ready,
            "disk_bytes": enh_bytes,
            "active": matches!(variant, ModelVariant::Enhanced),
            "recommended": false,
            "requires_token": true,
            "gated_url": format!("https://huggingface.co/{VOICE_MODEL_ENHANCED}"),
        }),
        json!({
            "id": "clone_assets",
            "title": "Công cụ Nhân bản giọng",
            "subtitle": "Lọc ồn nền và học màu giọng từ mẫu thu",
            "badge": "Bổ trợ",
            "approx_size": "~95 MB",
            "sample_rate": 48000,
            "ready": turbo_clone_ready,
            "disk_bytes": clone_bytes,
            "active": false,
            "recommended": false,
            "requires_token": false,
        }),
    ];
    if gpu.can_download_cuda_runtime || gpu.cuda_runtime_bytes > 0 {
        models.push(json!({
            "id": "cuda_runtime",
            "title": "Tăng tốc GPU NVIDIA",
            "subtitle": "Dùng card rời NVIDIA (CUDA 12 & 13) để đọc nhanh hơn",
            "badge": "Tăng tốc GPU",
            "approx_size": "~475 MB",
            "sample_rate": 48000,
            "ready": gpu.cuda_runtime_ready,
            "disk_bytes": gpu.cuda_runtime_bytes,
            "active": want_cuda && gpu.cuda_runtime_ready,
            "recommended": false,
            "requires_token": false,
        }));
    }

    let mut custom_models = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&models_root) {
        let mut found: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if matches!(
                name,
                "vieneu-tts-v3-turbo"
                    | "vienue-v3-turbo-enhanced"
                    | "vieneu-tts-v3-nano"
                    | "moss-audio-tokenizer-nano"
                    | "preclean"
            ) {
                continue;
            }
            let has_gguf = std::fs::read_dir(&p).ok().is_some_and(|it| {
                it.flatten().any(|e| {
                    e.path()
                        .extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|x| x.eq_ignore_ascii_case("gguf"))
                })
            });
            if has_safetensors_in_dir(&p)
                || has_onnx_turbo_in_dir(&p)
                || p.join("vector_estimator.onnx").is_file()
                || has_gguf
            {
                found.push((name.to_string(), p));
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        for (slug, path) in found {
            let cv = ModelVariant::Custom(path.clone());
            custom_models.push(json!({
                "id": format!("custom:{slug}"),
                "title": slug.replace("external--", "Ngoài: ").replace("--", "/"),
                "subtitle": "Model ngoài / fine-tune đã cài trên máy",
                "badge": "Model ngoài",
                "approx_size": "",
                "sample_rate": if cv.is_nano_path(home) { 24000 } else { 48000 },
                "ready": is_variant_ready(home, &cv, BackendPreference::Auto),
                "disk_bytes": path_size_bytes(&path),
                "active": variant == cv,
                "recommended": false,
                "requires_token": false,
                "custom": true,
            }));
        }
    }

    let total_bytes = path_size_bytes(&models_root).saturating_add(path_size_bytes(&runtime_dir));

    json!({
        "brand": "VieNeu TTS Rust",
        "version": env!("CARGO_PKG_VERSION"),
        "hardware": {
            "cpu_cores": logical_cores,
            "physical_cores": physical_cores,
            "simd": simd_label,
            "ram_total_mb": ram_total_mb,
            "ram_avail_mb": ram_avail_mb,
            "gpu_detected": gpu.gpu_driver_present || gpu.gpu_ready,
            "cuda_major": gpu.detected_cuda_major,
            "recommended_model": rec.model_id,
            "recommended_title": rec.model_title,
            "recommended_size": rec.approx_size,
            "tier_label": rec.tier_label,
            "recommend_reason": rec.reason,
        },
        "runtime": {
            "active_model": variant_to_label(&variant),
            "model_title": variant_to_title(&variant),
            "model_ready": model_ready,
            "model_loaded": model_loaded,
            "device": if want_cuda { "gpu" } else { "cpu" },
            "backend_label": backend_label,
            "sample_rate": sample_rate,
            "is_nano": is_nano,
            "auto_release_ram": idle_timeout_secs > 0,
            "idle_timeout_secs": idle_timeout_secs,
            "clone_ready": clone_ready,
            "ffmpeg_ready": ffmpeg_ready,
            "gpu_compiled": gpu.gpu_compiled,
            "gpu_driver_present": gpu.gpu_driver_present,
            "cuda_runtime_ready": gpu.cuda_runtime_ready,
            "gpu_available": gpu.gpu_ready,
            "cuda_major": gpu.detected_cuda_major,
            "can_download_cuda_runtime": gpu.can_download_cuda_runtime,
            "ram_total_mb": ram_total_mb,
            "ram_avail_mb": ram_avail_mb,
            "downloads_dir": state.downloads_dir.to_string_lossy(),
            "last_error": last_error,
            "fallback_notice": fallback_notice,
        },
        "storage": {
            "total_bytes": total_bytes,
            "voices_count": list_custom_voices(home).len(),
            "models": models,
            "custom_models": custom_models,
        },
        "preferences": state.read_ui_prefs(),
        "download": state.downloads.snapshot(),
    })
}

// ============================================================================
// Router & Session Middleware
// ============================================================================

#[derive(Deserialize)]
struct SessionQuery {
    s: Option<String>,
}

async fn session_auth_middleware(
    State(state): State<DesktopState>,
    req: Request,
    next: Next,
) -> Response {
    let header_tok = req
        .headers()
        .get("x-vieneu-session")
        .and_then(|v| v.to_str().ok());
    let query_tok = req.uri().query().and_then(|q| {
        q.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            if k == "s" { Some(v) } else { None }
        })
    });
    let matched = header_tok.is_some_and(|t| t == state.session_token)
        || query_tok.is_some_and(|t| t == state.session_token);
    if !matched {
        return err_json(
            StatusCode::FORBIDDEN,
            "Phiên làm việc không hợp lệ. Vui lòng khởi động lại VieNeu TTS Rust.",
        );
    }
    next.run(req).await
}

fn static_resp(content_type: &'static str, body: String) -> Response {
    let mut resp = (StatusCode::OK, body).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn handle_index(
    State(state): State<DesktopState>,
    Query(q): Query<SessionQuery>,
) -> Response {
    let html = if q.s.as_deref() == Some(state.session_token.as_str()) {
        let script = format!(
            "<script>window.__VIENEU_SESSION__={};</script></head>",
            serde_json::to_string(&state.session_token).unwrap_or_else(|_| "\"\"".to_string())
        );
        UI_INDEX_HTML.replace("</head>", &script)
    } else {
        UI_INDEX_HTML.to_string()
    };
    static_resp("text/html; charset=utf-8", html)
}

async fn handle_styles() -> Response {
    static_resp("text/css; charset=utf-8", UI_STYLES_CSS.to_string())
}

async fn handle_icons() -> Response {
    static_resp("application/javascript; charset=utf-8", UI_ICONS_JS.to_string())
}

async fn handle_app_js() -> Response {
    static_resp("application/javascript; charset=utf-8", UI_APP_JS.to_string())
}

async fn handle_favicon() -> Response {
    static_resp("image/svg+xml", UI_FAVICON_SVG.to_string())
}

pub fn build_router(state: DesktopState) -> Router {
    let api = Router::new()
        .route("/status", get(handle_status))
        .route("/telemetry", get(handle_telemetry))
        .route("/settings", post(handle_settings))
        .route("/memory/release", post(handle_memory_release))
        .route("/synthesize", post(handle_synthesize))
        .route("/synthesize/events", get(handle_synthesize_events))
        .route("/synthesize/cancel", post(handle_synthesize_cancel))
        .route("/g2p", post(handle_g2p))
        .route("/voices", get(handle_voices_list))
        .route("/voices/import", post(handle_voice_import))
        .route("/voices/{id}", delete(handle_voice_delete).patch(handle_voice_patch))
        .route("/voices/{id}/export", get(handle_voice_export))
        .route("/clone/decode-preview", post(handle_clone_decode_preview))
        .route("/clone/test", post(handle_clone_test))
        .route("/clone/save", post(handle_clone_save))
        .route("/models/download", post(handle_models_download))
        .route("/models/download/events", get(handle_models_download_events))
        .route(
            "/models/import-local",
            post(handle_models_import_local).layer(DefaultBodyLimit::disable()),
        )
        .route("/models/storage/{target}", delete(handle_models_storage_delete))
        .route("/update/check", get(handle_update_check))
        .route("/update/install", post(handle_update_install))
        .route("/desktop/save-file", post(handle_save_file))
        .route("/desktop/open-downloads", post(handle_open_downloads))
        .route("/heartbeat", post(handle_heartbeat))
        .route("/window-closed", post(handle_window_closed))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            session_auth_middleware,
        ));

    Router::new()
        .route("/", get(handle_index))
        .route("/ui/styles.css", get(handle_styles))
        .route("/ui/icons.js", get(handle_icons))
        .route("/ui/app.js", get(handle_app_js))
        .route("/favicon.svg", get(handle_favicon))
        .nest("/api", api)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

// ============================================================================
// API Route Handlers
// ============================================================================

async fn handle_status(State(state): State<DesktopState>) -> Response {
    Json(build_status_json(&state)).into_response()
}

#[derive(Deserialize, Default)]
struct TelemetryQuery {
    #[serde(default)]
    force: Option<String>,
}

async fn handle_telemetry(
    State(state): State<DesktopState>,
    Query(q): Query<TelemetryQuery>,
) -> Response {
    let (want_cuda, backend_label, model_loaded) = {
        let m = state.read_meta();
        (
            m.want_cuda,
            m.backend_label.clone(),
            m.model_loaded.load(Ordering::Acquire),
        )
    };
    let force = q
        .force
        .as_deref()
        .is_some_and(|v| matches!(v, "1" | "true" | "yes"));
    let mon = state.telemetry.clone();
    match tokio::task::spawn_blocking(move || {
        mon.sample(want_cuda, &backend_label, model_loaded, force)
    })
    .await
    {
        Ok(snap) => Json(snap).into_response(),
        Err(_) => err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Không đọc được thông số phần cứng.",
        ),
    }
}

#[derive(Deserialize, Default)]
struct SettingsRequest {
    device: Option<String>,
    auto_release_ram: Option<bool>,
    active_model: Option<String>,
    ui: Option<PersistedUiPrefs>,
}

fn parse_model_choice(home: &Path, raw: &str) -> Result<ModelVariant, String> {
    let trimmed = raw.trim();
    if let Some(slug) = trimmed.strip_prefix("custom:") {
        let safe = validate_custom_slug(slug)?;
        return ModelVariant::from_label(&home.join("models").join(safe).to_string_lossy());
    }
    ModelVariant::from_label(trimmed)
}

async fn handle_settings(
    State(state): State<DesktopState>,
    Json(req): Json<SettingsRequest>,
) -> Response {
    if let Some(ui_patch) = req.ui {
        if let Ok(mut prefs) = state.ui_prefs.write() {
            prefs.merge_from(ui_patch);
        }
        if req.device.is_none() && req.auto_release_ram.is_none() && req.active_model.is_none() {
            state.persist_settings();
            return Json(build_status_json(&state)).into_response();
        }
    }

    let (mut variant, mut backend, mut want_cuda, mut idle_timeout_secs) = {
        let m = state.read_meta();
        (m.variant.clone(), m.backend_pref, m.want_cuda, m.idle_timeout_secs)
    };
    let mut fallback_notice: Option<String> = None;

    if let Some(ref raw_model) = req.active_model {
        match parse_model_choice(&state.home, raw_model) {
            Ok(v) => {
                backend = if matches!(v, ModelVariant::Nano) {
                    BackendPreference::Onnx
                } else {
                    BackendPreference::Auto
                };
                if matches!(v, ModelVariant::Nano) {
                    want_cuda = false;
                }
                variant = v;
            }
            Err(e) => return err_json(StatusCode::BAD_REQUEST, e),
        }
    }
    if let Some(ref dev) = req.device {
        match dev.trim().to_ascii_lowercase().as_str() {
            "cpu" => want_cuda = false,
            "gpu" | "cuda" | "metal" => {
                let gpu = crate::cuda_runtime::inspect_gpu_support(&state.home);
                if !gpu.gpu_ready {
                    if gpu.can_download_cuda_runtime {
                        return (
                            StatusCode::CONFLICT,
                            Json(json!({
                                "error": {
                                    "message": "Cần tải Bộ tăng tốc GPU NVIDIA CUDA trước khi bật GPU.",
                                    "needs_cuda_download": true,
                                }
                            })),
                        )
                            .into_response();
                    }
                    // Graceful automatic fallback to ONNX / CPU instead of locking the user out.
                    let onnx_ready = is_variant_ready(&state.home, &variant, BackendPreference::Onnx);
                    want_cuda = false;
                    if onnx_ready && !is_variant_ready(&state.home, &variant, BackendPreference::Candle) {
                        backend = BackendPreference::Onnx;
                    }
                    fallback_notice = Some(
                        "Máy không có GPU CUDA/Metal tương thích — đã tự động giữ chế độ ONNX / CPU ổn định."
                            .to_string(),
                    );
                } else if !has_cuda_onnx_provider(&state.home)
                    && let Err(e) = crate::cuda_runtime::ensure_windows_cuda_loaded(&state.home)
                {
                    want_cuda = false;
                    fallback_notice = Some(format!(
                        "Không nạp được GPU ({e}) — đã tự động chuyển về chế độ CPU ổn định."
                    ));
                } else {
                    want_cuda = !matches!(variant, ModelVariant::Nano);
                }
            }
            other => {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    format!("Thiết bị không hợp lệ: `{other}`."),
                );
            }
        }
    }
    if let Some(auto_rel) = req.auto_release_ram {
        idle_timeout_secs = if auto_rel { DEFAULT_IDLE_TIMEOUT_SECS } else { 0 };
    }

    let new_cfg = WorkerConfig {
        home: state.home.clone(),
        variant,
        backend,
        want_cuda,
        idle_timeout_secs,
    };
    let (rtx, rrx) = oneshot::channel();
    if state
        .tx
        .send(EngineCmd::Reconfigure {
            new_cfg,
            reply: rtx,
        })
        .await
        .is_err()
    {
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "Engine đang dừng.");
    }
    match rrx.await {
        Ok(Ok(())) => {
            if let Ok(mut m) = state.meta.write() {
                m.fallback_notice = fallback_notice;
            }
            state.persist_settings();
            Json(build_status_json(&state)).into_response()
        }
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Không thể cập nhật cài đặt."),
    }
}

async fn handle_memory_release(State(state): State<DesktopState>) -> Response {
    let (rtx, rrx) = oneshot::channel();
    if state.tx.send(EngineCmd::Unload { reply: rtx }).await.is_err() {
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "Engine đang dừng.");
    }
    let released = rrx.await.unwrap_or(false);
    Json(json!({
        "released": true,
        "was_loaded": released,
        "model_loaded": false,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct SynthesizeRequest {
    input: String,
    #[serde(default)]
    voice: String,
    #[serde(default = "default_wav")]
    response_format: String,
    #[serde(default)]
    opts: Option<SynthOverrides>,
    // Convenience top-level fields from the Studio UI
    speed: Option<f32>,
    prosody: Option<String>,
    style: Option<String>,
    emotion: Option<String>,
    emotion_strength: Option<f32>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    top_k: Option<usize>,
    repetition_penalty: Option<f32>,
    max_chars: Option<usize>,
    seed: Option<u64>,
    clone_candidates: Option<usize>,
    nano_steps: Option<usize>,
    nano_cfg: Option<f32>,
    nano_sway: Option<f32>,
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    track_progress: Option<bool>,
}

fn default_wav() -> String {
    "wav".to_string()
}

fn build_synth_params_from_request(req: &SynthesizeRequest) -> (SynthParams, f32, Option<u64>) {
    let mut ov = req.opts.clone().unwrap_or_default();
    if req.temperature.is_some() {
        ov.temperature = req.temperature;
    }
    if req.top_p.is_some() {
        ov.top_p = req.top_p;
    }
    if req.top_k.is_some() {
        ov.top_k = req.top_k;
    }
    if req.repetition_penalty.is_some() {
        ov.repetition_penalty = req.repetition_penalty;
    }
    if req.max_chars.is_some() {
        ov.max_chars = req.max_chars;
    }
    if req.clone_candidates.is_some() {
        ov.clone_candidates = req.clone_candidates;
    }
    if req.emotion_strength.is_some() {
        ov.emotion_strength = req.emotion_strength;
    }
    if req.nano_steps.is_some() {
        ov.steps = req.nano_steps;
    }
    if req.nano_cfg.is_some() {
        ov.cfg = req.nano_cfg;
    }
    if req.nano_sway.is_some() {
        ov.sway = req.nano_sway;
    }
    if let Some(ref p) = req.prosody {
        ov.prosody = serde_json::from_value(Value::String(p.clone())).ok();
    }
    if let Some(ref s) = req.style {
        ov.style = serde_json::from_value(Value::String(s.clone())).ok();
    }
    if let Some(ref e) = req.emotion {
        ov.emotion = serde_json::from_value(Value::String(e.clone())).ok();
    }
    let speed = req.speed.or(ov.speed).unwrap_or(1.0).clamp(0.5, 2.0);
    let seed = req.seed.or(ov.seed);
    let params = ov.apply(&SynthParams::default());
    (params, speed, seed)
}

struct CancelOnDrop {
    cancel: Arc<AtomicBool>,
    tracker: Option<(Arc<SynthTracker>, String)>,
    armed: bool,
}

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.store(true, Ordering::Release);
            if let Some((ref tracker, ref job_id)) = self.tracker {
                tracker.finish(job_id, "cancelled", 0.0, "Đã huỷ");
            }
        }
    }
}

fn cancelled_json() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "cancelled": true,
            "error": {
                "message": "Đã huỷ tạo giọng.",
                "cancelled": true,
            }
        })),
    )
        .into_response()
}

async fn handle_synthesize(
    State(state): State<DesktopState>,
    Json(req): Json<SynthesizeRequest>,
) -> Response {
    let text = req.input.trim().to_string();
    if text.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Vui lòng nhập văn bản cần đọc.");
    }
    let format = req.response_format.trim().to_ascii_lowercase();
    let voice = if req.voice.trim().is_empty() {
        state.read_meta().default_voice.clone()
    } else {
        req.voice.trim().to_string()
    };
    let custom_profile = load_saved_voice(&state.home, &voice);
    let (params, speed, seed) = build_synth_params_from_request(&req);

    let track = req.track_progress.unwrap_or(false);
    let tracked_job_id = if track {
        Some(
            req.job_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("synth-{}", uuid::Uuid::new_v4())),
        )
    } else {
        None
    };

    let (cancel, progress_handle) = if let Some(ref jid) = tracked_job_id {
        let flag = state.synth_tracker.begin(jid);
        (flag, Some((state.synth_tracker.clone(), jid.clone())))
    } else {
        (Arc::new(AtomicBool::new(false)), None)
    };

    let mut drop_guard = CancelOnDrop {
        cancel: cancel.clone(),
        tracker: progress_handle.clone(),
        armed: true,
    };

    let (rtx, rrx) = oneshot::channel();
    if state
        .tx
        .send(EngineCmd::Synthesize {
            text,
            voice,
            custom_profile,
            params,
            speed,
            seed,
            cancel: cancel.clone(),
            progress: progress_handle.clone(),
            reply: rtx,
        })
        .await
        .is_err()
    {
        if let Some(ref jid) = tracked_job_id {
            state
                .synth_tracker
                .finish(jid, "failed", 0.0, "Engine đang dừng.");
        }
        drop_guard.disarm();
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "Engine đang dừng.");
    }

    let out = match rrx.await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) if e == SYNTH_CANCELLED_ERR || cancel.load(Ordering::Acquire) => {
            if let Some(ref jid) = tracked_job_id {
                state.synth_tracker.finish(jid, "cancelled", 0.0, "Đã huỷ");
            }
            drop_guard.disarm();
            return cancelled_json();
        }
        Ok(Err(e)) => {
            if let Some(ref jid) = tracked_job_id {
                state.synth_tracker.finish(jid, "failed", 0.0, &e);
            }
            drop_guard.disarm();
            return err_json(StatusCode::BAD_REQUEST, e);
        }
        Err(_) => {
            if let Some(ref jid) = tracked_job_id {
                state
                    .synth_tracker
                    .finish(jid, "failed", 0.0, "Quá trình tổng hợp bị gián đoạn.");
            }
            drop_guard.disarm();
            return err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Quá trình tổng hợp bị gián đoạn.",
            );
        }
    };

    if cancel.load(Ordering::Acquire) {
        if let Some(ref jid) = tracked_job_id {
            state.synth_tracker.finish(jid, "cancelled", 0.0, "Đã huỷ");
        }
        drop_guard.disarm();
        return cancelled_json();
    }

    if let Some(ref jid) = tracked_job_id {
        state
            .synth_tracker
            .update(jid, "encoding", 96.0, "Đang hoàn tất…", out.seconds);
    }

    let home = state.home.clone();
    let encoded = tokio::task::spawn_blocking(move || {
        encode_audio_bytes(&home, &out.wav_samples, out.sample_rate, &format).map(|(b, mime)| {
            (
                b,
                mime,
                out.sample_rate,
                out.synth_ms,
                out.seconds,
                out.rtf,
            )
        })
    })
    .await;

    if cancel.load(Ordering::Acquire) {
        if let Some(ref jid) = tracked_job_id {
            state.synth_tracker.finish(jid, "cancelled", 0.0, "Đã huỷ");
        }
        drop_guard.disarm();
        return cancelled_json();
    }

    match encoded {
        Ok(Ok((bytes, mime, sr, synth_ms, seconds, rtf))) => {
            if let Some(ref jid) = tracked_job_id {
                state.synth_tracker.finish(jid, "completed", 100.0, "Hoàn tất");
            }
            drop_guard.disarm();
            let mut resp = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            let h = resp.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&synth_ms.to_string()) {
                h.insert(HeaderName::from_static("x-synth-ms"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&format!("{seconds:.3}")) {
                h.insert(HeaderName::from_static("x-audio-seconds"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&format!("{rtf:.3}")) {
                h.insert(HeaderName::from_static("x-rtf"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&sr.to_string()) {
                h.insert(HeaderName::from_static("x-sample-rate"), v);
            }
            resp
        }
        Ok(Err(e)) => {
            if let Some(ref jid) = tracked_job_id {
                state.synth_tracker.finish(jid, "failed", 0.0, &e);
            }
            drop_guard.disarm();
            err_json(StatusCode::BAD_REQUEST, e)
        }
        Err(e) => {
            let msg = format!("Lỗi xuất âm thanh: {e}");
            if let Some(ref jid) = tracked_job_id {
                state.synth_tracker.finish(jid, "failed", 0.0, &msg);
            }
            drop_guard.disarm();
            err_json(StatusCode::INTERNAL_SERVER_ERROR, msg)
        }
    }
}

async fn handle_synthesize_events(
    State(state): State<DesktopState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.synth_tracker.events.subscribe();
    let initial = serde_json::to_string(&state.synth_tracker.snapshot()).unwrap_or_default();
    let s = stream::unfold((Some(initial), rx), |(first, mut rx)| async move {
        if let Some(init) = first {
            return Some((Ok(Event::default().data(init)), (None, rx)));
        }
        loop {
            match rx.recv().await {
                Ok(msg) => return Some((Ok(Event::default().data(msg)), (None, rx))),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(s).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

#[derive(Deserialize, Default)]
struct CancelSynthesizeRequest {
    #[serde(default)]
    job_id: Option<String>,
}

async fn handle_synthesize_cancel(
    State(state): State<DesktopState>,
    body: Option<Json<CancelSynthesizeRequest>>,
) -> Response {
    let job_id = body.and_then(|Json(req)| req.job_id);
    let cancelled = state.synth_tracker.cancel(job_id.as_deref());
    Json(json!({
        "cancelled": cancelled,
        "synth": state.synth_tracker.snapshot(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct G2pRequest {
    input: String,
    prosody: Option<String>,
    style: Option<String>,
    emotion: Option<String>,
    emotion_strength: Option<f32>,
    max_chars: Option<usize>,
}

async fn handle_g2p(
    State(state): State<DesktopState>,
    Json(req): Json<G2pRequest>,
) -> Response {
    let text = req.input.trim().to_string();
    if text.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Vui lòng nhập văn bản để phân tích.");
    }
    let mut ov = SynthOverrides::default();
    ov.max_chars = req.max_chars;
    ov.emotion_strength = req.emotion_strength;
    if let Some(ref p) = req.prosody {
        ov.prosody = serde_json::from_value(Value::String(p.clone())).ok();
    }
    if let Some(ref s) = req.style {
        ov.style = serde_json::from_value(Value::String(s.clone())).ok();
    }
    if let Some(ref e) = req.emotion {
        ov.emotion = serde_json::from_value(Value::String(e.clone())).ok();
    }
    let params = ov.apply(&SynthParams::default());
    let (rtx, rrx) = oneshot::channel();
    if state
        .tx
        .send(EngineCmd::G2p {
            text,
            params,
            reply: rtx,
        })
        .await
        .is_err()
    {
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "Engine đang dừng.");
    }
    match rrx.await {
        Ok(Ok(chunks)) => {
            let arr: Vec<Value> = chunks
                .into_iter()
                .map(|c| {
                    json!({
                        "normalized": c.normalized,
                        "phonemes": c.phonemes,
                        "syllables": c.syllables,
                        "frame_cap": c.frame_cap,
                        "context": c.context,
                        "emotion": c.emotion,
                        "style_weights": c.style_weights,
                        "varispeed": c.varispeed,
                        "acoustic": c.acoustic,
                        "gap_secs": c.gap_secs,
                    })
                })
                .collect();
            Json(json!({ "chunks": arr })).into_response()
        }
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Không phân tích được G2P."),
    }
}

async fn handle_voices_list(State(state): State<DesktopState>) -> Response {
    let (default_voice, presets) = {
        let m = state.read_meta();
        (m.default_voice.clone(), m.preset_infos.clone())
    };
    let custom = list_custom_voices(&state.home);
    Json(json!({
        "default_voice": default_voice,
        "presets": presets,
        "custom": custom,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct PatchVoiceRequest {
    name: Option<String>,
    new_id: Option<String>,
    overwrite: Option<bool>,
}

async fn handle_voice_patch(
    State(state): State<DesktopState>,
    AxumPath(raw_id): AxumPath<String>,
    Json(req): Json<PatchVoiceRequest>,
) -> Response {
    let old_id = match sanitize_voice_id(&raw_id) {
        Ok(v) => v,
        Err(e) => return err_json(StatusCode::BAD_REQUEST, e),
    };
    let vdir = voices_dir(&state.home);
    let old_path = vdir.join(format!("{old_id}.json"));
    if !old_path.is_file() {
        return err_json(StatusCode::NOT_FOUND, format!("Không tìm thấy giọng `{old_id}`."));
    }
    let mut profile = match VoiceProfile::load_from_file(&old_path) {
        Ok(p) => p,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    if let Some(ref name) = req.name {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return err_json(StatusCode::BAD_REQUEST, "Tên giọng không được để trống.");
        }
        profile.name = trimmed.to_string();
    }
    let final_id = match req.new_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw_new) => match sanitize_voice_id(raw_new) {
            Ok(id) => id,
            Err(e) => return err_json(StatusCode::BAD_REQUEST, e),
        },
        None => old_id.clone(),
    };
    let new_path = vdir.join(format!("{final_id}.json"));
    if final_id != old_id && new_path.exists() && !req.overwrite.unwrap_or(false) {
        return err_json(
            StatusCode::CONFLICT,
            format!("Đã tồn tại giọng với id `{final_id}`."),
        );
    }
    if let Err(e) = profile.save_to_file(&new_path) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    if final_id != old_id {
        let _ = std::fs::remove_file(&old_path);
    }
    Json(json!({
        "updated": true,
        "id": final_id,
        "name": profile.name,
        "model": profile.model,
        "created_at": profile.created_at,
        "embedding_dim": profile.speaker_emb.len(),
        "code_frames": profile.codes.as_ref().map(|c| c.len()).unwrap_or(0),
    }))
    .into_response()
}

async fn handle_voice_delete(
    State(state): State<DesktopState>,
    AxumPath(raw_id): AxumPath<String>,
) -> Response {
    let id = match sanitize_voice_id(&raw_id) {
        Ok(v) => v,
        Err(e) => return err_json(StatusCode::BAD_REQUEST, e),
    };
    let path = voices_dir(&state.home).join(format!("{id}.json"));
    if !path.is_file() {
        return err_json(StatusCode::NOT_FOUND, format!("Không tìm thấy giọng `{id}`."));
    }
    if let Err(e) = std::fs::remove_file(&path) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("Không xoá được giọng: {e}"));
    }
    Json(json!({ "deleted": true, "id": id })).into_response()
}

async fn handle_voice_export(
    State(state): State<DesktopState>,
    AxumPath(raw_id): AxumPath<String>,
) -> Response {
    let id = match sanitize_voice_id(&raw_id) {
        Ok(v) => v,
        Err(e) => return err_json(StatusCode::BAD_REQUEST, e),
    };
    let path = voices_dir(&state.home).join(format!("{id}.json"));
    if !path.is_file() {
        return err_json(StatusCode::NOT_FOUND, format!("Không tìm thấy giọng `{id}`."));
    }
    let body = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("Lỗi đọc hồ sơ: {e}")),
    };
    let mut resp = (StatusCode::OK, body).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{id}.voice.json\"")) {
        h.insert(header::CONTENT_DISPOSITION, cd);
    }
    resp
}

#[derive(Deserialize)]
struct ImportVoiceEnvelope {
    id: Option<String>,
    name: Option<String>,
    overwrite: Option<bool>,
    profile: VoiceProfile,
}

async fn handle_voice_import(State(state): State<DesktopState>, Json(raw): Json<Value>) -> Response {
    let (id_opt, name_opt, overwrite, mut profile) = if raw.get("profile").is_some() {
        let env: ImportVoiceEnvelope = match serde_json::from_value(raw) {
            Ok(v) => v,
            Err(e) => {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    format!("Hồ sơ giọng không hợp lệ: {e}"),
                );
            }
        };
        (env.id, env.name, env.overwrite.unwrap_or(false), env.profile)
    } else {
        let p: VoiceProfile = match serde_json::from_value(raw) {
            Ok(v) => v,
            Err(e) => {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    format!("Hồ sơ VoiceProfile JSON không hợp lệ: {e}"),
                );
            }
        };
        (None, None, false, p)
    };

    if profile.speaker_emb.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Hồ sơ giọng thiếu dữ liệu đặc trưng.");
    }
    if let Some(n) = name_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        profile.name = n.to_string();
    }
    if profile.name.trim().is_empty() {
        profile.name = "Giọng đã nhập".to_string();
    }
    let voice_id = match id_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw_id) => match sanitize_voice_id(raw_id) {
            Ok(id) => id,
            Err(e) => return err_json(StatusCode::BAD_REQUEST, e),
        },
        None => slugify_name(&profile.name),
    };
    let dir = voices_dir(&state.home);
    let _ = std::fs::create_dir_all(&dir);
    let dest = dir.join(format!("{voice_id}.json"));
    if dest.exists() && !overwrite {
        return err_json(
            StatusCode::CONFLICT,
            format!("Đã tồn tại giọng với id `{voice_id}`."),
        );
    }
    if let Err(e) = profile.save_to_file(&dest) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    (
        StatusCode::CREATED,
        Json(json!({
            "imported": true,
            "id": voice_id,
            "name": profile.name,
            "model": profile.model,
            "created_at": profile.created_at,
            "embedding_dim": profile.speaker_emb.len(),
            "code_frames": profile.codes.as_ref().map(|c| c.len()).unwrap_or(0),
        })),
    )
        .into_response()
}

fn parse_bool_field(val: &str, default_val: bool) -> bool {
    match val.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default_val,
    }
}

async fn write_temp_ref_file(file_name: Option<String>, bytes: &[u8]) -> Result<PathBuf, String> {
    let ext = file_name
        .as_deref()
        .and_then(|n| Path::new(n).extension().and_then(|e| e.to_str()))
        .map(|s| s.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), "wav" | "mp3" | "m4a" | "flac" | "ogg" | "aac" | "webm"))
        .unwrap_or_else(|| "wav".to_string());
    let path = std::env::temp_dir().join(format!("vieneu-ref-{}.{ext}", uuid::Uuid::new_v4()));
    std::fs::write(&path, bytes).map_err(|e| format!("Không ghi được tệp mẫu tạm: {e}"))?;
    Ok(path)
}

async fn handle_clone_test(
    State(state): State<DesktopState>,
    mut multipart: Multipart,
) -> Response {
    let mut audio_bytes: Option<Vec<u8>> = None;
    let mut audio_name: Option<String> = None;
    let mut input = String::new();
    let mut denoise = true;
    let mut ref_codes = true;
    let mut candidates = 4usize;

    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "audio" | "file" => {
                audio_name = field.file_name().map(str::to_string);
                match field.bytes().await {
                    Ok(b) => audio_bytes = Some(b.to_vec()),
                    Err(e) => return err_json(StatusCode::BAD_REQUEST, format!("Lỗi đọc tệp âm thanh: {e}")),
                }
            }
            "input" | "text" => {
                input = field.text().await.unwrap_or_default();
            }
            "denoise" => {
                denoise = parse_bool_field(&field.text().await.unwrap_or_default(), true);
            }
            "ref_codes" | "use_ref_codes" => {
                ref_codes = parse_bool_field(&field.text().await.unwrap_or_default(), true);
            }
            "candidates" | "clone_candidates" => {
                if let Ok(v) = field.text().await.unwrap_or_default().trim().parse::<usize>() {
                    candidates = v.clamp(1, 4);
                }
            }
            _ => {}
        }
    }

    let Some(bytes) = audio_bytes.filter(|b| !b.is_empty()) else {
        return err_json(StatusCode::BAD_REQUEST, "Vui lòng chọn tệp âm thanh mẫu hoặc thu micro trước.");
    };
    let text = input.trim().to_string();
    if text.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Vui lòng nhập câu đọc thử.");
    }
    let ref_path = match write_temp_ref_file(audio_name, &bytes).await {
        Ok(p) => p,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let mut params = SynthParams::default();
    params.denoise = denoise;
    params.use_ref_codes = ref_codes;
    params.clone_candidates = candidates;

    let (rtx, rrx) = oneshot::channel();
    if state
        .tx
        .send(EngineCmd::CloneTest {
            ref_path,
            text,
            params,
            reply: rtx,
        })
        .await
        .is_err()
    {
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "Engine đang dừng.");
    }

    match rrx.await {
        Ok(Ok(out)) => {
            let wav = encode_wav_pcm16_bytes(&out.wav_samples, out.sample_rate);
            let mut resp = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "audio/wav")
                .body(Body::from(wav))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            let h = resp.headers_mut();
            if let Some(secs) = out.secs_score
                && let Ok(v) = HeaderValue::from_str(&format!("{secs:.4}"))
            {
                h.insert(HeaderName::from_static("x-clone-secs"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&out.synth_ms.to_string()) {
                h.insert(HeaderName::from_static("x-synth-ms"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&format!("{:.3}", out.seconds)) {
                h.insert(HeaderName::from_static("x-audio-seconds"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&out.sample_rate.to_string()) {
                h.insert(HeaderName::from_static("x-sample-rate"), v);
            }
            resp
        }
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e),
        Err(_) => err_json(StatusCode::INTERNAL_SERVER_ERROR, "Lỗi đọc thử giọng nhân bản."),
    }
}

async fn handle_clone_save(
    State(state): State<DesktopState>,
    mut multipart: Multipart,
) -> Response {
    let mut audio_bytes: Option<Vec<u8>> = None;
    let mut audio_name: Option<String> = None;
    let mut name = String::new();
    let mut custom_id = String::new();
    let mut denoise = true;
    let mut ref_codes = true;

    while let Ok(Some(field)) = multipart.next_field().await {
        let fname = field.name().unwrap_or("").to_string();
        match fname.as_str() {
            "audio" | "file" => {
                audio_name = field.file_name().map(str::to_string);
                match field.bytes().await {
                    Ok(b) => audio_bytes = Some(b.to_vec()),
                    Err(e) => return err_json(StatusCode::BAD_REQUEST, format!("Lỗi đọc tệp âm thanh: {e}")),
                }
            }
            "name" => name = field.text().await.unwrap_or_default(),
            "id" => custom_id = field.text().await.unwrap_or_default(),
            "denoise" => denoise = parse_bool_field(&field.text().await.unwrap_or_default(), true),
            "ref_codes" | "use_ref_codes" => {
                ref_codes = parse_bool_field(&field.text().await.unwrap_or_default(), true)
            }
            _ => {}
        }
    }

    let Some(bytes) = audio_bytes.filter(|b| !b.is_empty()) else {
        return err_json(StatusCode::BAD_REQUEST, "Vui lòng chọn tệp âm thanh mẫu hoặc thu micro.");
    };
    let display_name = name.trim().to_string();
    if display_name.is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "Vui lòng đặt tên cho giọng nhân bản.");
    }
    let id = if custom_id.trim().is_empty() {
        slugify_name(&display_name)
    } else {
        match sanitize_voice_id(&custom_id) {
            Ok(v) => v,
            Err(e) => return err_json(StatusCode::BAD_REQUEST, e),
        }
    };

    let ref_path = match write_temp_ref_file(audio_name, &bytes).await {
        Ok(p) => p,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let (rtx, rrx) = oneshot::channel();
    if state
        .tx
        .send(EngineCmd::CloneSave {
            ref_path,
            name: display_name.clone(),
            denoise,
            use_ref_codes: ref_codes,
            reply: rtx,
        })
        .await
        .is_err()
    {
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "Engine đang dừng.");
    }

    let profile = match rrx.await {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return err_json(StatusCode::BAD_REQUEST, e),
        Err(_) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "Không lưu được hồ sơ giọng."),
    };
    let dir = voices_dir(&state.home);
    let _ = std::fs::create_dir_all(&dir);
    let dest = dir.join(format!("{id}.json"));
    if let Err(e) = profile.save_to_file(&dest) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, e);
    }

    (
        StatusCode::CREATED,
        Json(json!({
            "saved": true,
            "id": id,
            "name": profile.name,
            "embedding_dim": profile.speaker_emb.len(),
            "code_frames": profile.codes.as_ref().map(|c| c.len()).unwrap_or(0),
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct DownloadRequest {
    model: Option<String>,
    hf_repo: Option<String>,
    hf_rev: Option<String>,
    hf_endpoint: Option<String>,
    hf_token: Option<String>,
    activate_gpu: Option<bool>,
}

async fn handle_models_download(
    State(state): State<DesktopState>,
    Json(req): Json<DownloadRequest>,
) -> Response {
    let mut opts = DownloadOptions::default();
    opts.include_base = false;
    opts.include_q8_gguf = false;
    opts.include_nano = false;
    opts.include_enhanced = false;
    opts.include_clone_assets = false;
    opts.ort_flavor = OrtDownloadFlavor::None;

    if let Some(ref ep) = req.hf_endpoint {
        let trimmed = ep.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            opts.hf_endpoint = trimmed.to_string();
        }
    }
    if let Some(ref tok) = req.hf_token {
        let trimmed = tok.trim();
        if !trimmed.is_empty() {
            opts.hf_token = Some(trimmed.to_string());
        }
    }

    let custom_repo = req
        .hf_repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let activate_variant: Option<ModelVariant>;
    let target_label: String;

    if let Some(raw_repo) = custom_repo {
        let (repo, detected_rev) = match normalize_hf_repo_input(&raw_repo) {
            Ok(pair) => pair,
            Err(e) => return err_json(StatusCode::BAD_REQUEST, e),
        };
        opts.custom_hf_repo = Some(repo.clone());
        opts.custom_hf_rev = req
            .hf_rev
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(detected_rev);
        let slug = repo.replace('/', "--");
        activate_variant = Some(ModelVariant::Custom(state.home.join("models").join(slug)));
        target_label = format!("custom:{repo}");
    } else {
        let key = req
            .model
            .as_deref()
            .unwrap_or("q8")
            .trim()
            .to_ascii_lowercase();
        match key.as_str() {
            "q8" | "gguf" => {
                opts.include_q8_gguf = true;
                activate_variant = Some(ModelVariant::TurboQ8Gguf);
                target_label = "q8".to_string();
            }
            "base" => {
                opts.include_base = true;
                activate_variant = Some(ModelVariant::Base);
                target_label = "base".to_string();
            }
            "nano" => {
                opts.include_nano = true;
                opts.backend = BackendPreference::Onnx;
                opts.ort_flavor = OrtDownloadFlavor::Cpu;
                activate_variant = Some(ModelVariant::Nano);
                target_label = "nano".to_string();
            }
            "enhanced" => {
                opts.include_enhanced = true;
                activate_variant = Some(ModelVariant::Enhanced);
                target_label = "enhanced".to_string();
            }
            "clone_assets" | "clone" => {
                opts.include_clone_assets = true;
                opts.ort_flavor = OrtDownloadFlavor::Cpu;
                let active_variant = state.read_meta().variant.clone();
                if matches!(active_variant, ModelVariant::Nano)
                    && is_variant_ready(&state.home, &ModelVariant::Nano, BackendPreference::Onnx)
                {
                    opts.include_nano = true;
                    opts.backend = BackendPreference::Onnx;
                } else if is_variant_ready(
                    &state.home,
                    &ModelVariant::Base,
                    BackendPreference::Candle,
                ) && has_safetensors_in_dir(&default_base_checkpoint_dir(&state.home))
                {
                    opts.include_base = true;
                } else {
                    opts.include_q8_gguf = true;
                }
                activate_variant = None;
                target_label = "clone_assets".to_string();
            }
            "cuda_runtime" | "cuda" => {
                let start_msg = "Đang chuẩn bị tải Bộ tăng tốc GPU NVIDIA CUDA…".to_string();
                if let Err(e) = state.downloads.try_begin("cuda_runtime", &start_msg) {
                    return err_json(StatusCode::CONFLICT, e);
                }
                let dl = state.downloads.clone();
                let cb: DownloadProgressCallback = Arc::new(move |ev| dl.on_progress(ev));
                let home = state.home.clone();
                let state_clone = state.clone();
                let activate_gpu = req.activate_gpu.unwrap_or(false);
                tokio::spawn(async move {
                    match crate::cuda_runtime::download_windows_cuda12_runtime(
                        crate::cuda_runtime::NVIDIA_REDIST_BASE_URL,
                        &home,
                        Some(cb),
                    )
                    .await
                    {
                        Ok(()) => {
                            if activate_gpu
                                && crate::cuda_runtime::ensure_windows_cuda_loaded(&home).is_ok()
                            {
                                let (variant, backend, idle) = {
                                    let m = state_clone.read_meta();
                                    (m.variant.clone(), m.backend_pref, m.idle_timeout_secs)
                                };
                                let want_cuda = !matches!(variant, ModelVariant::Nano);
                                let (rtx, rrx) = oneshot::channel();
                                let _ = state_clone
                                    .tx
                                    .send(EngineCmd::Reconfigure {
                                        new_cfg: WorkerConfig {
                                            home: home.clone(),
                                            variant,
                                            backend,
                                            want_cuda,
                                            idle_timeout_secs: idle,
                                        },
                                        reply: rtx,
                                    })
                                    .await;
                                let _ = rrx.await;
                                state_clone.persist_settings();
                            }
                            state_clone.downloads.finish_ok(
                                "Đã tải xong Bộ tăng tốc GPU NVIDIA CUDA (tương thích Driver CUDA 12 & 13)!".to_string(),
                            );
                        }
                        Err(e) => state_clone.downloads.finish_err(e),
                    }
                });
                return (
                    StatusCode::ACCEPTED,
                    Json(json!({
                        "started": true,
                        "target": "cuda_runtime",
                        "download": state.downloads.snapshot(),
                    })),
                )
                    .into_response();
            }
            other => {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    format!("Gói model không hợp lệ: `{other}`."),
                );
            }
        }
    }

    let start_msg = format!("Đang chuẩn bị tải `{target_label}`…");
    if let Err(e) = state.downloads.try_begin(&target_label, &start_msg) {
        return err_json(StatusCode::CONFLICT, e);
    }

    let dl = state.downloads.clone();
    let cb: DownloadProgressCallback = Arc::new(move |ev| dl.on_progress(ev));
    opts.progress = Some(cb);

    let was_ready = {
        let m = state.read_meta();
        is_variant_ready(&state.home, &m.variant, m.backend_pref)
    };
    let home = state.home.clone();
    let state_clone = state.clone();
    let target_done = target_label.clone();

    tokio::spawn(async move {
        match download_models_with_options(&home, &opts).await {
            Ok(_) => {
                if !was_ready
                    && let Some(new_variant) = activate_variant
                    && is_variant_ready(&home, &new_variant, opts.backend)
                {
                    let (idle, keep_gpu) = {
                        let m = state_clone.read_meta();
                        (m.idle_timeout_secs, m.want_cuda && !matches!(new_variant, ModelVariant::Nano))
                    };
                    let (rtx, rrx) = oneshot::channel();
                    let _ = state_clone
                        .tx
                        .send(EngineCmd::Reconfigure {
                            new_cfg: WorkerConfig {
                                home: home.clone(),
                                variant: new_variant,
                                backend: opts.backend,
                                want_cuda: keep_gpu,
                                idle_timeout_secs: idle,
                            },
                            reply: rtx,
                        })
                        .await;
                    let _ = rrx.await;
                    state_clone.persist_settings();
                }
                state_clone
                    .downloads
                    .finish_ok(format!("Đã tải xong `{target_done}` và sẵn sàng sử dụng!"));
            }
            Err(e) => state_clone.downloads.finish_err(e),
        }
    });

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "started": true,
            "target": target_label,
            "download": state.downloads.snapshot(),
        })),
    )
        .into_response()
}

async fn handle_models_download_events(
    State(state): State<DesktopState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.downloads.events.subscribe();
    let initial = serde_json::to_string(&state.downloads.snapshot()).unwrap_or_default();
    let s = stream::unfold((Some(initial), rx), |(first, mut rx)| async move {
        if let Some(init) = first {
            return Some((Ok(Event::default().data(init)), (None, rx)));
        }
        loop {
            match rx.recv().await {
                Ok(msg) => return Some((Ok(Event::default().data(msg)), (None, rx))),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(s).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

async fn unload_if_needed(state: &DesktopState, needed: bool) {
    if !needed {
        return;
    }
    let (rtx, rrx) = oneshot::channel();
    if state.tx.send(EngineCmd::Unload { reply: rtx }).await.is_ok() {
        let _ = rrx.await;
    }
}

async fn handle_models_storage_delete(
    State(state): State<DesktopState>,
    AxumPath(target): AxumPath<String>,
) -> Response {
    if state.downloads.is_running() {
        return err_json(StatusCode::CONFLICT, "Không thể xoá model khi đang tải xuống.");
    }
    let target_trim = target.trim();
    let home = &state.home;
    let base_dir = default_base_checkpoint_dir(home);
    let enh_dir = default_enhanced_checkpoint_dir(home);
    let nano_dir = default_nano_checkpoint_dir(home);
    let codec_dir = default_codec_dir(home);
    let active_label = variant_to_label(&state.read_meta().variant);

    let freed_bytes: u64 = match target_trim {
        "q8" => {
            unload_if_needed(&state, active_label == "q8").await;
            let gguf_dir = base_dir.join("gguf");
            if gguf_dir.is_dir() {
                remove_dir_counting(&gguf_dir)
            } else {
                remove_file_counting(&default_q8_gguf_path(home))
            }
        }
        "base" => {
            unload_if_needed(&state, active_label == "base").await;
            let mut freed = 0u64;
            for sub in ["update", "onnx_update", "onnx_int8", "onnx"] {
                freed += remove_dir_counting(&base_dir.join(sub));
            }
            for f in [
                "model.safetensors",
                "config.json",
                "tokenizer.json",
                "vieneu_prefill.onnx",
                "vieneu_v3_heads.npz",
            ] {
                freed += remove_file_counting(&base_dir.join(f));
            }
            if !has_safetensors_in_dir(&enh_dir) && !has_onnx_turbo_in_dir(&enh_dir) {
                freed += remove_dir_counting(&codec_dir);
            }
            freed
        }
        "nano" => {
            unload_if_needed(&state, active_label == "nano").await;
            let mut freed = remove_dir_counting(&nano_dir);
            freed += remove_file_counting(&home.join("models").join("voices_v3_nano.json"));
            freed
        }
        "enhanced" => {
            unload_if_needed(&state, active_label == "enhanced").await;
            let mut freed = remove_dir_counting(&enh_dir);
            if !has_safetensors_in_dir(&base_dir) && !has_onnx_turbo_in_dir(&base_dir) {
                freed += remove_dir_counting(&codec_dir);
            }
            freed
        }
        "clone_assets" => {
            let mut freed = 0u64;
            for (dir, files) in [
                (&base_dir, &["speaker_encoder.onnx", "denoiser.onnx"][..]),
                (&enh_dir, &["speaker_encoder.onnx", "denoiser.onnx"][..]),
                (
                    &nano_dir,
                    &[
                        "speaker_encoder.onnx",
                        "codec_encoder.onnx",
                        "reference_encoder.onnx",
                    ][..],
                ),
            ] {
                for f in files {
                    freed += remove_file_counting(&dir.join(f));
                }
            }
            freed
        }
        "cuda_runtime" => {
            let (was_gpu, variant, backend, idle) = {
                let m = state.read_meta();
                (m.want_cuda, m.variant.clone(), m.backend_pref, m.idle_timeout_secs)
            };
            if was_gpu {
                let (rtx, rrx) = oneshot::channel();
                let _ = state
                    .tx
                    .send(EngineCmd::Reconfigure {
                        new_cfg: WorkerConfig {
                            home: state.home.clone(),
                            variant,
                            backend,
                            want_cuda: false,
                            idle_timeout_secs: idle,
                        },
                        reply: rtx,
                    })
                    .await;
                let _ = rrx.await;
                state.persist_settings();
            }
            crate::cuda_runtime::delete_cuda_runtime_dir(home)
        }
        other => {
            let Some(raw_slug) = other.strip_prefix("custom:") else {
                return err_json(StatusCode::BAD_REQUEST, format!("Mục lưu trữ không hợp lệ: `{other}`."));
            };
            let slug = match validate_custom_slug(raw_slug) {
                Ok(s) => s,
                Err(e) => return err_json(StatusCode::BAD_REQUEST, e),
            };
            let dir = home.join("models").join(&slug);
            if !dir.exists() {
                return err_json(StatusCode::NOT_FOUND, format!("Không tìm thấy model `{slug}`."));
            }
            let active_variant = state.read_meta().variant.clone();
            unload_if_needed(&state, active_variant == ModelVariant::Custom(dir.clone())).await;
            if dir.is_dir() {
                remove_dir_counting(&dir)
            } else {
                remove_file_counting(&dir)
            }
        }
    };

    Json(json!({
        "deleted": true,
        "target": target_trim,
        "freed_bytes": freed_bytes,
    }))
    .into_response()
}

// ============================================================================
// Reference Audio Preview Decoder (Fallback for Trimmer)
// ============================================================================

async fn handle_clone_decode_preview(
    State(state): State<DesktopState>,
    mut multipart: Multipart,
) -> Response {
    let mut audio_bytes: Option<Vec<u8>> = None;
    let mut audio_name: Option<String> = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        if matches!(name.as_str(), "audio" | "file") {
            audio_name = field.file_name().map(str::to_string);
            match field.bytes().await {
                Ok(b) => audio_bytes = Some(b.to_vec()),
                Err(e) => {
                    return err_json(
                        StatusCode::BAD_REQUEST,
                        format!("Lỗi đọc tệp âm thanh mẫu: {e}"),
                    );
                }
            }
        }
    }

    let Some(bytes) = audio_bytes.filter(|b| !b.is_empty()) else {
        return err_json(
            StatusCode::BAD_REQUEST,
            "Vui lòng chọn tệp âm thanh mẫu trước.",
        );
    };

    let tmp_path = match write_temp_ref_file(audio_name, &bytes).await {
        Ok(p) => p,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let home = state.home.clone();
    let decoded = tokio::task::spawn_blocking(move || {
        let res = read_wav_any_mono_f32(&home, &tmp_path).map(|(wav, sr)| {
            let orig_secs = wav.len() as f64 / sr.max(1) as f64;
            let max_samples = (sr as usize).saturating_mul(120);
            let clipped = if wav.len() > max_samples {
                &wav[..max_samples]
            } else {
                &wav[..]
            };
            let (out_wav, out_sr) = if sr > 24_000 {
                (resample_sinc_mono(clipped, sr, 24_000), 24_000)
            } else {
                (clipped.to_vec(), sr)
            };
            (encode_wav_pcm16_bytes(&out_wav, out_sr), orig_secs, out_sr)
        });
        let _ = std::fs::remove_file(&tmp_path);
        res
    })
    .await;

    match decoded {
        Ok(Ok((wav_bytes, orig_secs, out_sr))) => {
            let mut resp = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "audio/wav")
                .body(Body::from(wav_bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            let h = resp.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&format!("{orig_secs:.3}")) {
                h.insert(HeaderName::from_static("x-original-duration"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&out_sr.to_string()) {
                h.insert(HeaderName::from_static("x-sample-rate"), v);
            }
            resp
        }
        Ok(Err(e)) => err_json(StatusCode::BAD_REQUEST, e),
        Err(e) => err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Không giải mã được âm thanh xem trước: {e}"),
        ),
    }
}

// ============================================================================
// External Local Model Import (`.gguf` file or model folder)
// ============================================================================

#[derive(Deserialize)]
struct ImportLocalModelRequest {
    local_path: String,
    name: Option<String>,
}

fn dir_contains_supported_model(dir: &Path) -> bool {
    if has_safetensors_in_dir(dir)
        || has_onnx_turbo_in_dir(dir)
        || dir.join("vector_estimator.onnx").is_file()
    {
        return true;
    }
    std::fs::read_dir(dir).ok().is_some_and(|it| {
        it.flatten().any(|e| {
            e.path()
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case("gguf"))
        })
    })
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<u64, String> {
    std::fs::create_dir_all(dst)
        .map_err(|e| format!("Không tạo được thư mục `{}`: {e}", dst.display()))?;
    let mut copied = 0u64;
    let entries = std::fs::read_dir(src)
        .map_err(|e| format!("Không đọc được thư mục `{}`: {e}", src.display()))?;
    for entry in entries.flatten() {
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        if sp.is_dir() {
            copied = copied.saturating_add(copy_dir_recursive(&sp, &dp)?);
        } else if sp.is_file() {
            let n = std::fs::copy(&sp, &dp)
                .map_err(|e| format!("Lỗi sao chép `{}`: {e}", sp.display()))?;
            copied = copied.saturating_add(n);
        }
    }
    Ok(copied)
}

async fn maybe_activate_first_model(state: &DesktopState, dest_dir: PathBuf) {
    let was_ready = {
        let m = state.read_meta();
        is_variant_ready(&state.home, &m.variant, m.backend_pref)
    };
    if was_ready {
        return;
    }
    let cv = ModelVariant::Custom(dest_dir);
    if !is_variant_ready(&state.home, &cv, BackendPreference::Auto) {
        return;
    }
    let (idle, keep_gpu) = {
        let m = state.read_meta();
        (m.idle_timeout_secs, m.want_cuda)
    };
    let (rtx, rrx) = oneshot::channel();
    if state
        .tx
        .send(EngineCmd::Reconfigure {
            new_cfg: WorkerConfig {
                home: state.home.clone(),
                variant: cv,
                backend: BackendPreference::Auto,
                want_cuda: keep_gpu,
                idle_timeout_secs: idle,
            },
            reply: rtx,
        })
        .await
        .is_ok()
    {
        let _ = rrx.await;
        state.persist_settings();
    }
}

async fn handle_models_import_local(
    State(state): State<DesktopState>,
    req: Request,
) -> Response {
    const MAX_GGUF_UPLOAD_BYTES: u64 = 2 * 1024 * 1024 * 1024;
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if content_type.starts_with("application/json") {
        let bytes = match axum::body::to_bytes(req.into_body(), 1024 * 1024).await {
            Ok(b) => b,
            Err(e) => {
                return err_json(StatusCode::BAD_REQUEST, format!("Yêu cầu JSON không hợp lệ: {e}"));
            }
        };
        let payload: ImportLocalModelRequest = match serde_json::from_slice(&bytes) {
            Ok(p) => p,
            Err(e) => {
                return err_json(StatusCode::BAD_REQUEST, format!("Thiếu trường local_path: {e}"));
            }
        };
        let src = PathBuf::from(payload.local_path.trim().trim_matches('"'));
        if !src.exists() {
            return err_json(
                StatusCode::BAD_REQUEST,
                format!("Không tìm thấy đường dẫn model: `{}`.", src.display()),
            );
        }
        let stem_raw = payload
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                src.file_stem()
                    .or_else(|| src.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("model_ngoai")
                    .to_string()
            });
        let slug = format!("external--{}", slugify_name(&stem_raw));
        let dest_dir = state.home.join("models").join(&slug);
        if dest_dir.exists() {
            let _ = std::fs::remove_dir_all(&dest_dir);
        }
        let src_clone = src.clone();
        let dest_clone = dest_dir.clone();
        let copy_res = tokio::task::spawn_blocking(move || -> Result<u64, String> {
            if src_clone.is_file() {
                let is_gguf = src_clone
                    .extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| x.eq_ignore_ascii_case("gguf"));
                if !is_gguf {
                    return Err("Tệp model ngoài cần có định dạng `.gguf` (hoặc chọn cả thư mục model).".to_string());
                }
                std::fs::create_dir_all(&dest_clone)
                    .map_err(|e| format!("Không tạo được thư mục model: {e}"))?;
                let fname = src_clone
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("model.gguf");
                std::fs::copy(&src_clone, dest_clone.join(fname))
                    .map_err(|e| format!("Không sao chép được tệp model: {e}"))
            } else if src_clone.is_dir() {
                if !dir_contains_supported_model(&src_clone) {
                    return Err("Thư mục không chứa tệp `.gguf`, `.safetensors` hoặc ONNX hợp lệ.".to_string());
                }
                copy_dir_recursive(&src_clone, &dest_clone)
            } else {
                Err("Đường dẫn model không hợp lệ.".to_string())
            }
        })
        .await;

        match copy_res {
            Ok(Ok(bytes_copied)) => {
                maybe_activate_first_model(&state, dest_dir).await;
                return (
                    StatusCode::CREATED,
                    Json(json!({
                        "imported": true,
                        "id": format!("custom:{slug}"),
                        "bytes": bytes_copied,
                    })),
                )
                    .into_response();
            }
            Ok(Err(e)) => return err_json(StatusCode::BAD_REQUEST, e),
            Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("Lỗi nhập model: {e}")),
        }
    }

    if content_type.starts_with("multipart/form-data") {
        let mut multipart =
            match <Multipart as axum::extract::FromRequest<DesktopState>>::from_request(req, &state)
                .await
            {
            Ok(mp) => mp,
            Err(_) => {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    "Không đọc được dữ liệu tệp tải lên.",
                );
            }
        };
        let mut custom_name: Option<String> = None;
        let mut imported_slug: Option<String> = None;
        let mut imported_bytes = 0u64;
        let mut dest_dir_opt: Option<PathBuf> = None;

        while let Ok(Some(mut field)) = multipart.next_field().await {
            let fname = field.name().unwrap_or("").to_string();
            if fname == "name" {
                let t = field.text().await.unwrap_or_default();
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    custom_name = Some(trimmed.to_string());
                }
            } else if matches!(fname.as_str(), "file" | "model") {
                let orig_name = field
                    .file_name()
                    .map(sanitize_output_filename)
                    .unwrap_or_else(|| "external_model.gguf".to_string());
                let is_gguf = Path::new(&orig_name)
                    .extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| x.eq_ignore_ascii_case("gguf"));
                if !is_gguf {
                    return err_json(
                        StatusCode::BAD_REQUEST,
                        "Vui lòng chọn tệp `.gguf` hợp lệ khi tải trực tiếp từ trình duyệt.",
                    );
                }
                let stem = custom_name.clone().unwrap_or_else(|| {
                    Path::new(&orig_name)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("model_ngoai")
                        .to_string()
                });
                let slug = format!("external--{}", slugify_name(&stem));
                let dest_dir = state.home.join("models").join(&slug);
                if let Err(e) = std::fs::create_dir_all(&dest_dir) {
                    return err_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Không tạo được thư mục model: {e}"),
                    );
                }
                let part_path = dest_dir.join(format!("{orig_name}.part"));
                let final_path = dest_dir.join(&orig_name);
                let mut f = match std::fs::File::create(&part_path) {
                    Ok(file) => file,
                    Err(e) => {
                        return err_json(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("Không tạo được tệp model: {e}"),
                        );
                    }
                };
                let mut total = 0u64;
                loop {
                    match field.chunk().await {
                        Ok(Some(chunk)) => {
                            total = total.saturating_add(chunk.len() as u64);
                            if total > MAX_GGUF_UPLOAD_BYTES {
                                drop(f);
                                let _ = std::fs::remove_file(&part_path);
                                return err_json(
                                    StatusCode::PAYLOAD_TOO_LARGE,
                                    "Tệp `.gguf` vượt quá giới hạn 2 GB.",
                                );
                            }
                            if let Err(e) = f.write_all(&chunk) {
                                drop(f);
                                let _ = std::fs::remove_file(&part_path);
                                return err_json(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    format!("Lỗi ghi tệp model: {e}"),
                                );
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            drop(f);
                            let _ = std::fs::remove_file(&part_path);
                            return err_json(
                                StatusCode::BAD_REQUEST,
                                format!("Lỗi đọc luồng tệp tải lên: {e}"),
                            );
                        }
                    }
                }
                let _ = f.flush();
                drop(f);
                if total == 0 {
                    let _ = std::fs::remove_file(&part_path);
                    return err_json(StatusCode::BAD_REQUEST, "Tệp `.gguf` tải lên đang rỗng.");
                }
                if final_path.exists() {
                    let _ = std::fs::remove_file(&final_path);
                }
                if let Err(e) = std::fs::rename(&part_path, &final_path) {
                    return err_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Không lưu được tệp model: {e}"),
                    );
                }
                imported_slug = Some(slug);
                imported_bytes = total;
                dest_dir_opt = Some(dest_dir);
            }
        }

        if let (Some(slug), Some(dest_dir)) = (imported_slug, dest_dir_opt) {
            maybe_activate_first_model(&state, dest_dir).await;
            return (
                StatusCode::CREATED,
                Json(json!({
                    "imported": true,
                    "id": format!("custom:{slug}"),
                    "bytes": imported_bytes,
                })),
            )
                .into_response();
        }
        return err_json(StatusCode::BAD_REQUEST, "Không tìm thấy tệp `.gguf` trong yêu cầu.");
    }

    err_json(
        StatusCode::BAD_REQUEST,
        "Định dạng yêu cầu nhập model không được hỗ trợ.",
    )
}

// ============================================================================
// GitHub Release Auto-Updater & Changelog API
// ============================================================================

async fn handle_update_check() -> Response {
    match crate::updater::check_github_updates(crate::updater::DEFAULT_RELEASES_API_URL).await {
        Ok(info) => Json(info).into_response(),
        Err(e) => err_json(StatusCode::BAD_GATEWAY, e),
    }
}

#[derive(Deserialize)]
struct InstallUpdateRequest {
    download_url: String,
    asset_name: String,
    checksum_url: Option<String>,
    launch: Option<bool>,
}

async fn handle_update_install(
    State(state): State<DesktopState>,
    Json(req): Json<InstallUpdateRequest>,
) -> Response {
    if !crate::updater::is_allowed_update_url(&req.download_url) {
        return err_json(
            StatusCode::BAD_REQUEST,
            "Đường dẫn cập nhật không thuộc kho GitHub chính thức của VieNeu TTS Rust.",
        );
    }
    let start_msg = format!("Đang tải bản cập nhật `{}` từ GitHub Releases…", req.asset_name);
    if let Err(e) = state.downloads.try_begin("app_update", &start_msg) {
        return err_json(StatusCode::CONFLICT, e);
    }

    let dl = state.downloads.clone();
    let cb: DownloadProgressCallback = Arc::new(move |ev| dl.on_progress(ev));
    let updates_dir = state.home.join("updates");
    let download_url = req.download_url;
    let asset_name = req.asset_name;
    let checksum_url = req.checksum_url;
    let launch = req.launch.unwrap_or(true);
    let state_clone = state.clone();

    tokio::spawn(async move {
        match crate::updater::download_update_asset(
            &download_url,
            &asset_name,
            checksum_url.as_deref(),
            &updates_dir,
            Some(cb),
        )
        .await
        {
            Ok(saved_path) => {
                if launch {
                    match crate::updater::launch_downloaded_installer(&saved_path) {
                        Ok(should_exit) => {
                            state_clone.downloads.finish_ok(if should_exit {
                                format!(
                                    "Đã mở trình cài đặt `{}` — ứng dụng sẽ đóng để cập nhật.",
                                    asset_name
                                )
                            } else {
                                format!(
                                    "Đã tải & mở gói cài đặt `{}`! Hãy làm theo hướng dẫn trên màn hình.",
                                    asset_name
                                )
                            });
                            if should_exit {
                                let (rtx, rrx) = oneshot::channel();
                                if state_clone
                                    .tx
                                    .send(EngineCmd::Unload { reply: rtx })
                                    .await
                                    .is_ok()
                                {
                                    let _ = rrx.await;
                                }
                                tokio::time::sleep(Duration::from_millis(650)).await;
                                std::process::exit(0);
                            }
                        }
                        Err(e) => {
                            state_clone.downloads.finish_ok(format!(
                                "Đã tải xong tại `{}` ({e}).",
                                saved_path.display()
                            ));
                        }
                    }
                } else {
                    state_clone
                        .downloads
                        .finish_ok(format!("Đã tải xong bản cập nhật tại `{}`!", saved_path.display()));
                }
            }
            Err(e) => state_clone.downloads.finish_err(e),
        }
    });

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "started": true,
            "target": "app_update",
            "download": state.downloads.snapshot(),
        })),
    )
        .into_response()
}

// ============================================================================
// Desktop File Saving & Explorer Integration
// ============================================================================

#[derive(Deserialize)]
struct SaveFileRequest {
    file_name: String,
    base64_data: String,
}

fn sanitize_output_filename(raw: &str) -> String {
    let base = Path::new(raw.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("vieneu_audio.wav");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() {
        "vieneu_audio.wav".to_string()
    } else {
        trimmed.to_string()
    }
}

fn unique_dest_path(folder: &Path, file_name: &str) -> PathBuf {
    let candidate = folder.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let p = Path::new(file_name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("audio");
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
    for idx in 2..=9999 {
        let next = if ext.is_empty() {
            format!("{stem} ({idx})")
        } else {
            format!("{stem} ({idx}).{ext}")
        };
        let path = folder.join(next);
        if !path.exists() {
            return path;
        }
    }
    folder.join(format!("{stem}_{}.wav", uuid::Uuid::new_v4()))
}

fn resolve_writable_exports_dir(state: &DesktopState) -> Result<PathBuf, String> {
    if std::fs::create_dir_all(&state.downloads_dir).is_ok() {
        return Ok(state.downloads_dir.clone());
    }
    let fallback = state.home.join("exports");
    std::fs::create_dir_all(&fallback)
        .map_err(|e| format!("Không tạo được thư mục lưu tệp: {e}"))?;
    Ok(fallback)
}

async fn handle_save_file(
    State(state): State<DesktopState>,
    Json(req): Json<SaveFileRequest>,
) -> Response {
    let bytes = match base64::engine::general_purpose::STANDARD.decode(req.base64_data.trim()) {
        Ok(b) => b,
        Err(e) => return err_json(StatusCode::BAD_REQUEST, format!("Dữ liệu tệp không hợp lệ: {e}")),
    };
    let folder = match resolve_writable_exports_dir(&state) {
        Ok(p) => p,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let safe_name = sanitize_output_filename(&req.file_name);
    let mut dest = unique_dest_path(&folder, &safe_name);
    let mut final_folder = folder.clone();
    if let Err(e) = std::fs::write(&dest, &bytes) {
        // Retry in app-home exports if OS denied writing inside ~/Downloads (e.g. macOS TCC).
        let fallback = state.home.join("exports");
        if folder != fallback && std::fs::create_dir_all(&fallback).is_ok() {
            dest = unique_dest_path(&fallback, &safe_name);
            if let Err(e2) = std::fs::write(&dest, &bytes) {
                return err_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Không ghi được tệp: {e2}"),
                );
            }
            final_folder = fallback;
        } else {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("Không ghi được tệp: {e}"));
        }
    }
    let final_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&safe_name)
        .to_string();
    Json(json!({
        "saved": true,
        "file_name": final_name,
        "saved_path": dest.to_string_lossy(),
        "folder": final_folder.to_string_lossy(),
    }))
    .into_response()
}

async fn handle_open_downloads(State(state): State<DesktopState>) -> Response {
    let folder = resolve_writable_exports_dir(&state).unwrap_or_else(|_| state.home.clone());
    #[cfg(target_os = "windows")]
    let spawn_res = {
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.arg(&folder).creation_flags(CREATE_NO_WINDOW);
        cmd.spawn()
    };
    #[cfg(target_os = "macos")]
    let spawn_res = std::process::Command::new("open").arg(&folder).spawn();
    #[cfg(target_os = "linux")]
    let spawn_res = std::process::Command::new("xdg-open").arg(&folder).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let spawn_res: std::io::Result<std::process::Child> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "unsupported OS",
    ));

    let ok = spawn_res.is_ok();
    Json(json!({
        "ok": ok,
        "folder": folder.to_string_lossy(),
    }))
    .into_response()
}

async fn handle_heartbeat(State(state): State<DesktopState>) -> Response {
    state.heartbeat.ping();
    Json(json!({ "ok": true })).into_response()
}

async fn handle_window_closed(State(state): State<DesktopState>) -> Response {
    state.heartbeat.mark_closed();
    Json(json!({ "ok": true })).into_response()
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;
    use tower::ServiceExt;

    fn make_test_state() -> (DesktopState, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("vieneu-desktop-test-{}", uuid::Uuid::new_v4()));
        let dl = root.join("downloads");
        std::fs::create_dir_all(&root).unwrap();
        let cfg = WorkerConfig::default_for_home(root.clone());
        let loaded = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::channel::<EngineCmd>(16);
        let (state, meta) = DesktopState::new(
            root.clone(),
            dl.clone(),
            "test-token-123".to_string(),
            &cfg,
            tx,
            loaded.clone(),
        );
        let meta_clone = meta.clone();
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    EngineCmd::Reconfigure { new_cfg, reply } => {
                        sync_meta_unloaded(&meta_clone, &new_cfg, None);
                        let _ = reply.send(Ok(()));
                    }
                    EngineCmd::Unload { reply } => {
                        let was = loaded.swap(false, Ordering::AcqRel);
                        let _ = reply.send(was);
                    }
                    _ => {}
                }
            }
        });
        (state, root, dl)
    }

    #[tokio::test]
    async fn test_defaults_cpu_auto_release_and_session_auth() {
        let (state, root, _) = make_test_state();
        let app = build_router(state);

        // Unauthenticated /api/status must return 403
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Authenticated via header works and defaults to CPU + auto-release RAM (20s)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/status")
                    .header("x-vieneu-session", "test-token-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 256 * 1024).await.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["runtime"]["device"], "cpu");
        assert_eq!(v["runtime"]["auto_release_ram"], true);
        assert_eq!(v["runtime"]["idle_timeout_secs"], 20);
        assert_eq!(v["runtime"]["model_loaded"], false);

        // Query param ?s= also works (used by SSE EventSource & export links)
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/voices?s=test-token-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let vbytes = axum::body::to_bytes(resp.into_body(), 256 * 1024).await.unwrap();
        let vv: Value = serde_json::from_slice(&vbytes).unwrap();
        assert!(vv["presets"].as_array().unwrap().len() >= 10);

        // Index injects session token only when ?s= matches
        let idx = app
            .oneshot(
                Request::builder()
                    .uri("/?s=test-token-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let ib = axum::body::to_bytes(idx.into_body(), 256 * 1024).await.unwrap();
        let html = String::from_utf8(ib.to_vec()).unwrap();
        assert!(html.contains("__VIENEU_SESSION__"));
        assert!(!html.contains("apiKeyModal"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_settings_memory_voice_crud_storage_and_save_file() {
        let (state, root, dl) = make_test_state();
        std::fs::create_dir_all(root.join("models/vieneu-tts-v3-turbo/gguf")).unwrap();
        std::fs::write(
            root.join("models/vieneu-tts-v3-turbo/gguf/vieneu-v3-turbo-q8_0.gguf"),
            b"fake-gguf",
        )
        .unwrap();
        let app = build_router(state);

        // Disable auto-release succeeds
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header("x-vieneu-session", "test-token-123")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"auto_release_ram":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let b = axum::body::to_bytes(resp.into_body(), 128 * 1024).await.unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["runtime"]["auto_release_ram"], false);
        assert_eq!(v["runtime"]["idle_timeout_secs"], 0);

        // GPU toggle succeeds only when a GPU accelerator is actually compiled/available
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header("x-vieneu-session", "test-token-123")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"device":"gpu"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        if vieneu_tts::candle_has_compiled_gpu() {
            assert_eq!(resp.status(), StatusCode::OK);
            let gb = axum::body::to_bytes(resp.into_body(), 128 * 1024).await.unwrap();
            let gv: Value = serde_json::from_slice(&gb).unwrap();
            assert_eq!(gv["runtime"]["device"], "gpu");
        } else {
            // Gracefully keeps CPU mode with a friendly fallback notice instead of hard-failing.
            assert_eq!(resp.status(), StatusCode::OK);
            let gb = axum::body::to_bytes(resp.into_body(), 128 * 1024).await.unwrap();
            let gv: Value = serde_json::from_slice(&gb).unwrap();
            assert_eq!(gv["runtime"]["device"], "cpu");
            assert!(gv["runtime"]["fallback_notice"].as_str().is_some());
        }

        // Manual memory release
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/memory/release")
                    .header("x-vieneu-session", "test-token-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Voice import -> traversal rejected -> rename -> export -> delete
        let import_body = json!({
            "id": "demo_voice",
            "profile": {
                "format": 1,
                "name": "Demo Voice",
                "model": "test",
                "created_at": "2027-01-01T00:00:00Z",
                "speaker_emb": [0.1, 0.2, 0.3],
                "codes": [[1, 2, 3]]
            }
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/voices/import")
                    .header("x-vieneu-session", "test-token-123")
                    .header("content-type", "application/json")
                    .body(Body::from(import_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/api/voices/demo_voice")
                    .header("x-vieneu-session", "test-token-123")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"new_id":"../escape"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/api/voices/demo_voice")
                    .header("x-vieneu-session", "test-token-123")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"name":"Giọng Mới","new_id":"giong_moi"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/voices/giong_moi/export?s=test-token-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/voices/giong_moi")
                    .header("x-vieneu-session", "test-token-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // External local `.gguf` import
        let fake_gguf = root.join("my_finetune.gguf");
        std::fs::write(&fake_gguf, b"GGUFfake").unwrap();
        let imp_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/models/import-local")
                    .header("x-vieneu-session", "test-token-123")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({ "local_path": fake_gguf.to_string_lossy() }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(imp_resp.status(), StatusCode::CREATED);
        let imp_b = axum::body::to_bytes(imp_resp.into_body(), 128 * 1024).await.unwrap();
        let imp_v: Value = serde_json::from_slice(&imp_b).unwrap();
        assert_eq!(imp_v["imported"], true);

        // Storage delete traversal rejected & q8 deleted
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/models/storage/custom:..bad")
                    .header("x-vieneu-session", "test-token-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/models/storage/q8")
                    .header("x-vieneu-session", "test-token-123")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Save file collision handling
        let payload = json!({
            "file_name": "../../clip.wav",
            "base64_data": base64::engine::general_purpose::STANDARD.encode(b"RIFFWAVE"),
        });
        let r1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/desktop/save-file")
                    .header("x-vieneu-session", "test-token-123")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let r2 = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/desktop/save-file")
                    .header("x-vieneu-session", "test-token-123")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        assert!(dl.join("clip.wav").is_file());
        assert!(dl.join("clip (2).wav").is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_hardware_model_recommendation_tiers() {
        let low = recommend_model_for_hardware(Some(3584), Some(1500), 4, "AVX2", false);
        assert_eq!(low.model_id, "nano");

        let legacy_cpu = recommend_model_for_hardware(Some(8192), Some(4200), 4, "SSE2", false);
        assert_eq!(legacy_cpu.model_id, "q8");

        let std_pc = recommend_model_for_hardware(Some(8192), Some(4200), 4, "AVX2", false);
        assert_eq!(std_pc.model_id, "base");

        let strong_gpu = recommend_model_for_hardware(Some(16384), Some(9000), 8, "AVX2", true);
        assert_eq!(strong_gpu.model_id, "base");

        let strong_cpu = recommend_model_for_hardware(Some(32768), Some(20000), 12, "AVX-512", false);
        assert_eq!(strong_cpu.model_id, "base");
    }

    #[test]
    fn test_plan_backend_fallback_tiers() {
        let full = plan_backend_fallback_tiers(true, false, true, true, true, true);
        assert_eq!(full.len(), 3);
        assert_eq!(full[0].2, "candle_gpu");
        assert_eq!(full[1].2, "onnx_gpu");
        assert_eq!(full[2].2, "candle_cpu");

        let no_candle_gpu = plan_backend_fallback_tiers(true, false, false, true, true, true);
        assert_eq!(no_candle_gpu[0].2, "onnx_gpu");
        assert_eq!(no_candle_gpu[1].2, "candle_cpu");

        let cpu_only = plan_backend_fallback_tiers(false, false, true, true, true, true);
        assert_eq!(cpu_only.len(), 1);
        assert!(!cpu_only[0].1);

        let nano = plan_backend_fallback_tiers(true, true, true, true, true, true);
        assert_eq!(nano.len(), 1);
        assert_eq!(nano[0].2, "onnx_cpu");
    }

    #[test]
    fn test_normalize_hf_repo_input() {
        assert_eq!(
            normalize_hf_repo_input("pnnbao-ump/VieNeu-TTS-v3-turbo").unwrap(),
            ("pnnbao-ump/VieNeu-TTS-v3-turbo".to_string(), None)
        );
        assert_eq!(
            normalize_hf_repo_input(
                "https://huggingface.co/pnnbao-ump/VieNeu-TTS-v3-turbo-enhanced/tree/dev?foo=bar"
            )
            .unwrap(),
            (
                "pnnbao-ump/VieNeu-TTS-v3-turbo-enhanced".to_string(),
                Some("dev".to_string())
            )
        );
        assert!(normalize_hf_repo_input("invalid_repo").is_err());
        assert!(normalize_hf_repo_input("owner/../escape").is_err());
    }

    #[tokio::test]
    async fn test_synthesize_cancel_endpoint_and_tracker() {
        let (state, root, _dl) = make_test_state();
        let flag = state.synth_tracker.begin("job-42");
        state
            .synth_tracker
            .update("job-42", "running", 45.0, "Đang tạo giọng…", 1.8);
        assert!(!flag.load(Ordering::Acquire));

        let app = build_router(state.clone());

        // Mismatched job_id should not cancel the active job
        let miss = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/synthesize/cancel")
                    .header("x-vieneu-session", "test-token-123")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "job_id": "other-job" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(miss.status(), StatusCode::OK);
        assert!(!flag.load(Ordering::Acquire));

        // Matching job_id cancels immediately and sets tracker snapshot state
        let hit = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/synthesize/cancel")
                    .header("x-vieneu-session", "test-token-123")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "job_id": "job-42" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hit.status(), StatusCode::OK);
        assert!(flag.load(Ordering::Acquire));
        assert_eq!(state.synth_tracker.snapshot().state, "cancelled");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_desktop_settings_persist_and_reload_across_restart() {
        let (state, root, _) = make_test_state();
        let app = build_router(state);

        // Save both engine setting (auto_release_ram=false) and UI prefs via /api/settings
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/settings")
                    .header("x-vieneu-session", "test-token-123")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "auto_release_ram": false,
                            "ui": {
                                "theme": "light",
                                "selected_voice": "Ngọc Huyền",
                                "speed": 1.15,
                                "format": "mp3",
                                "prosody": "expressive",
                                "emotion": "happy",
                                "emotion_strength": 1.4
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 256 * 1024).await.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["runtime"]["auto_release_ram"], false);
        assert_eq!(v["preferences"]["theme"], "light");
        assert_eq!(v["preferences"]["selected_voice"], "Ngọc Huyền");
        assert_eq!(v["preferences"]["format"], "mp3");

        // Simulate app restart by calling WorkerConfig::load_for_home on the same directory
        let (reloaded_cfg, reloaded_ui) = WorkerConfig::load_for_home(root.clone());
        assert_eq!(reloaded_cfg.idle_timeout_secs, 0);
        assert_eq!(reloaded_ui.theme.as_deref(), Some("light"));
        assert_eq!(reloaded_ui.selected_voice.as_deref(), Some("Ngọc Huyền"));
        assert_eq!(reloaded_ui.format.as_deref(), Some("mp3"));
        assert_eq!(reloaded_ui.prosody.as_deref(), Some("expressive"));
        assert_eq!(reloaded_ui.emotion.as_deref(), Some("happy"));
        assert!((reloaded_ui.speed.unwrap() - 1.15).abs() < 1e-4);

        let _ = std::fs::remove_dir_all(&root);
    }
}
