//! Loads and serves GGUF, bgmasr ONNX and TinyASR speech models.
//!
//! The engine is a process-wide singleton behind `Arc<Mutex<..>>`: a
//! transcribe.cpp session may only be used by one thread at a time, which the
//! mutex guarantees. Model selection is read from marker files in filesDir
//! (written by `ModelsActivity`): an imported model if one is selected, the
//! bundled model otherwise — with the bundled model as fallback if the
//! imported one fails to load. The model used before the current one stays
//! loaded too if the phone has the memory, so switching back is instant.

use once_cell::sync::Lazy;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use jni::objects::{GlobalRef, JObject};
use jni::JNIEnv;

use crate::{assets, ctc_engine::CtcEngine, ggml_hooks::AbortFlag, tiny_engine::TinyEngine};

/// File in filesDir naming the imported model (a file under `models/`) to use
/// instead of the bundled model. Absent or empty = bundled model.
const ACTIVE_MODEL_FILE: &str = "active_model";
/// File in filesDir with an optional language hint — a locale like `en-US`
/// or `auto`. Absent or empty = let the model autodetect.
const MODEL_LANGUAGE_FILE: &str = "model_language";
/// File in filesDir with the last explicitly chosen language (written by
/// `ModelStore.setActiveLanguage`); used for models that need a language.
const LAST_EXPLICIT_LANGUAGE_FILE: &str = "last_explicit_language";
/// Language for such models when none was ever chosen (`ModelStore.LANG_BG`).
const DEFAULT_EXPLICIT_LANGUAGE: &str = "bg-BG";
/// Marker file in filesDir: when present, models that support translation
/// (e.g. Whisper) translate speech to English instead of transcribing it.
/// Ignored by models without translation support.
const MODEL_TRANSLATE_FILE: &str = "model_translate";
/// Optional file in filesDir with the CPU thread count for inference.
/// Absent/invalid/0 = default (all cores).
const MODEL_THREADS_FILE: &str = "model_threads";

/// Longest audio passed to the model in one run (60 s). Offline conformer
/// models use full self-attention, whose cost grows quadratically with input
/// length — an unbounded shared audio file would exhaust memory on a phone.
/// Longer input is split at quiet points and the texts joined.
const MAX_RUN_SAMPLES: usize = 60 * 16_000;
/// When splitting, search this far back from the hard boundary for the
/// quietest point so words aren't cut mid-syllable.
const SPLIT_SEARCH_SAMPLES: usize = 10 * 16_000;

/// Length of the next piece of `samples` to transcribe in one model run:
/// everything if it fits, otherwise up to the quietest point near the limit.
pub fn next_run_len(samples: &[f32]) -> usize {
    if samples.len() <= MAX_RUN_SAMPLES {
        samples.len()
    } else {
        crate::audio::find_quietest_split(
            samples,
            MAX_RUN_SAMPLES - SPLIT_SEARCH_SAMPLES,
            MAX_RUN_SAMPLES,
        )
    }
}

/// True if `samples` is long enough that [`next_run_len`] would split it.
pub fn exceeds_one_run(samples: &[f32]) -> bool {
    samples.len() > MAX_RUN_SAMPLES
}

enum Backend {
    Transcribe {
        session: transcribe_cpp::Session,
        task: transcribe_cpp::Task,
        run_ext: Option<transcribe_cpp::RunExtension>,
        whisper_turbo: bool,
    },
    Ctc(CtcEngine),
    Tiny(TinyEngine),
}

/// A loaded session plus the options applied to every run.
pub struct Engine {
    backend: Backend,
    language: Option<String>,
    translate: bool,
    /// True for models without an automatic language mode (Canary): an
    /// empty/auto hint is replaced with the last explicit language.
    needs_language: bool,
    path: PathBuf,
    threads: i32,
    last_used: Option<Instant>,
}

/// Where the time of one transcription went, from the moment the recording
/// stopped. `Display` gives the log line; the fields can be stored with the
/// recording.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TranscriptionStats {
    /// File name of the model.
    pub model: String,
    pub language: Option<String>,
    pub threads: i32,
    pub audio_ms: u64,
    /// Loading (or waiting for the load of) the model.
    pub load_ms: u64,
    /// Waiting for other work on the engine, including a phrase of this
    /// recording that was still being transcribed.
    pub wait_ms: u64,
    /// Running the model after the stop.
    pub run_ms: u64,
    /// All of the above plus bookkeeping: what the user waited.
    pub total_ms: u64,
    /// Audio whose text was already final when the recording stopped.
    pub ahead_ms: u64,
    /// Memory pages the process had to fetch back from storage or swap since
    /// the stop. Thousands mean that the model had been evicted from memory.
    pub page_ins: u64,
}

impl std::fmt::Display for TranscriptionStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = |ms: u64| ms as f64 / 1000.0;
        write!(
            f,
            "transcribed {:.1}s audio in {:.2}s: load {:.2}s, wait {:.2}s, run {:.2}s; \
             {:.1}s done while recording; {} page-ins; {} ({}), {} threads",
            s(self.audio_ms),
            s(self.total_ms),
            s(self.load_ms),
            s(self.wait_ms),
            s(self.run_ms),
            s(self.ahead_ms),
            self.page_ins,
            self.model,
            self.language.as_deref().unwrap_or("auto"),
            self.threads
        )
    }
}

