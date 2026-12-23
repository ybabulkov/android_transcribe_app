use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use jni::objects::{GlobalRef, JClass, JObject, JString};
use jni::{JNIEnv, JavaVM};

use crate::endpoint::{self, Endpointer};
use crate::engine;
use crate::live::{self, LiveSession};
use crate::recording::{self, RecordingWriter};

// --- Optional auto-stop endpointing ------------------------------------------
/// Trailing silence after speech that triggers auto-stop.
const AUTO_STOP_SILENCE_MS: u64 = 2000;
/// If no speech is ever detected, auto-stop after this long.
const AUTO_STOP_NO_SPEECH_MS: u64 = 8000;

/// A recording without speech is only deleted if it is shorter than this
/// (15 s at 16 kHz). A longer one may hold speech too quiet to be noticed.
const ACCIDENT_MAX_SAMPLES: usize = 15 * 16_000;

pub struct SendStream(#[allow(dead_code)] pub cpal::Stream);
unsafe impl Send for SendStream {}
unsafe impl Sync for SendStream {}

pub struct VoiceSessionState {
    /// Shared with the thread that reopens the microphone after an interruption.
    pub stream: Arc<Mutex<Option<SendStream>>>,
    pub audio_buffer: Arc<Mutex<Vec<f32>>>,
    pub jvm: Arc<jni::JavaVM>,
    pub target_ref: GlobalRef,
    pub last_level_sent: Arc<Mutex<std::time::Instant>>,
    /// True while the current recording runs; flipped off on stop/cancel so
    /// the auto-stop monitor (if any) exits.
    pub session_active: Arc<AtomicBool>,
    /// Transcribes finished phrases while the recording runs.
    pub live: Option<LiveSession>,
    /// Saves the running recording to disk as it grows.
    writer: Option<RecordingWriter>,
}

pub(crate) fn notify_status(env: &mut JNIEnv, obj: &JObject, msg: &str) {
    if let Ok(jmsg) = env.new_string(msg) {
        let _ = env.call_method(
            obj,
            "onStatusUpdate",
            "(Ljava/lang/String;)V",
            &[(&jmsg).into()],
        );
    }
}

fn notify_level(env: &mut JNIEnv, obj: &JObject, level: f32) {
    let _ = env.call_method(obj, "onAudioLevel", "(F)V", &[level.into()]);
}

fn notify_text(env: &mut JNIEnv, obj: &JObject, text: &str) -> jni::errors::Result<()> {
    let jtxt = env.new_string(text)?;
    env.call_method(
        obj,
        "onTextTranscribed",
        "(Ljava/lang/String;)V",
        &[(&jtxt).into()],
    )?;
    Ok(())
}

/// `None` for a null string.
pub(crate) fn path_from_java(env: &mut JNIEnv, path: &JString) -> Option<PathBuf> {
    if path.is_null() {
        return None;
    }
    let path: String = env.get_string(path).ok()?.into();
    Some(PathBuf::from(path))
}

pub fn init_session(env: JNIEnv, target: JObject) -> VoiceSessionState {
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info),
    );

    let vm = env.get_java_vm().expect("Failed to get JavaVM");
    let vm_arc = Arc::new(vm);
    let target_ref = env.new_global_ref(&target).expect("Failed to ref target");

    let state = VoiceSessionState {
        stream: Arc::default(),
        audio_buffer: Arc::new(Mutex::new(Vec::new())),
        jvm: vm_arc.clone(),
        target_ref: target_ref.clone(),
        last_level_sent: Arc::new(Mutex::new(std::time::Instant::now())),
        session_active: Arc::new(AtomicBool::new(false)),
        writer: None,
        live: None,
    };

    // Load engine in background
    let vm_clone = vm_arc.clone();
    let target_ref_clone = target_ref.clone();

    std::thread::spawn(move || {
        let _ = engine::ensure_loaded_from_thread(&vm_clone, &target_ref_clone);
    });

    state
}

impl Drop for VoiceSessionState {
    /// The stream's callbacks hold the `Arc` the stream is in, so it never
    /// closes by itself: without this the microphone would stay on.
    fn drop(&mut self) {
        self.session_active.store(false, Ordering::SeqCst);
        if let Ok(mut stream) = self.stream.lock() {
            *stream = None;
        }
    }
}

