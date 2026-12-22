//! Transcribes a recording while it is still running, so that little is left
//! to do when the user stops.
//!
//! Whenever the speaker pauses, a worker transcribes the recording from
//! `Progress::start` up to the pause. If nothing is said after that pause, the
//! text is already final at the stop. Otherwise only the last stretch is run
//! again. The start moves forward as the recording grows, but always stays a
//! few seconds behind what was already transcribed: both runs then contain
//! the same words, and the texts are joined in the middle of those
//! ([`join`]). No text near a cut is ever used, so a pause in the middle of a
//! sentence does not turn into a full stop. If the texts don't match up, the
//! whole recording is transcribed at the end, as if this module didn't exist.
//!
//! Recordings of a few seconds are never cut: their text comes from a run
//! over everything that was said.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::engine::{self, Engine, TranscriptionStats};
use crate::ggml_hooks::AbortFlag;

const RATE: usize = 16_000;
/// 20 ms, as in [`crate::endpoint`].
const FRAME: usize = 320;

/// Silence after speech that counts as a pause.
const PAUSE: usize = RATE / 4;
/// Speech without a pause is transcribed at the latest after this long.
const MAX_NEW: usize = 8 * RATE;
/// A stretch up to this long is transcribed again from its start.
const KEEP_WHOLE: usize = 7 * RATE;
/// How far the next stretch reaches back into the previous one.
const OVERLAP: std::ops::Range<usize> = 7 * RATE / 2..11 * RATE / 2;
/// After this much silence the next stretch starts afresh: a new sentence,
/// and models garble speech that follows a long silence.
const LONG_PAUSE: usize = 4 * RATE;

/// Level tracking for the whole recording, in 20 ms frames.
#[derive(Default)]
struct Levels {
    db: Vec<f32>,
    smoothed: Option<f32>,
}

impl Levels {
    fn of(audio: &[f32]) -> Levels {
        let mut levels = Levels::default();
        levels.update(audio);
        levels
    }

    /// Adds the frames that `audio` has gained since the last call.
    fn update(&mut self, audio: &[f32]) {
        for frame in audio.chunks_exact(FRAME).skip(self.db.len()) {
            let energy = frame.iter().map(|x| x * x).sum::<f32>() / FRAME as f32;
            let db = 10.0 * (energy + 1e-10).log10();
            let s = self.smoothed.map_or(db, |p| 0.5 * p + 0.5 * db);
            self.smoothed = Some(s);
            self.db.push(s);
        }
    }

    /// Level that a frame must exceed to be speech: 10 dB above the quiet
    /// parts of the last ten seconds. Digital silence, which some devices
    /// deliver while the microphone starts, doesn't count as quiet.
    fn threshold(&self) -> f32 {
        self.above_floor(500, 10.0, -55.0)
    }

    /// The speech after `from` in a finished recording, if there might be
    /// any. More sensitive than while recording: running the model once too
    /// often is better than losing a quiet last word.
    fn possible_speech_after(&self, from: usize) -> Option<(usize, usize)> {
        let recent = self.above_floor(500, 6.0, -60.0);
        let overall = self.above_floor(usize::MAX, 6.0, -60.0);
        self.speech_after(from, recent.min(overall))
    }

    fn above_floor(&self, frames: usize, margin: f32, lowest: f32) -> f32 {
        let recent = &self.db[self.db.len().saturating_sub(frames)..];
        let mut live: Vec<f32> = recent.iter().copied().filter(|&d| d > -90.0).collect();
        if live.is_empty() {
            return lowest;
        }
        let at = (live.len() - 1) / 10;
        let floor = *live.select_nth_unstable_by(at, f32::total_cmp).1;
        (floor + margin).max(lowest)
    }