/// Major page faults of this process so far.
pub(crate) fn page_ins() -> u64 {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    usage.ru_majflt as u64
}

fn is_onnx_model(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("onnx"))
}

fn is_tiny_model(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tzf"))
}

/// True for models that cannot run without a language hint (Canary). Mirrors
/// `ModelStore.isCanaryModel`.
fn model_needs_language(model_path: &Path) -> bool {
    !is_onnx_model(model_path)
        && model_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().contains("canary"))
}

/// The language to run with: `language`, or for a model that needs one and
/// got none, the last explicitly chosen language (Bulgarian by default).
fn effective_language(
    needs_language: bool,
    language: Option<String>,
    files_dir: &Path,
) -> Option<String> {
    if language.is_some() || !needs_language {
        return language;
    }
    Some(
        read_config(&files_dir.join(LAST_EXPLICIT_LANGUAGE_FILE))
            .filter(|l| !l.eq_ignore_ascii_case("auto"))
            .unwrap_or_else(|| DEFAULT_EXPLICIT_LANGUAGE.to_string()),
    )
}

impl Engine {
    fn load(
        model_path: &Path,
        language: Option<String>,
        files_dir: &Path,
        translate: bool,
        threads: i32,
    ) -> Result<Engine, String> {
        if !model_path.is_file() {
            return Err(format!("model file not found: {}", model_path.display()));
        }
        let needs_language = model_needs_language(model_path);
        let language = effective_language(needs_language, language, files_dir);
        let started = Instant::now();
        let backend = if is_onnx_model(model_path) {
            Backend::Ctc(CtcEngine::load(model_path, threads as usize)?)
        } else if is_tiny_model(model_path) {
            Backend::Tiny(TinyEngine::load(model_path, threads as usize)?)
        } else {
            read_ahead(model_path);
            Self::load_gguf(model_path, translate, threads)?
        };
        log::info!(
            "loaded {} in {:.2}s",
            model_path.display(),
            started.elapsed().as_secs_f64()
        );
        Ok(Self {
            backend,
            language,
            translate,
            needs_language,
            path: model_path.to_path_buf(),
            threads,
            last_used: None,
        })
    }

    fn load_gguf(model_path: &Path, translate: bool, threads: i32) -> Result<Backend, String> {
        check_cpu_features()?;
        let model = transcribe_cpp::Model::load(model_path).map_err(|e| e.to_string())?;
        // Translation is gated on the model's capabilities: models without it
        // (e.g. Parakeet) silently keep transcribing, so the setting can stay
        // on while switching models.
        let supports_translate = model
            .capabilities()
            .map(|c| c.supports_translate)
            .unwrap_or(false);
        let task = if translate && supports_translate {
            transcribe_cpp::Task::Translate
        } else {
            if translate {
                log::info!("translate requested but unsupported by this model; transcribing");
            }
            transcribe_cpp::Task::Transcribe
        };
        // Whisper Turbo advertises translation but was distilled without it.
        let whisper_turbo = model.variant().contains("turbo");
        // Whisper's stock recipe re-decodes a chunk at up to five higher
        // temperatures when its quality gates fail, so one noisy chunk can
        // cost several full decodes. For an interactive app a single greedy
        // pass is the better trade: worst case is a worse line of text, not
        // a multiplied wait. temperature_inc = 0 turns the retry ladder off;
        // models that don't take the whisper run extension are unaffected.
        let run_ext = if model.accepts_ext(
            transcribe_cpp::ExtSlot::Run,
            transcribe_cpp::sys::TRANSCRIBE_EXT_KIND_WHISPER_RUN,
        ) {
            Some(transcribe_cpp::RunExtension::Whisper(
                transcribe_cpp::WhisperRunOptions {
                    temperature_inc: Some(0.0),
                    ..Default::default()
                },
            ))
        } else {
            None
        };

        log::info!(
            "engine: {} threads, task {:?}, single-pass decode: {}",
            threads,
            task,
            run_ext.is_some()
        );
        let options = transcribe_cpp::SessionOptions {
            n_threads: threads,
            ..Default::default()
        };
        let session = model.session_with(&options).map_err(|e| e.to_string())?;
        Ok(Backend::Transcribe {
            session,
            task,
            run_ext,
            whisper_turbo,
        })
    }

