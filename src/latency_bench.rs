//! Desktop benchmark of the wait after the recording stops. Ignored by
//! default; needs a model and 16 kHz mono 16-bit WAV clips, whose names start
//! with "bg" if they are Bulgarian:
//!
//! ```sh
//! BENCH_MODEL=canary-1b-v2-Q8_0.gguf BENCH_CLIPS=clips BENCH_MODE=live \
//!   cargo test --release -- --ignored --nocapture latency_bench
//! ```
//!
//! BENCH_MODE: `load` times loading; `full` transcribes after the stop, like
//! before; `live` feeds the clip in real time and transcribes alongside;
//! `sim` does the same without waiting, on a simulated clock on which a run
//! takes BENCH_SPEED seconds per second of audio. BENCH_FILTER picks clips by
//! comma-separated parts of their names. bgmasr also needs libonnxruntime.so
//! on LD_LIBRARY_PATH.

use super::*;

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn clips() -> Vec<(String, Vec<f32>)> {
    let filter = var("BENCH_FILTER").unwrap_or_default();
    let mut paths: Vec<PathBuf> = std::fs::read_dir(var("BENCH_CLIPS").unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "wav"))
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|p| (p.file_stem().unwrap().to_string_lossy().into_owned(), p))
        .filter(|(name, _)| filter.split(',').any(|f| name.contains(f)))
        .map(|(name, p)| (name, crate::last_recording::load(&p).unwrap()))
        .collect()
}

fn memory() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let field = |name| {
        let line = status.lines().find(|l| l.starts_with(name)).unwrap();
        line.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap() / 1024
    };
    format!("{} MB private, {} MB file", field("RssAnon"), field("RssFile"))
}

#[test]
#[ignore]
fn bench() {
    let model = PathBuf::from(var("BENCH_MODEL").unwrap());
    let threads = var("BENCH_THREADS").map_or(4, |s| s.parse().unwrap());
    let reps = var("BENCH_REPS").map_or(1, |s| s.parse().unwrap());
    let mode = var("BENCH_MODE").unwrap_or("full".into());
    let load = || {
        let t = Instant::now();
        let e = Engine::load(&model, Some("en".into()), Path::new("/"), false, threads).unwrap();
        (Arc::new(Mutex::new(e)), t.elapsed().as_secs_f64())
    };
    if mode == "load" {
        for cold in [true, false] {
            if cold {
                use std::os::fd::AsRawFd;
                let f = std::fs::File::open(&model).unwrap();
                unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
            }
            let (engine, seconds) = load();
            let t = Instant::now();
            engine.lock().unwrap().warm_up();
            println!(
                "LOAD\tcold={cold}\t{seconds:.3}\twarm-up {:.3}\t{}",
                t.elapsed().as_secs_f64(),
                memory()
            );
        }
        return;
    }
    let (engine, _) = load();
    engine.lock().unwrap().warm_up();
    *GLOBAL_ENGINE.lock().unwrap() = Some(engine.clone());
    for (name, audio) in clips() {
        let language = if name.starts_with("bg") { "bg" } else { "en" };
        engine.lock().unwrap().language = Some(language.into());
        for _ in 0..reps {
            let (text, seconds, note) = match mode.as_str() {
                "live" => live(&engine, &audio),
                "sim" => crate::live::simulate(
                    &audio,
                    var("BENCH_SPEED").map_or(0.1, |s| s.parse().unwrap()),
                    &mut |a| transcribe_speech(&engine, a.to_vec()),
                ),
                _ => {
                    let t = Instant::now();
                    let text = transcribe_speech(&engine, audio.clone()).unwrap();
                    (text, t.elapsed().as_secs_f64(), String::new())
                }
            };
            println!(
                "RUN\t{name}\t{:.1}\t{seconds:.3}\t{note}\t{text}",
                audio.len() as f64 / 16e3
            );
        }
    }
}

/// Plays `audio` into a recording buffer at the speed it was spoken.
fn live(engine: &Arc<Mutex<Engine>>, audio: &[f32]) -> (String, f64, String) {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let session = crate::live::start(buffer.clone());
    let started = Instant::now();
    for (i, chunk) in audio.chunks(320).enumerate() {
        let due = Duration::from_millis(20 * (i as u64 + 1));
        std::thread::sleep(due.saturating_sub(started.elapsed()));
        buffer.lock().unwrap().extend_from_slice(chunk);
    }
    let stopped = Instant::now();
    let audio = std::mem::take(&mut *buffer.lock().unwrap());
    let done =
        crate::live::finish(Some(session), engine, audio, stopped, Duration::ZERO).unwrap();
    let s = done.stats;
    (
        done.text,
        stopped.elapsed().as_secs_f64(),
        format!("wait {} run {} ahead {}", s.wait_ms, s.run_ms, s.ahead_ms),
    )
}