/// Begin microphone capture, saving the audio to `save_to` as it comes in
/// (kept even if the recording is canceled). With `auto_stop` set, a monitor thread watches
/// for trailing silence after speech (or a no-speech timeout) and invokes the
/// Java-side `onAutoStop()` callback, which is expected to stop the recording
/// the same way a manual tap would.
pub fn start_recording(mut env: JNIEnv, state: &mut VoiceSessionState, auto_stop: bool, save_to: Option<PathBuf>) {
    // A fresh buffer, not a cleared one: the writer of the previous
    // recording may still be saving its last second.
    state.audio_buffer = Arc::new(Mutex::new(Vec::new()));

    // End any previous session's monitor, then arm a fresh flag.
    state.session_active.store(false, Ordering::SeqCst);
    let session_active = Arc::new(AtomicBool::new(true));
    state.session_active = session_active.clone();

    let endpoint = if auto_stop {
        Some(Arc::new(Mutex::new(Endpointer::new())))
    } else {
        None
    };

    *state.stream.lock().unwrap() = None;
    state.stream = Arc::default();
    let microphone = Microphone {
        stream: state.stream.clone(),
        buffer: state.audio_buffer.clone(),
        active: session_active.clone(),
        endpoint: endpoint.clone(),
        jvm: state.jvm.clone(),
        target_ref: state.target_ref.clone(),
        last_level_sent: state.last_level_sent.clone(),
    };

    // Locked until the stream is stored, so that a reopen can't come first.
    let stream = state.stream.clone();
    let mut slot = stream.lock().unwrap();
    match microphone.open() {
        Ok(stream) => {
            *slot = Some(stream);
            drop(slot);
            state.writer = save_to.and_then(|path| {
                RecordingWriter::start(path, state.audio_buffer.clone())
                    .map_err(|e| log::error!("Could not start saving the recording: {e}"))
                    .ok()
            });
            state.live = Some(live::start(state.audio_buffer.clone()));
            notify_status(&mut env, state.target_ref.as_obj(), "Listening...");

            // Settings changed in the app since this process loaded the
            // model: reload while the user speaks rather than after.
            if engine::is_engine_loaded() && !engine::is_current() {
                let jvm = state.jvm.clone();
                let target_ref = state.target_ref.clone();
                std::thread::spawn(move || {
                    let _ = engine::ensure_loaded_from_thread(&jvm, &target_ref);
                });
            }

            if let Some(ep) = endpoint {
                let jvm = state.jvm.clone();
                let target_ref = state.target_ref.clone();
                let started_at = Instant::now();
                std::thread::spawn(move || loop {
                    std::thread::sleep(Duration::from_millis(100));
                    if !session_active.load(Ordering::SeqCst) {
                        return;
                    }
                    let (speech, silence_ms) = {
                        let ep = ep.lock().unwrap();
                        (ep.speech_started(), ep.silence_ms())
                    };
                    let done = (speech && silence_ms >= AUTO_STOP_SILENCE_MS)
                        || (!speech
                            && started_at.elapsed()
                                >= Duration::from_millis(AUTO_STOP_NO_SPEECH_MS));
                    if done {
                        // Claim the session so a simultaneous manual stop and
                        // this monitor can't both fire.
                        if session_active.swap(false, Ordering::SeqCst) {
                            if let Ok(mut env) = jvm.attach_current_thread() {
                                let _ = env.call_method(
                                    target_ref.as_obj(),
                                    "onAutoStop",
                                    "()V",
                                    &[],
                                );
                            }
                        }
                        return;
                    }
                });
            }
        }
        Err(e) => {
            session_active.store(false, Ordering::SeqCst);
            notify_status(&mut env, state.target_ref.as_obj(), &e);
        }
    }
}

/// What it takes to open the microphone for a recording, and to open it again
/// if Android takes it away, e.g. because a headset was plugged in.
#[derive(Clone)]
struct Microphone {
    stream: Arc<Mutex<Option<SendStream>>>,
    buffer: Arc<Mutex<Vec<f32>>>,
    /// False once the recording has ended.
    active: Arc<AtomicBool>,
    endpoint: Option<Arc<Mutex<Endpointer>>>,
    jvm: Arc<JavaVM>,
    target_ref: GlobalRef,
    last_level_sent: Arc<Mutex<Instant>>,
}