    fn ready_status(&self) -> &'static str {
        match &self.backend {
            Backend::Ctc(_)
            | Backend::Tiny(_)
            | Backend::Transcribe {
                task: transcribe_cpp::Task::Transcribe,
                ..
            } if self.translate => "Ready (this model can't translate)",
            Backend::Transcribe {
                whisper_turbo: true,
                ..
            } if self.translate => {
                "Ready (note: Whisper Turbo translates poorly; use another Whisper)"
            }
            Backend::Ctc(_) | Backend::Tiny(_)
                if self.language.as_deref().is_some_and(|lang| {
                    !lang
                        .get(..2)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bg"))
                }) =>
            {
                "Ready (Bulgarian-only model)"
            }
            _ => "Ready",
        }
    }

    pub(crate) fn describe(&self, stats: &mut TranscriptionStats) {
        stats.model = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        stats.language = self.language.clone();
        stats.threads = self.threads;
    }

    pub(crate) fn language(&self) -> Option<&str> {
        self.language.as_deref()
    }

    /// True if phrases may be transcribed while the recording still runs.
    /// Left out: Whisper (every run costs a full 30 s window), translation
    /// (wording too variable to join) and autodetected languages (each phrase
    /// could come out in a different one).
    pub(crate) fn supports_live(&self) -> bool {
        match &self.backend {
            Backend::Ctc(_) | Backend::Tiny(_) => true,
            Backend::Transcribe { task, run_ext, .. } => {
                *task == transcribe_cpp::Task::Transcribe
                    && run_ext.is_none()
                    && self.language.is_some()
            }
        }
    }

    /// Runs half a second of near-silence through a model that was not used
    /// for a while (or never since it was loaded). This brings weights that
    /// were evicted from memory back while the user is still speaking.
    pub(crate) fn warm_up(&mut self) {
        if self.last_used.is_some_and(|t| t.elapsed() < WARM_FOR) {
            return;
        }
        let (started, faults) = (Instant::now(), page_ins());
        if matches!(self.backend, Backend::Transcribe { .. }) {
            read_ahead(&self.path);
        }
        let noise: Vec<f32> = (0..8_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 16) as f32 / 65_536.0 * 1e-3)
            .collect();
        if let Err(e) = self.transcribe(noise) {
            log::warn!("warm-up failed: {e}");
        }
        log::info!(
            "model warmed up in {:.2}s ({} page-ins)",
            started.elapsed().as_secs_f64(),
            page_ins() - faults
        );
    }

    /// Transcribes 16 kHz mono f32 samples to text. Input longer than
    /// [`MAX_RUN_SAMPLES`] is transcribed in quiet-point chunks.
    pub fn transcribe(&mut self, samples: Vec<f32>) -> Result<String, String> {
        let result = self.transcribe_pieces(samples);
        self.last_used = Some(Instant::now());
        result
    }

    fn transcribe_pieces(&mut self, samples: Vec<f32>) -> Result<String, String> {
        if samples.len() <= MAX_RUN_SAMPLES {
            return self.run(&samples);
        }

        let mut text = String::new();
        let mut rest: &[f32] = &samples;
        while !rest.is_empty() {
            let take = next_run_len(rest);
            let piece = self.run(&rest[..take])?;
            let piece = piece.trim();
            if !piece.is_empty() {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(piece);
            }
            rest = &rest[take..];
        }
        Ok(text)
    }

    /// One model run. A rejected language hint is degraded instead of
    /// failing the transcription: `de-DE` retries as `de`, then as no hint
    /// (each model knows a different set of tags — e.g. Parakeet v3 takes
    /// locales/short codes, English-only models take none). The degraded
    /// value is kept so later runs skip the rejected attempts.
    fn run(&mut self, samples: &[f32]) -> Result<String, String> {
        let (session, task, run_ext) = match &mut self.backend {
            Backend::Ctc(engine) => return engine.transcribe(samples),
            Backend::Tiny(engine) => return engine.transcribe(samples),
            Backend::Transcribe {
                session,
                task,
                run_ext,
                ..
            } => (session, *task, run_ext),
        };
        loop {
            let opts = transcribe_cpp::RunOptions {
                language: self.language.clone(),
                task,
                family: run_ext.clone(),
                ..Default::default()
            };
            match session.run(samples, &opts) {
                Ok(t) => return Ok(t.text),
                // Some model families stop a decode that hit its length
                // budget or started repeating itself; the text up to that
                // point is still the best answer, so keep it.
                Err(transcribe_cpp::Error::OutputTruncated { message, partial })
                | Err(transcribe_cpp::Error::OutputRepetition { message, partial }) => {
                    log::warn!("decode stopped early ({}); using the partial text", message);
                    return Ok(partial.map(|t| t.text).unwrap_or_default());
                }
                Err(transcribe_cpp::Error::Unsupported(msg)) if self.language.is_some() => {
                    let lang = self.language.take().unwrap();
                    self.language = lang.split_once('-').map(|(primary, _)| primary.to_string());
                    log::warn!(
                        "language hint '{}' rejected ({}); retrying with {:?}",
                        lang,
                        msg,
                        self.language
                    );
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

/// How long after its last use a model is assumed to still be in memory.
const WARM_FOR: Duration = Duration::from_secs(20);

/// Asks the kernel to read the model file into memory in the background.
/// The weights are used straight from the mapped file; without this they
/// would arrive in small pieces as the first run touches them.
fn read_ahead(path: &Path) {
    use std::os::fd::AsRawFd;
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        if let Ok(file) = std::fs::File::open(&path) {
            unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_WILLNEED) };
        }
    });
}