    /// First and last sample of the speech after `from`: at least three
    /// frames in a row above `threshold`, so not a click.
    fn speech_after(&self, from: usize, threshold: f32) -> Option<(usize, usize)> {
        let (mut first, mut last, mut run) = (None, 0, 0);
        for i in from.div_ceil(FRAME)..self.db.len() {
            run = if self.db[i] > threshold { run + 1 } else { 0 };
            if run >= 3 {
                first.get_or_insert((i - 2) * FRAME);
                last = (i + 1) * FRAME;
            }
        }
        first.map(|first| (first, last))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Window {
    start: usize,
    end: usize,
    /// Ends in silence: if no speech follows, its text is final.
    at_pause: bool,
}

/// The text so far and what to transcribe next.
#[derive(Default, Clone)]
struct Progress {
    /// Text of everything up to `done`.
    text: String,
    done: Option<Window>,
    last_speech: usize,
    /// Start of the next window, and the text it must be joined to.
    start: usize,
    base: String,
    /// The two texts share no audio: nothing to match up.
    fresh: bool,
    /// `start` and `base` before they last moved, to go back to if the texts
    /// don't match up.
    earlier: Option<(usize, String)>,
    /// Texts didn't match up even so. The end result will come from a full run.
    failed: bool,
}

impl Progress {
    /// The next stretch worth transcribing while the recording runs.
    fn next(&mut self, audio: &[f32], levels: &Levels) -> Option<Window> {
        if self.failed {
            return None;
        }
        let from = self.done.map_or(0, |d| d.end);
        let (first, last) = levels.speech_after(from, levels.threshold())?;
        self.start_afresh_after_long_pause(first);
        let end = levels.db.len() * FRAME;
        if end - last >= PAUSE {
            self.last_speech = last;
            return Some(self.window(end, true));
        }
        if end - from.max(first) >= MAX_NEW {
            self.last_speech = last;
            let end = crate::audio::find_quietest_split(audio, end - RATE, end);
            return Some(self.window(end, false));
        }
        None
    }

    fn window(&self, end: usize, at_pause: bool) -> Window {
        Window {
            start: self.start,
            end,
            at_pause,
        }
    }

    fn start_afresh_after_long_pause(&mut self, speech: usize) {
        if self.done.is_some_and(|d| d.at_pause) && speech >= self.last_speech + LONG_PAUSE {
            self.start = speech - RATE;
            self.base = self.text.clone();
            self.fresh = true;
            self.earlier = None;
        }
    }

    /// Takes the text of `window`. False if it can't be joined to the rest.
    fn accept(&mut self, window: Window, text: &str, audio: &[f32]) -> bool {
        let Some(joined) = self.joined(text) else {
            self.failed = !self.step_back();
            return false;
        };
        self.text = joined;
        self.done = Some(window);
        if window.end - window.start > KEEP_WHOLE {
            let start = next_start(window, audio);
            let base = std::mem::replace(&mut self.base, self.text.clone());
            // After a fresh start there is no overlap to go back to.
            self.earlier = (!self.fresh).then_some((self.start, base));
            self.start = start;
            self.fresh = false;
        }
        true
    }

    /// Lets the next run start where the one before the last started.
    fn step_back(&mut self) -> bool {
        let Some((start, base)) = self.earlier.take() else {
            return false;
        };
        (self.start, self.base) = (start, base);
        true
    }

    fn joined(&self, text: &str) -> Option<String> {
        let text = text.trim();
        if self.base.is_empty() {
            Some(text.to_string())
        } else if self.fresh {
            Some(format!("{} {}", self.base, text).trim().to_string())
        } else {
            join(&self.base, text)
        }
    }

    /// The text of the finished recording. `run` transcribes a stretch of it.
    fn finish(
        mut self,
        audio: &[f32],
        run: &mut dyn FnMut(&[f32]) -> Result<String, String>,
    ) -> Result<String, String> {
        if let (Some(done), false) = (self.done, self.failed) {
            match Levels::of(audio).possible_speech_after(done.end) {
                None if done.at_pause => return Ok(self.text),
                None => {}
                Some((first, _)) => self.start_afresh_after_long_pause(first),
            }
            loop {
                let text = run(&audio[self.start..])?;
                if let Some(text) = self.joined(&text) {
                    return Ok(text);
                }
                if !self.step_back() {
                    break;
                }
            }
            log::warn!("phrases don't match up; transcribing the whole recording");
        }
        run(audio)
    }
}

fn next_start(window: Window, audio: &[f32]) -> usize {
    crate::audio::find_quietest_split(
        audio,
        window.end - OVERLAP.end,
        window.end - OVERLAP.start,
    )
}

/// Joins the text of a stretch to the text before it. Both contain the words
/// spoken in the overlap; the cut is made in the middle of the longest
/// sequence of words that they agree on. `None` if there is no such sequence.
fn join(base: &str, new: &str) -> Option<String> {
    let base: Vec<&str> = base.split_whitespace().collect();
    let new: Vec<&str> = new.split_whitespace().collect();
    // The overlap is at most 5.5 s; nobody speaks 40 words in that time.
    let tail = base.len().saturating_sub(40);
    let plain = |words: &[&str]| -> Vec<String> {
        words
            .iter()
            .map(|w| w.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect())
            .collect()
    };
    let (b, n) = (plain(&base[tail..]), plain(&new[..new.len().min(40)]));

    let mut best = (0, 0, 0); // length, end in base, end in new
    let mut previous = vec![0; n.len() + 1];
    for i in 1..=b.len() {
        let mut current = vec![0; n.len() + 1];
        for j in 1..=n.len() {
            if b[i - 1] == n[j - 1] {
                current[j] = previous[j - 1] + 1;
                if current[j] >= best.0 {
                    best = (current[j], i, j);
                }
            }
        }
        previous = current;
    }
    let (length, base_end, new_end) = best;
    let letters: usize = b[base_end - length..base_end]
        .iter()
        .map(|w| w.chars().count())
        .sum();
    // Two short words in a row can be a coincidence.
    if length < 2 || (length == 2 && letters < 8) {
        return None;
    }
    let half = length / 2;
    let mut words = base[..tail + base_end - half].to_vec();
    words.extend_from_slice(&new[new_end - half..]);
    Some(words.join(" "))
}

/// What the worker is running right now.
struct InFlight {
    window: Window,
    since: Instant,
    abort: AbortFlag,
}

#[derive(Default)]
struct Shared {
    stopped: AtomicBool,
    in_flight: Mutex<Option<InFlight>>,
}

/// Stops a run made for a recording that is still going on, because the model
/// or language was changed. The worker starts over with the new settings.
pub(crate) fn settings_changed() {
    if let Some(abort) = &*CURRENT_JOB.lock().unwrap() {
        abort.set();
    }
}

static CURRENT_JOB: Mutex<Option<AbortFlag>> = Mutex::new(None);

/// Result of a worker: the progress, and the engine and language it is for.
type Outcome = Option<(Progress, Arc<Mutex<Engine>>, Option<String>)>;

/// The transcription that runs alongside one recording. Dropping it cancels
/// the work and discards the text.
pub struct LiveSession {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<Outcome>>,
}

/// Follows the recording that is being written to `buffer`. Call it when the
/// recording starts.
pub fn start(buffer: Arc<Mutex<Vec<f32>>>) -> LiveSession {
    let shared = Arc::new(Shared::default());
    let worker = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("live".into())
            .spawn(move || follow(&shared, &buffer, engine::current))
            .map_err(|e| log::warn!("no transcription while recording: {e}"))
            .ok()
    };
    LiveSession { shared, worker }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        if let Some(job) = &*self.shared.in_flight.lock().unwrap() {
            job.abort.set();
        }
    }
}