impl Microphone {
    fn open(&self) -> Result<SendStream, String> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or("Error: no microphone available. Check permissions.")?;
        let config = cpal::StreamConfig {
            channels: 1,
            sample_rate: cpal::SampleRate(16000),
            buffer_size: cpal::BufferSize::Default,
        };
        let failed = |e: String| format!("Error: failed to open microphone: {e}");

        let mic = self.clone();
        let lost = self.clone();
        // A lost stream can report more than one error.
        let reopening = AtomicBool::new(false);
        let stream = device
            .build_input_stream(
                &config,
                move |data: &[f32], _: &_| mic.receive(data),
                move |e| {
                    log::error!("Stream err: {e}");
                    if !reopening.swap(true, Ordering::SeqCst) {
                        let lost = lost.clone();
                        // A stream must not be closed from its own callback.
                        std::thread::spawn(move || lost.reopen());
                    }
                },
                None,
            )
            .map_err(|e| failed(e.to_string()))?;
        stream.play().map_err(|e| failed(e.to_string()))?;
        Ok(SendStream(stream))
    }

    /// Continues the recording with a new stream; tries until it ends.
    fn reopen(&self) {
        loop {
            {
                // Held while opening, so that a stop can't miss the new stream.
                let mut stream = self.stream.lock().unwrap();
                if !self.active.load(Ordering::SeqCst) {
                    return;
                }
                *stream = None;
                match self.open() {
                    Ok(new) => {
                        *stream = Some(new);
                        log::info!("microphone reopened");
                        return;
                    }
                    Err(e) => log::warn!("{e}"),
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn receive(&self, data: &[f32]) {
        self.buffer.lock().unwrap().extend_from_slice(data);

        // compute RMS
        let mut sum = 0.0f32;
        for &x in data {
            sum += x * x;
        }
        let rms = (sum / (data.len().max(1) as f32)).sqrt();
        let level = (rms * 6.0).clamp(0.0, 1.0);

        if let Some(ep) = &self.endpoint {
            ep.lock().unwrap().push(data);
        }

        // throttle updates
        let mut last = self.last_level_sent.lock().unwrap();
        if last.elapsed() >= Duration::from_millis(50) {
            *last = Instant::now();

            if let Ok(mut env) = self.jvm.attach_current_thread() {
                notify_level(&mut env, self.target_ref.as_obj(), level);
            }
        }
    }
}

pub fn stop_recording(mut env: JNIEnv, state: &mut VoiceSessionState) {
    // Drop the stream to stop recording; end the auto-stop monitor if running.
    state.session_active.store(false, Ordering::SeqCst);
    *state.stream.lock().unwrap() = None;

    let writer = state.writer.take();
    let live = state.live.take();
    let buffer = std::mem::take(&mut state.audio_buffer);

    // Guard against empty buffer (mic permission denied, instant stop, etc.)
    if buffer.lock().unwrap().is_empty() {
        notify_status(
            &mut env,
            state.target_ref.as_obj(),
            "Error: no audio recorded. Check microphone permissions.",
        );
        return;
    }

    start_transcription(&mut env, state, AudioSource::Buffer(buffer, writer, live));
}

pub fn transcribe_saved(mut env: JNIEnv, state: &mut VoiceSessionState, path: PathBuf) {
    start_transcription(&mut env, state, AudioSource::Saved(path));
}

/// [`transcribe_saved`] for a screen without a recording session of its own.
#[no_mangle]
pub unsafe extern "system" fn Java_dev_notune_transcribe_EngineBridge_transcribeRecordingNative(
    mut env: JNIEnv,
    _class: JClass,
    target: JObject,
    path: JString,
) {
    let (Some(path), Ok(jvm), Ok(target_ref)) = (
        path_from_java(&mut env, &path),
        env.get_java_vm(),
        env.new_global_ref(&target),
    ) else {
        notify_status(&mut env, &target, WORKER_ERROR);
        return;
    };
    if let Err(e) = spawn_transcription(Arc::new(jvm), target_ref, AudioSource::Saved(path)) {
        log::error!("Could not start transcription worker: {e}");
        notify_status(&mut env, &target, WORKER_ERROR);
    }
}

enum AudioSource {
    Buffer(
        Arc<Mutex<Vec<f32>>>,
        Option<RecordingWriter>,
        Option<LiveSession>,
    ),
    Saved(PathBuf),
}

static RUNNING: AtomicUsize = AtomicUsize::new(0);
const WORKER_ERROR: &str = "Error: transcription failed unexpectedly, please try again";

struct RunningTranscription;

impl Drop for RunningTranscription {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn transcription_running() -> bool {
    RUNNING.load(Ordering::SeqCst) != 0
}

fn start_transcription(env: &mut JNIEnv, state: &VoiceSessionState, source: AudioSource) {
    let obj = state.target_ref.as_obj();
    notify_status(env, obj, "Transcribing...");
    if let Err(e) = spawn_transcription(state.jvm.clone(), state.target_ref.clone(), source) {
        log::error!("Could not start transcription worker: {e}");
        notify_status(env, obj, WORKER_ERROR);
    }
}

fn spawn_transcription(
    jvm: Arc<JavaVM>,
    target_ref: GlobalRef,
    source: AudioSource,
) -> std::io::Result<()> {
    RUNNING.fetch_add(1, Ordering::SeqCst);
    // Moving the guard into the closure also drops it if thread creation fails.
    let running = RunningTranscription;
    std::thread::Builder::new()
        .spawn(move || {
            let _running = running;
            let obj = target_ref.as_obj();
            let stopped_at = Instant::now();
            let result = catch_unwind(AssertUnwindSafe(|| {
                let mut live = None;
                let buffer = match source {
                    AudioSource::Buffer(buffer, writer, session) => {
                        live = session;
                        if let Some(writer) = writer {
                            writer.finish();
                        }
                        Some(std::mem::take(&mut *buffer.lock().unwrap()))
                    }
                    AudioSource::Saved(path) => recording::load(&path),
                };

                let mut env = match jvm.attach_current_thread() {
                    Ok(env) => env,
                    Err(e) => {
                        log::error!("Could not attach transcription worker to JNI: {e}");
                        return;
                    }
                };
                let Some(buffer) = buffer else {
                    notify_status(&mut env, obj, "Error: no saved recording");
                    return;
                };

                let load_started = Instant::now();
                // ensure_loaded_from_thread reports model-load failures itself.
                if !engine::is_current()
                    && engine::ensure_loaded_from_thread(&jvm, &target_ref).is_err()
                {
                    return;
                }

                let Some(engine) = engine::get_engine() else {
                    notify_status(&mut env, obj, "Error: model not loaded");
                    return;
                };
                let load_time = load_started.elapsed();
                match live::finish(live, &engine, buffer, stopped_at, load_time) {
                    // `stats` says where the wait came from.
                    Ok(live::Transcription { text, stats: _ }) => {
                        notify_status(&mut env, obj, "Ready");
                        if let Err(e) = notify_text(&mut env, obj, &text) {
                            log::error!("Could not deliver transcription: {e}");
                            let _ = env.exception_clear();
                            notify_status(&mut env, obj, WORKER_ERROR);
                        }
                    }
                    Err(e) => notify_status(&mut env, obj, &format!("Error: {e}")),
                }
            }));
            if result.is_err() {
                log::error!("Transcription worker panicked");
                if let Ok(mut env) = jvm.attach_current_thread() {
                    let _ = env.exception_clear();
                    notify_status(&mut env, obj, WORKER_ERROR);
                }
            }
        })
        .map(|_| ())
}

/// Cancels the recording if nobody has said anything yet, and deletes it if
/// it is short. Returns false if somebody has: then it goes on.
pub fn cancel_unless_spoken(env: JNIEnv, state: &mut VoiceSessionState) -> bool {
    let short = {
        let samples = state.audio_buffer.lock().unwrap();
        if endpoint::contains_speech(&samples) {
            return false;
        }
        samples.len() < ACCIDENT_MAX_SAMPLES
    };
    if short {
        if let Some(writer) = state.writer.take() {
            writer.discard();
        }
    }
    end_without_text(env, state, if short { "Discarded" } else { "Canceled" });
    true
}

pub fn cancel_recording(env: JNIEnv, state: &mut VoiceSessionState) {
    end_without_text(env, state, "Canceled");
}

fn end_without_text(mut env: JNIEnv, state: &mut VoiceSessionState, status: &str) {
    state.session_active.store(false, Ordering::SeqCst);
    *state.stream.lock().unwrap() = None;
    // Writes the rest of the audio to disk in the background.
    state.writer = None;
    // Stops the transcription and drops its text.
    state.live = None;
    state.audio_buffer = Default::default();
    notify_status(&mut env, state.target_ref.as_obj(), status);
}