/// The model used before the current one, and the settings it was loaded with.
static PARKED: Lazy<Mutex<Option<(EngineConfig, Arc<Mutex<Engine>>)>>> =
    Lazy::new(|| Mutex::new(None));

/// (total, available) memory in MB.
fn memory_mb() -> Option<(u64, u64)> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let field = |name: &str| -> Option<u64> {
        let line = info.lines().find(|l| l.starts_with(name))?;
        Some(line.split_whitespace().nth(1)?.parse::<u64>().ok()? / 1024)
    };
    Some((field("MemTotal:")?, field("MemAvailable:")?))
}

/// Keeps `engine` loaded for a switch back, if the phone has 8 GB of memory
/// or more (reported as a little less) and enough of it is free.
fn park(config: EngineConfig, engine: Arc<Mutex<Engine>>) {
    let room = memory_mb().is_some_and(|(total, free)| total >= 7_000 && free >= 2_000);
    *PARKED.lock().unwrap() = room.then_some((config, engine));
    log::info!("previous model {}", if room { "kept loaded" } else { "unloaded" });
}

/// The parked engine, if it was loaded with the settings in `config` (apart
/// from the language, which is updated).
fn unpark(config: &EngineConfig, files_dir: &Path) -> Option<Arc<Mutex<Engine>>> {
    let mut parked = PARKED.lock().unwrap();
    if parked.as_ref()?.0.needs_full_reload(config) {
        return None;
    }
    let (_, engine) = parked.take()?;
    drop(parked);
    let mut guard = engine.lock().unwrap_or_else(|p| p.into_inner());
    guard.language = effective_language(guard.needs_language, config.language.clone(), files_dir);
    drop(guard);
    Some(engine)
}

/// Unloads the parked model if memory has become short.
pub(crate) fn release_parked_if_low() {
    if memory_mb().is_some_and(|(_, free)| free < 1_000) && PARKED.lock().unwrap().take().is_some()
    {
        log::info!("memory is short; second model unloaded");
    }
}

/// Holds the loaded engine singleton.
static GLOBAL_ENGINE: Lazy<Mutex<Option<Arc<Mutex<Engine>>>>> = Lazy::new(|| Mutex::new(None));

/// The settings the loaded engine was built from, and where they live.
/// Comparing against the files on disk before transcribing makes any user of
/// the engine pick up a changed model or language, whichever screen changed
/// it, instead of keeping the old one until the process dies.
static LOADED_CONFIG: Lazy<Mutex<Option<(PathBuf, EngineConfig)>>> = Lazy::new(|| Mutex::new(None));

#[derive(Debug, Clone, PartialEq)]
struct EngineConfig {
    active_model: Option<String>,
    /// Size and mtime of the imported model file, so re-importing a file
    /// under the same name also reloads.
    model_stamp: Option<(u64, Option<SystemTime>)>,
    language: Option<String>,
    translate: bool,
    threads: Option<i32>,
}

impl EngineConfig {
    fn read(files_dir: &Path) -> EngineConfig {
        let active_model = read_config(&files_dir.join(ACTIVE_MODEL_FILE));
        let model_stamp = active_model.as_ref().and_then(|name| {
            let meta = std::fs::metadata(files_dir.join("models").join(name)).ok()?;
            Some((meta.len(), meta.modified().ok()))
        });
        EngineConfig {
            active_model,
            model_stamp,
            // Absent/empty or "auto" = no hint (the model's automatic mode).
            // A tag the model doesn't know is degraded per run (Engine::run).
            language: read_config(&files_dir.join(MODEL_LANGUAGE_FILE))
                .filter(|l| !l.eq_ignore_ascii_case("auto")),
            translate: files_dir.join(MODEL_TRANSLATE_FILE).exists(),
            threads: read_config(&files_dir.join(MODEL_THREADS_FILE))
                .and_then(|s| s.parse::<i32>().ok())
                .filter(|&n| n > 0),
        }
    }

    /// True if going from `self` (what is loaded) to `other` needs the model
    /// file loaded again. A different language alone does not: it is only a
    /// hint passed with every run, so it can be updated on the loaded engine.
    fn needs_full_reload(&self, other: &EngineConfig) -> bool {
        self.active_model != other.active_model
            || self.model_stamp != other.model_stamp
            || self.translate != other.translate
            || self.threads != other.threads
    }
}

/// True if the model settings changed since the engine was loaded.
fn config_is_stale() -> bool {
    match &*LOADED_CONFIG.lock().unwrap() {
        Some((dir, loaded)) => EngineConfig::read(dir) != *loaded,
        None => false,
    }
}