/// Seconds of model time per second of audio, from the last run (f32 bits).
static SPEED: AtomicU32 = AtomicU32::new(0);

fn estimate(samples: usize) -> Option<f32> {
    let speed = f32::from_bits(SPEED.load(Ordering::Relaxed));
    (speed > 0.0).then(|| samples as f32 / RATE as f32 * speed)
}

fn language_of(engine: &Engine) -> Option<String> {
    // "de-DE" may turn into "de" with the first run (see Engine::run).
    let language = engine.language()?;
    Some(language.split('-').next().unwrap_or(language).to_string())
}

fn follow(
    shared: &Shared,
    buffer: &Mutex<Vec<f32>>,
    current_engine: impl Fn() -> Option<Arc<Mutex<Engine>>>,
) -> Outcome {
    let stopped = || shared.stopped.load(Ordering::SeqCst);
    let mut audio: Vec<f32> = Vec::new();
    let mut levels = Levels::default();
    let mut state: Outcome = None;

    engine::release_parked_if_low();
    while !stopped() {
        // Woken early by the stop.
        std::thread::park_timeout(Duration::from_millis(30));
        {
            let recorded = buffer.lock().unwrap();
            if recorded.len() < audio.len() {
                break; // Taken by the stop or cleared by the next recording.
            }
            audio.extend_from_slice(&recorded[audio.len()..]);
        }
        levels.update(&audio);
        // Nothing to do yet? Then don't bother the engine, except once at
        // the start, for the warm-up.
        if let Some((progress, ..)) = &mut state {
            if progress.next(&audio, &levels).is_none() {
                continue;
            }
        }

        let Some(engine) = current_engine() else {
            continue; // Still loading.
        };
        let Some((language, live)) = engine::try_with_idle(&engine, |e| {
            // First thing in every recording; does nothing if recently used.
            e.warm_up();
            (language_of(e), e.supports_live())
        }) else {
            continue;
        };
        if state
            .as_ref()
            .is_none_or(|(_, e, l)| !Arc::ptr_eq(e, &engine) || *l != language)
        {
            // Model or language changed: what was done so far is worthless.
            state = Some((Progress::default(), engine.clone(), language));
        }
        let progress = &mut state.as_mut()?.0;
        let Some(window) = progress.next(&audio, &levels).filter(|_| live) else {
            continue;
        };
        let abort = AbortFlag::default();
        {
            let mut in_flight = shared.in_flight.lock().unwrap();
            if stopped() {
                break;
            }
            *in_flight = Some(InFlight {
                window,
                since: Instant::now(),
                abort: abort.clone(),
            });
        }
        *CURRENT_JOB.lock().unwrap() = Some(abort.clone());
        let samples = audio[window.start..window.end].to_vec();
        let (text, _, ran) = engine::transcribe_abortable(&engine, samples, &abort);
        *CURRENT_JOB.lock().unwrap() = None;
        shared.in_flight.lock().unwrap().take();
        match text {
            Ok(text) if !abort.is_set() => {
                let seconds = (window.end - window.start) as f32 / RATE as f32;
                SPEED.store((ran.as_secs_f32() / seconds).to_bits(), Ordering::Relaxed);
                let joined = progress.accept(window, &text, &audio);
                log::info!(
                    "while recording: {:.1}-{:.1}s in {:.2}s{}",
                    window.start as f64 / RATE as f64,
                    window.end as f64 / RATE as f64,
                    ran.as_secs_f64(),
                    if joined { "" } else { "; doesn't match the text before" }
                );
            }
            Ok(_) => {}
            Err(_) if abort.is_set() => {}
            Err(e) => {
                log::warn!("transcription while recording failed: {e}");
                progress.failed = true;
            }
        }
    }
    state
}

