//! Every take is written to its own WAV file while it is being recorded, so
//! nothing that happens afterwards (wrong language, a failed transcription,
//! a killed process) can lose it. Java picks the file names and keeps the
//! transcripts next to them (`RecordingStore`).

use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

// PCM, mono, 16 kHz, 32000 bytes/sec, 2 bytes/frame, 16 bits/sample.
const PCM_FORMAT: [u8; 16] = [1, 0, 1, 0, 128, 62, 0, 0, 0, 125, 0, 0, 2, 0, 16, 0];
/// Takes shorter than this (0.5 s at 16 kHz) are accidental taps.
const MIN_SAMPLES: usize = 8_000;
/// At most this much audio is lost if the process is killed mid-recording.
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

fn wav_header(samples: usize) -> Vec<u8> {
    let data_size = (samples * 2) as u32;
    let mut header = Vec::with_capacity(44);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&(36 + data_size).to_le_bytes());
    header.extend_from_slice(b"WAVEfmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&PCM_FORMAT);
    header.extend_from_slice(b"data");
    header.extend_from_slice(&data_size.to_le_bytes());
    header
}

fn pcm(samples: &[f32]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes())
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Signal {
    Record,
    Stop,
    Discard,
}

/// Appends a growing sample buffer to a WAV file from its own thread.
/// Dropping it (or [`RecordingWriter::stop`]) writes what is left and ends
/// the thread without waiting; [`RecordingWriter::finish`] waits for that.
pub struct RecordingWriter {
    signal: Arc<(Mutex<Signal>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl RecordingWriter {
    /// `buffer` must only grow until the writer has finished.
    pub fn start(path: PathBuf, buffer: Arc<Mutex<Vec<f32>>>) -> io::Result<Self> {
        let signal = Arc::new((Mutex::new(Signal::Record), Condvar::new()));
        let thread_signal = signal.clone();
        let thread = std::thread::Builder::new()
            .name("recording-writer".into())
            .spawn(move || {
                if let Err(e) = write_until_stopped(&path, &buffer, &thread_signal) {
                    log::error!("Could not save the recording: {e}");
                }
            })?;
        Ok(Self {
            signal,
            thread: Some(thread),
        })
    }

    pub fn stop(&self) {
        self.end(Signal::Stop);
    }

    /// Ends the recording and deletes its file.
    pub fn discard(self) {
        self.end(Signal::Discard);
    }

    /// Only the first signal counts; the thread is done after it.
    fn end(&self, how: Signal) {
        let mut signal = self.signal.0.lock().unwrap();
        if *signal == Signal::Record {
            *signal = how;
            self.signal.1.notify_all();
        }
    }

    /// Returns once the whole recording is on disk.
    pub fn finish(mut self) {
        self.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for RecordingWriter {
    fn drop(&mut self) {
        self.stop();
    }
}

fn write_until_stopped(
    path: &Path,
    buffer: &Mutex<Vec<f32>>,
    signal: &(Mutex<Signal>, Condvar),
) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = File::create(path)?;
    file.write_all(&wav_header(0))?;
    let mut written = 0;
    loop {
        let signaled = {
            let guard = signal.0.lock().unwrap();
            *signal
                .1
                .wait_timeout_while(guard, FLUSH_INTERVAL, |s| *s == Signal::Record)
                .unwrap()
                .0
        };
        let new = buffer.lock().unwrap()[written..].to_vec();
        if !new.is_empty() {
            file.write_all(&pcm(&new))?;
            written += new.len();
            // The sizes in the header follow the data, so the file is a
            // valid WAV at any moment.
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&wav_header(written))?;
            file.seek(SeekFrom::End(0))?;
        }
        match signaled {
            Signal::Record => {}
            Signal::Stop if written >= MIN_SAMPLES => return Ok(()),
            Signal::Stop | Signal::Discard => break,
        }
    }
    drop(file);
    fs::remove_file(path)
}

/// Reads the 16 kHz mono 16-bit WAV files this module writes. The audio is
/// taken up to the end of the file, not up to the size in the header, which is
/// behind if the process was killed between the two writes.
fn decode_wav(bytes: &[u8]) -> Option<Vec<f32>> {
    let header = bytes.get(..44)?;
    let expected = wav_header(0);
    if header[..4] != expected[..4]
        || header[8..40] != expected[8..40]
        || bytes.len() < 46
    {
        return None;
    }
    Some(
        bytes[44..]
            .chunks_exact(2)
            .map(|sample| i16::from_le_bytes([sample[0], sample[1]]) as f32 / 32768.0)
            .collect(),
    )
}

pub fn load(path: &Path) -> Option<Vec<f32>> {
    decode_wav(&fs::read(path).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(samples: &[f32]) -> Vec<u8> {
        [wav_header(samples.len()), pcm(samples)].concat()
    }

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("recording-test-{}-{name}", std::process::id()))
            .join("take.wav")
    }

    #[test]
    fn roundtrip_preserves_and_clamps_samples() {
        let decoded = decode_wav(&encode(&[0.0, 0.5, -0.5, 2.0, -3.0])).unwrap();
        for (actual, expected) in decoded.iter().zip([0.0, 0.5, -0.5, 1.0, -1.0]) {
            assert!((actual - expected).abs() < 1e-3);
        }
        assert_eq!(decoded.len(), 5);
    }

    #[test]
    fn rejects_other_formats() {
        assert!(decode_wav(b"hello").is_none());
        assert!(decode_wav(&[]).is_none());
        let mut encoded = encode(&[0.5]);
        encoded[24..28].copy_from_slice(&44100u32.to_le_bytes());
        assert!(decode_wav(&encoded).is_none());
    }

    #[test]
    fn recovers_audio_written_after_the_last_header_update() {
        let mut file = wav_header(1);
        file.extend(pcm(&[0.5, 0.25, -0.5]));
        assert_eq!(decode_wav(&file).unwrap().len(), 3);
        file.push(0);
        assert_eq!(decode_wav(&file).unwrap().len(), 3);
    }

    #[test]
    fn audio_is_on_disk_while_still_recording() {
        let path = temp_path("live");
        let buffer = Arc::new(Mutex::new(vec![0.25; 16_000]));
        let writer = RecordingWriter::start(path.clone(), buffer.clone()).unwrap();
        std::thread::sleep(FLUSH_INTERVAL + Duration::from_millis(500));
        assert_eq!(load(&path).unwrap().len(), 16_000);

        buffer.lock().unwrap().extend(vec![-0.25; 5_000]);
        writer.finish();
        let samples = load(&path).unwrap();
        assert_eq!(samples.len(), 21_000);
        assert!((samples[20_999] + 0.25).abs() < 1e-3);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_discarded_recording_leaves_no_file() {
        let path = temp_path("discard");
        let buffer = Arc::new(Mutex::new(vec![0.25; 5 * MIN_SAMPLES]));
        let mut writer = RecordingWriter::start(path.clone(), buffer).unwrap();
        let thread = writer.thread.take().unwrap();
        while !path.exists() {
            std::thread::sleep(Duration::from_millis(5));
        }
        writer.discard();
        thread.join().unwrap();
        assert!(!path.exists());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn accidental_taps_leave_no_file() {
        let path = temp_path("tap");
        let buffer = Arc::new(Mutex::new(vec![0.25; MIN_SAMPLES - 1]));
        RecordingWriter::start(path.clone(), buffer).unwrap().finish();
        assert!(!path.exists());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