/// Brings the engine up to date with the settings on disk. If only the
/// language changed, it is updated in place (no reload of the model file);
/// otherwise the engine is dropped so the next load picks up the current
/// settings. Re-checked under the load lock, so concurrent callers don't throw
/// away a load that already uses the new settings.
pub fn reset_if_stale() {
    let (lock, cvar) = &*LOAD_STATE;
    let mut state = lock.lock().unwrap();
    while *state == LoadState::Loading {
        state = cvar.wait(state).unwrap();
    }
    // Clone and release LOADED_CONFIG before taking the engine mutex: a
    // running transcription holds that one, and everything else that checks
    // for stale settings needs LOADED_CONFIG.
    let loaded_snapshot = LOADED_CONFIG.lock().unwrap().clone();
    if let Some((dir, loaded)) = loaded_snapshot {
        let current = EngineConfig::read(&dir);
        if current != loaded {
            crate::live::settings_changed();
            if !loaded.needs_full_reload(&current) {
                if let Some(eng_arc) = get_engine() {
                    let mut guard = eng_arc.lock().unwrap_or_else(|p| p.into_inner());
                    guard.language =
                        effective_language(guard.needs_language, current.language.clone(), &dir);
                    drop(guard);
                    *LOADED_CONFIG.lock().unwrap() = Some((dir, current));
                    log::info!("model language updated in-place");
                    return;
                }
            }
            log::info!("model settings changed; switching the engine");
            let restored = unpark(&current, &dir);
            let ready = restored.is_some();
            let previous = std::mem::replace(&mut *GLOBAL_ENGINE.lock().unwrap(), restored);
            if let Some(previous) = previous {
                park(loaded, previous);
            }
            *state = if ready {
                *LOADED_CONFIG.lock().unwrap() = Some((dir, current));
                LoadState::Done
            } else {
                LoadState::Idle
            };
        }
    }
}

/// True if the engine is loaded and matches the current settings.
pub fn is_current() -> bool {
    is_engine_loaded() && !config_is_stale()
}

/// The loaded engine, if it matches the current settings.
pub(crate) fn current() -> Option<Arc<Mutex<Engine>>> {
    get_engine().filter(|_| !config_is_stale())
}

/// Loading coordination state + condvar for waiters.
static LOAD_STATE: Lazy<(Mutex<LoadState>, Condvar)> =
    Lazy::new(|| (Mutex::new(LoadState::Idle), Condvar::new()));

#[derive(Debug, Clone, PartialEq)]
enum LoadState {
    /// No load in progress
    Idle,
    /// A thread is currently loading the model
    Loading,
    /// Loading completed successfully
    Done,
    /// Loading failed
    Failed(String),
}

struct LoadGuard {
    armed: bool,
}

impl Drop for LoadGuard {
    fn drop(&mut self) {
        if self.armed {
            let (lock, cvar) = &*LOAD_STATE;
            let mut state = lock.lock().unwrap_or_else(|poison| poison.into_inner());
            *state = LoadState::Failed("load panicked".to_string());
            cvar.notify_all();
        }
    }
}

pub fn get_engine() -> Option<Arc<Mutex<Engine>>> {
    GLOBAL_ENGINE.lock().unwrap().clone()
}

/// The loaded engine's ready text, or `None` if no engine is loaded. Never
/// blocks: the engine mutex is held for a whole transcription, so while one
/// runs this reports a plain "Ready" instead of waiting for it.
fn loaded_ready_status() -> Option<&'static str> {
    get_engine().map(|engine| match engine.try_lock() {
        Ok(guard) => guard.ready_status(),
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().ready_status(),
        Err(std::sync::TryLockError::WouldBlock) => "Ready",
    })
}

/// Number of voice-input transcriptions (keyboard, popup, speech service,
/// shared files) waiting for or using the engine. All features share one
/// engine, which runs one transcription at a time, so live subtitles yield to
/// these: a subtitle job doesn't start while one is pending, and voice input
/// waits for at most the subtitle run already in flight.
static INTERACTIVE: Lazy<(Mutex<usize>, Condvar)> = Lazy::new(|| (Mutex::new(0), Condvar::new()));

struct InteractiveTurn;

impl InteractiveTurn {
    fn begin() -> InteractiveTurn {
        *INTERACTIVE.0.lock().unwrap() += 1;
        InteractiveTurn
    }
}

impl Drop for InteractiveTurn {
    fn drop(&mut self) {
        let (lock, cvar) = &*INTERACTIVE;
        let mut pending = lock.lock().unwrap();
        *pending -= 1;
        if *pending == 0 {
            cvar.notify_all();
        }
    }
}

/// Transcribes for someone waiting on the result (voice input, a shared
/// file, the benchmark): takes precedence over live subtitles.
pub fn transcribe_shared(engine: &Arc<Mutex<Engine>>, samples: Vec<f32>) -> Result<String, String> {
    let _turn = InteractiveTurn::begin();
    transcribe_guarded(engine, samples)
}

/// The part of a recording worth transcribing (long quiet stretches before and
/// after the speech left out, see [`crate::endpoint::speech_range`]), or
/// `None` if there is only digital silence.
fn trim_to_speech(samples: Vec<f32>) -> Option<Vec<f32>> {
    let speech = crate::endpoint::speech_range(&samples);
    if speech.is_empty() {
        log::info!("only digital silence recorded; nothing to transcribe");
        return None;
    }
    if speech.len() == samples.len() {
        return Some(samples);
    }
    log::info!(
        "transcribing {:.1}-{:.1}s of {:.1}s (quiet start/end left out)",
        speech.start as f64 / 16_000.0,
        speech.end as f64 / 16_000.0,
        samples.len() as f64 / 16_000.0
    );
    Some(samples[speech].to_vec())
}