/// Decides, when the recording has stopped, whether the run in flight is worth
/// waiting for. If more was said since it began, finishing it and running the
/// rest can take longer than one run over both.
fn worth_waiting(window: Window, elapsed: f32, audio: &[f32]) -> bool {
    if window.at_pause
        && Levels::of(audio)
            .possible_speech_after(window.end)
            .is_none()
    {
        return true;
    }
    let restart = if window.end - window.start > KEEP_WHOLE {
        next_start(window, audio)
    } else {
        return false; // The next run starts at the same point anyway.
    };
    match (
        estimate(window.end - window.start),
        estimate(audio.len() - restart),
        estimate(audio.len() - window.start),
    ) {
        (Some(this), Some(rest), Some(both)) => (this - elapsed).max(0.0) + rest < both,
        _ => false,
    }
}

pub struct Transcription {
    pub text: String,
    pub stats: TranscriptionStats,
}

/// Transcribes a stopped recording, using what `live` has done already.
/// `stopped_at` is when the recording was stopped and `load` how long it took
/// since then until `engine` was available; both only go into the stats.
pub fn finish(
    live: Option<LiveSession>,
    engine: &Arc<Mutex<Engine>>,
    audio: Vec<f32>,
    stopped_at: Instant,
    load: Duration,
) -> Result<Transcription, String> {
    let faults = engine::page_ins();
    let mut waited = Instant::now();
    let progress = live.and_then(|live| live.settle(engine, &audio));
    let mut wait = waited.elapsed();
    let ahead = progress.as_ref().and_then(|p| p.done).map_or(0, |d| d.end);

    let mut run_time = Duration::ZERO;
    let mut remaining = audio.len();
    let abort = AbortFlag::default();
    let mut run = |stretch: &[f32]| {
        remaining = stretch.len();
        let (text, queued, ran) =
            engine::transcribe_abortable(engine, stretch.to_vec(), &abort);
        wait += queued;
        run_time += ran;
        text
    };
    let text = match progress {
        Some(progress) => {
            let last = progress.done.map_or(0, |d| d.end);
            let text = progress.finish(&audio, &mut run);
            if run_time.is_zero() {
                remaining = audio.len() - last;
            }
            text
        }
        None => run(&audio),
    }?;
    waited = Instant::now();

    let ms = |d: Duration| d.as_millis() as u64;
    let mut stats = TranscriptionStats {
        audio_ms: audio.len() as u64 * 1000 / RATE as u64,
        load_ms: ms(load),
        wait_ms: ms(wait),
        run_ms: ms(run_time),
        total_ms: ms(waited - stopped_at),
        ahead_ms: ahead.min(audio.len() - remaining) as u64 * 1000 / RATE as u64,
        page_ins: engine::page_ins() - faults,
        ..Default::default()
    };
    engine
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .describe(&mut stats);
    log::info!("{stats}");
    Ok(Transcription { text, stats })
}