/// [`transcribe_shared`] for a recording or file, trimmed to the speech in it.
pub fn transcribe_speech(engine: &Arc<Mutex<Engine>>, samples: Vec<f32>) -> Result<String, String> {
    match trim_to_speech(samples) {
        Some(samples) => transcribe_shared(engine, samples),
        None => Ok(String::new()),
    }
}

/// [`transcribe_speech`] that `abort` can stop halfway (then an error, unless
/// the text was already complete), and that reports the time spent waiting
/// for the engine and running it.
pub(crate) fn transcribe_abortable(
    engine: &Arc<Mutex<Engine>>,
    samples: Vec<f32>,
    abort: &AbortFlag,
) -> (Result<String, String>, Duration, Duration) {
    let Some(samples) = trim_to_speech(samples) else {
        return (Ok(String::new()), Duration::ZERO, Duration::ZERO);
    };
    let _turn = InteractiveTurn::begin();
    let _installed = abort.install();
    let queued = Instant::now();
    let mut waited = Duration::ZERO;
    let result = guarded(engine, |engine| {
        waited = queued.elapsed();
        engine.transcribe(samples)
    });
    (result, waited, queued.elapsed() - waited)
}

/// Runs `job` on the engine if nothing else uses or awaits it.
pub(crate) fn try_with_idle<R>(
    engine: &Arc<Mutex<Engine>>,
    job: impl FnOnce(&mut Engine) -> R,
) -> Option<R> {
    if *INTERACTIVE.0.lock().unwrap() > 0 {
        return None;
    }
    let mut guard = match engine.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut guard))).ok()
}

/// Transcribes live subtitles: waits while voice input needs the engine.
pub fn transcribe_background(
    engine: &Arc<Mutex<Engine>>,
    samples: Vec<f32>,
) -> Result<String, String> {
    {
        let (lock, cvar) = &*INTERACTIVE;
        let mut pending = lock.lock().unwrap();
        while *pending > 0 {
            pending = cvar.wait(pending).unwrap();
        }
    }
    transcribe_guarded(engine, samples)
}

/// Runs a transcription on the shared engine. Two layers of hardening keep a
/// single bad run from freezing every later one (the symptom would be an IME
/// stuck at "Processing" until its process dies, since notify callbacks stop
/// coming): a panic anywhere in the engine stack is caught and surfaced as a
/// normal error, and a lock poisoned by an earlier panic is recovered instead
/// of propagating the poison forever.
fn transcribe_guarded(engine: &Arc<Mutex<Engine>>, samples: Vec<f32>) -> Result<String, String> {
    let audio_secs = samples.len() as f64 / 16_000.0;
    let started = Instant::now();
    let result = guarded(engine, |engine| engine.transcribe(samples));
    log::info!(
        "transcribed {:.1}s audio in {:.2}s",
        audio_secs,
        started.elapsed().as_secs_f64()
    );
    result
}

fn guarded(
    engine: &Arc<Mutex<Engine>>,
    job: impl FnOnce(&mut Engine) -> Result<String, String>,
) -> Result<String, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut guard = engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        job(&mut guard)
    }))
    .unwrap_or_else(|_| {
        log::error!("transcription panicked; reporting as error");
        Err("transcription failed unexpectedly, please try again".to_string())
    })
}

pub fn is_engine_loaded() -> bool {
    GLOBAL_ENGINE.lock().unwrap().is_some()
}

/// Drops the loaded engine and clears the load state so the next
/// `ensure_loaded*` call reloads with the current model selection. Waits for
/// an in-flight load to finish first, so a reload can't race a load of the
/// previous selection. Call from a background thread.
pub fn reset() {
    let (lock, cvar) = &*LOAD_STATE;
    let mut state = lock.lock().unwrap();
    while *state == LoadState::Loading {
        state = cvar.wait(state).unwrap();
    }
    *GLOBAL_ENGINE.lock().unwrap() = None;
    *PARKED.lock().unwrap() = None;
    *state = LoadState::Idle;
}

fn notify_status(env: &mut JNIEnv, obj: &JObject, msg: &str) {
    if let Ok(jmsg) = env.new_string(msg) {
        let _ = env.call_method(
            obj,
            "onStatusUpdate",
            "(Ljava/lang/String;)V",
            &[(&jmsg).into()],
        );
        // A missing or throwing callback must not leave a pending exception.
        let _ = env.exception_clear();
    }
}

/// Ensures the engine is loaded. Safe to call from multiple threads
/// concurrently; reports status via the target's `onStatusUpdate` callback.
///
/// Convenience wrapper around [`ensure_loaded_from_thread`] for JNI entry
/// points that already hold an attached `JNIEnv`.
pub fn ensure_loaded(env: &mut JNIEnv, context: &JObject) -> Result<(), String> {
    let jvm = Arc::new(env.get_java_vm().map_err(|e| e.to_string())?);
    let context_ref = env.new_global_ref(context).map_err(|e| e.to_string())?;
    ensure_loaded_from_thread(&jvm, &context_ref)
}

/// Ensures the engine is loaded. Safe to call from multiple threads concurrently.
///
/// - If already loaded, returns immediately.
/// - If another thread is loading, waits for it to finish.
/// - If no one is loading, this thread takes ownership of loading.
/// - If a previous load failed, retries.
///
/// Reports status via the target's `onStatusUpdate` JNI callback.
pub fn ensure_loaded_from_thread(
    jvm: &Arc<jni::JavaVM>,
    target_ref: &GlobalRef,
) -> Result<(), String> {
    let notify = |msg: &str| {
        if let Ok(mut env) = jvm.attach_current_thread() {
            notify_status(&mut env, target_ref.as_obj(), msg);
        }
    };

    if config_is_stale() {
        reset_if_stale();
    }

    // Fast path: already loaded
    if let Some(status) = loaded_ready_status() {
        notify(status);
        return Ok(());
    }

    let (lock, cvar) = &*LOAD_STATE;
    let mut state = lock.lock().unwrap();

    // Re-check under lock
    if let Some(status) = loaded_ready_status() {
        drop(state);
        notify(status);
        return Ok(());
    }

    match &*state {
        LoadState::Loading => {
            // Another thread is loading — wait for it
            notify("Waiting for model...");
            while *state == LoadState::Loading {
                state = cvar.wait(state).unwrap();
            }
            let failure = match &*state {
                LoadState::Failed(msg) => Some(msg.clone()),
                _ => None,
            };
            drop(state);

            if let Some(status) = loaded_ready_status() {
                notify(status);
                Ok(())
            } else {
                let msg = failure.unwrap_or_else(|| "Model failed to load".to_string());
                notify(&format!("Error: {}", msg));
                Err(msg)
            }
        }
        LoadState::Idle | LoadState::Done | LoadState::Failed(_) => {
            // We take ownership of loading (retry on previous failure)
            *state = LoadState::Loading;
            drop(state);
            let mut load_guard = LoadGuard { armed: true };

            let result = if let Ok(mut env) = jvm.attach_current_thread() {
                do_load(&mut env, target_ref.as_obj())
            } else {
                let msg = "Failed to attach JNI thread";
                log::error!("{msg}");
                notify(&format!("Error: {msg}"));
                Err(msg.to_string())
            };

            let mut state = lock.lock().unwrap();
            match &result {
                Ok(()) => *state = LoadState::Done,
                Err(msg) => *state = LoadState::Failed(msg.clone()),
            }
            load_guard.armed = false;
            cvar.notify_all();
            drop(state);
            if let (Ok(()), Some(engine)) = (&result, get_engine()) {
                std::thread::spawn(move || try_with_idle(&engine, |e| e.warm_up()));
            }
            result
        }
    }
}

/// Inference thread count: the number of performance cores, capped at 4.
///
/// Phone SoCs are heterogeneous: fast cores paired with slow efficiency
/// cores. ggml synchronizes all threads after each operation, so a thread
/// on a slow core stalls the whole pool, and using every core is slower
/// than using only the fast ones. Cores are classified by their maximum
/// frequency from sysfs: within 70% of the fastest core counts as fast.
/// The count is capped at 4 because grabbing every fast core leaves none
/// for the rest of the system (audio pipeline, the app playing the sound),
/// and any preempted worker stalls the pool at the next op barrier; past
/// 4 threads the matmuls are memory-bound on phone-class SoCs anyway, and
/// more threads mainly build up heat. If sysfs is unreadable, falls back
/// to a conservative 4. The `model_threads` config file (user-settable in
/// the Models screen) overrides the heuristic.
fn performance_core_count() -> i32 {
    let mut freqs: Vec<u64> = Vec::new();
    for i in 0..64 {
        let path = format!("/sys/devices/system/cpu/cpu{i}/cpufreq/cpuinfo_max_freq");
        match std::fs::read_to_string(&path) {
            Ok(s) => match s.trim().parse::<u64>() {
                Ok(f) => freqs.push(f),
                Err(_) => break,
            },
            Err(_) => break,
        }
    }
    match freqs.iter().max() {
        Some(&max) if max > 0 => {
            let fast = freqs.iter().filter(|&&f| f * 10 >= max * 7).count();
            let threads = fast.clamp(1, 4);
            log::info!(
                "cpu clusters {:?} kHz -> {} performance cores -> {} threads",
                freqs,
                fast,
                threads
            );
            threads as i32
        }
        _ => std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(4) as i32,
    }
}