impl LiveSession {
    /// Ends the worker. Its progress, if it is for `engine` as it is set now.
    fn settle(mut self, engine: &Arc<Mutex<Engine>>, audio: &[f32]) -> Option<Progress> {
        self.shared.stopped.store(true, Ordering::SeqCst);
        if let Some(job) = &*self.shared.in_flight.lock().unwrap() {
            if !worth_waiting(job.window, job.since.elapsed().as_secs_f32(), audio) {
                job.abort.set();
            }
        }
        let worker = self.worker.take()?;
        worker.thread().unpark();
        let (progress, used, language) = worker.join().ok()??;
        let same = Arc::ptr_eq(&used, engine)
            && language_of(&engine.lock().unwrap_or_else(|p| p.into_inner())) == language;
        same.then_some(progress)
    }
}

/// Runs a recording through [`Progress`] on a simulated clock on which the
/// model takes `speed` seconds per second of audio. Returns the text, the
/// simulated wait after the stop, and a note on the runs made.
#[cfg(test)]
pub(crate) fn simulate(
    audio: &[f32],
    speed: f64,
    run: &mut dyn FnMut(&[f32]) -> Result<String, String>,
) -> (String, f64, String) {
    let all = Levels::of(audio);
    let mut progress = Progress::default();
    let (mut now, mut note, mut busy) = (0, String::new(), 0.0);
    let mut wait = 0.0;
    SPEED.store((speed as f32).to_bits(), Ordering::Relaxed);
    while now < audio.len() {
        now += 480; // the worker looks every 30 ms
        let heard = &audio[..now.min(audio.len())];
        let levels = Levels {
            db: all.db[..heard.len() / FRAME].to_vec(),
            smoothed: None,
        };
        let Some(window) = progress.next(heard, &levels) else {
            continue;
        };
        let cost = (window.end - window.start) as f64 / RATE as f64 * speed;
        let left = (audio.len() - heard.len()) as f64 / RATE as f64;
        if cost > left {
            if !worth_waiting(window, left as f32, audio) {
                note += "abort ";
                break;
            }
            wait = cost - left;
        }
        let text = run(&audio[window.start..window.end]).unwrap();
        let ok = progress.accept(window, &text, heard);
        if !ok {
            println!("NO MATCH\n  base: {}\n  text: {text}", progress.text);
        }
        note += if ok { "+" } else { "x" };
        busy += cost;
        now += (cost * RATE as f64) as usize;
    }
    let text = progress
        .finish(audio, &mut |a| {
            wait += a.len() as f64 / RATE as f64 * speed;
            note += &format!(" end {:.1}s", a.len() as f64 / RATE as f64);
            run(a)
        })
        .unwrap();
    let duty = busy / (audio.len() as f64 / RATE as f64);
    (text, wait, format!("{note} duty {duty:.2}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hum(seconds: f32, level: impl Fn(usize) -> f32) -> Vec<f32> {
        (0..(seconds * RATE as f32) as usize)
            .map(|i| level(i) * (i as f32 * 0.2).sin())
            .collect()
    }

    /// Loud, with the short dips between syllables that speech has.
    fn tone(seconds: f32) -> Vec<f32> {
        hum(seconds, |i| if i % 4_800 < 3_800 { 0.1 } else { 0.004 })
    }

    fn quiet(seconds: f32) -> Vec<f32> {
        hum(seconds, |_| 0.0003)
    }

    fn progress_at(audio: &[f32], progress: &mut Progress) -> Option<Window> {
        progress.next(audio, &Levels::of(audio))
    }

    #[test]
    fn joins_in_the_middle_of_shared_words() {
        assert_eq!(
            join(
                "We went to the park with my brother.",
                "The park with my brother and then home."
            )
            .unwrap(),
            "We went to the park with my brother and then home."
        );
        // Cut-off words on both sides of the overlap are dropped.
        assert_eq!(
            join("той каза, че ще дойде утре вечер с", "аза че ще дойде утре вечер след работа.")
                .unwrap(),
            "той каза, че ще дойде утре вечер след работа."
        );
        assert_eq!(join("one two three", "four five six"), None);
        assert_eq!(join("it is a dog", "is a cat"), None);
        assert_eq!(join("something", ""), None);
    }

    #[test]
    fn text_is_final_if_nothing_follows_the_pause() {
        let mut audio = [quiet(0.5), tone(2.0), quiet(0.4)].concat();
        let mut progress = Progress::default();
        let window = progress_at(&audio, &mut progress).unwrap();
        assert!(window.at_pause && window.start == 0);
        assert!(progress.accept(window, "Hello there.", &audio));
        assert_eq!(progress_at(&audio, &mut progress), None);
        audio.extend(quiet(1.0));
        let text = progress.finish(&audio, &mut |_| panic!("nothing left to run"));
        assert_eq!(text.unwrap(), "Hello there.");
    }

    #[test]
    fn short_recordings_are_run_whole_and_long_ones_from_the_overlap() {
        let mut audio = [quiet(0.5), tone(2.0), quiet(0.4)].concat();
        let mut progress = Progress::default();
        let window = progress_at(&audio, &mut progress).unwrap();
        progress.accept(window, "one two", &audio);
        audio.extend(tone(1.0));
        let mut lengths = Vec::new();
        let mut run = |a: &[f32]| {
            lengths.push(a.len());
            Ok("whole".to_string())
        };
        let text = progress.clone().finish(&audio, &mut run);
        assert_eq!((text.unwrap().as_str(), lengths[0]), ("whole", audio.len()));

        audio.extend([tone(6.0), quiet(0.4)].concat());
        let window = progress_at(&audio, &mut progress).unwrap();
        progress.accept(window, "one two three four five", &audio);
        audio.extend(tone(1.0));
        let mut run = |a: &[f32]| {
            assert!(a.len() < 7 * RATE);
            Ok("three four five six".to_string())
        };
        let text = progress.clone().finish(&audio, &mut run);
        assert_eq!(text.unwrap(), "one two three four five six");

        // No common words: the stretch before is run again too, which here
        // began at the start of the recording.
        let mut lengths = Vec::new();
        let mut run = |a: &[f32]| {
            lengths.push(a.len());
            Ok("nothing in common".to_string())
        };
        let text = progress.finish(&audio, &mut run);
        assert_eq!(text.unwrap(), "nothing in common");
        assert!(lengths.len() == 2 && lengths[1] == audio.len());
    }

    #[test]
    fn starts_afresh_after_a_long_silence() {
        let mut audio = [quiet(0.5), tone(2.0), quiet(0.4)].concat();
        let mut progress = Progress::default();
        let window = progress_at(&audio, &mut progress).unwrap();
        progress.accept(window, "First.", &audio);
        audio.extend([quiet(8.0), tone(2.0), quiet(0.4)].concat());
        let window = progress_at(&audio, &mut progress).unwrap();
        assert!(window.start > 9 * RATE && window.start < 11 * RATE);
        progress.accept(window, "Second.", &audio);
        assert_eq!(progress.text, "First. Second.");
    }

    #[test]
    fn speech_without_pauses_is_still_transcribed_in_time() {
        let audio = [quiet(0.5), tone(7.0)].concat();
        let mut progress = Progress::default();
        assert_eq!(progress_at(&audio, &mut progress), None);
        let audio = [quiet(0.5), tone(9.0)].concat();
        let window = progress_at(&audio, &mut progress).unwrap();
        assert!(!window.at_pause);
    }
}