/// CPU features this build's ggml kernels require (see GGML_CPU_ARM_ARCH in
/// the gradle build): dot-product and half-precision SIMD, present on arm64
/// cores since ~2018. Without this check, an older CPU would crash with an
/// illegal instruction mid-inference instead of showing an error.
#[cfg(target_arch = "aarch64")]
fn check_cpu_features() -> Result<(), String> {
    const HWCAP_ASIMHP: libc::c_ulong = 1 << 10; // FEAT_FP16 (asimdhp)
    const HWCAP_ASIMDDP: libc::c_ulong = 1 << 20; // FEAT_DotProd (asimddp)
    let hwcap = unsafe { libc::getauxval(libc::AT_HWCAP) };
    if hwcap & HWCAP_ASIMDDP == 0 || hwcap & HWCAP_ASIMHP == 0 {
        return Err(
            "this device's CPU is too old for this app version (needs arm64 \
             dotprod/fp16, available on phones from ~2018 on)"
                .to_string(),
        );
    }
    Ok(())
}

#[cfg(not(target_arch = "aarch64"))]
fn check_cpu_features() -> Result<(), String> {
    Ok(())
}

/// Reads a single-value config file (trimmed); `None` if absent or empty.
fn read_config(path: &Path) -> Option<String> {
    let s = std::fs::read_to_string(path).ok()?;
    let s = s.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// Status reported when there is nothing to load: no imported model is
/// selected and this build bundles none (F-Droid). The app matches this exact
/// text (`ModelStore.NO_MODEL_STATUS`) to show its translated hint instead.
const NO_MODEL_STATUS: &str = "Error: no speech model installed";

/// Performs the model load: the selected imported model if any (falling back
/// to the bundled model on failure), otherwise the bundled model.
fn do_load(env: &mut JNIEnv, context: &JObject) -> Result<(), String> {
    let files_dir = assets::files_dir(env, context).map_err(|e| {
        let msg = format!("Failed to resolve filesDir: {}", e);
        notify_status(env, context, &format!("Error: {}", msg));
        msg
    })?;
    let config = EngineConfig::read(&files_dir);
    let language = config.language.clone();
    let translate = config.translate;
    let threads = config.threads.unwrap_or_else(performance_core_count);
    let has_builtin = assets::has_builtin_model(env, context);

    if let Some(name) = config.active_model.clone() {
        let path = files_dir.join("models").join(&name);
        notify_status(env, context, &format!("Loading model {}...", name));
        match Engine::load(&path, language.clone(), &files_dir, translate, threads) {
            Ok(engine) => {
                let status = engine.ready_status();
                *GLOBAL_ENGINE.lock().unwrap() = Some(Arc::new(Mutex::new(engine)));
                *LOADED_CONFIG.lock().unwrap() = Some((files_dir, config));
                notify_status(env, context, status);
                return Ok(());
            }
            Err(e) => {
                log::error!("Imported model {} failed to load: {}", path.display(), e);
                if !has_builtin {
                    let msg = format!("Error loading {}: {}", name, e);
                    notify_status(env, context, &msg);
                    return Err(msg);
                }
                notify_status(
                    env,
                    context,
                    &format!("Error loading {}: {} — using built-in model", name, e),
                );
                // fall through to the bundled model
            }
        }
    }

    if !has_builtin {
        notify_status(env, context, NO_MODEL_STATUS);
        return Err(NO_MODEL_STATUS.trim_start_matches("Error: ").to_string());
    }

    // What is actually loaded here is the bundled model, even if the settings
    // name an imported one that failed to load: recording that keeps the
    // difference visible, so the imported model is retried on the next reload.
    let builtin_config = EngineConfig {
        active_model: None,
        model_stamp: None,
        ..config
    };

    if let Some(engine) = unpark(&builtin_config, &files_dir) {
        *GLOBAL_ENGINE.lock().unwrap() = Some(engine);
        *LOADED_CONFIG.lock().unwrap() = Some((files_dir, builtin_config));
        notify_status(env, context, loaded_ready_status().unwrap_or("Ready"));
        return Ok(());
    }

    if let Err(msg) = check_cpu_features() {
        notify_status(env, context, &format!("Error: {msg}"));
        return Err(msg);
    }

    notify_status(env, context, "Checking assets...");

    let path = assets::extract_builtin_model(env, context).map_err(|e| {
        let msg = format!("Asset error: {}", e);
        notify_status(env, context, &format!("Error: {}", msg));
        msg
    })?;

    notify_status(env, context, "Loading model...");

    match Engine::load(&path, language, &files_dir, translate, threads) {
        Ok(engine) => {
            let status = engine.ready_status();
            *GLOBAL_ENGINE.lock().unwrap() = Some(Arc::new(Mutex::new(engine)));
            *LOADED_CONFIG.lock().unwrap() = Some((files_dir, builtin_config));
            notify_status(env, context, status);
            Ok(())
        }
        Err(e) => {
            // Load failed — likely corrupt/incomplete extraction. Invalidate
            // it so the next attempt re-extracts from the APK.
            assets::invalidate_builtin_model(&path);
            let msg = format!("Model error: {}", e);
            notify_status(env, context, &format!("Error: {}", msg));
            Err(msg)
        }
    }
}

#[cfg(test)]
#[path = "latency_bench.rs"]
mod latency_bench;
