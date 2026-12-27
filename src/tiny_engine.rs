//! TinyASR backend: the small bundled model for Bulgarian.

use std::path::Path;

use tinyasr::{Models, Transcription, DEFAULT_BEAM};

/// The language it is run in. The model file also knows the other Balkan
/// languages, but the app offers it as its Bulgarian model
/// (`ModelStore.isBulgarianOnly`); it knows no English.
const LANGUAGE: &str = "bg";

/// Silero VAD (MIT), which TinyASR uses to find the pauses.
const VAD: &[u8] = include_bytes!("silero_vad.onnx");

pub(crate) struct TinyEngine {
    models: Models,
}

impl TinyEngine {
    pub(crate) fn load(path: &Path, threads: usize) -> Result<Self, String> {
        std::panic::catch_unwind(|| {
            let asr = std::fs::read(path).map_err(|e| format!("could not read the model: {e}"))?;
            let mut models = Models::load(tinyasr::Files { asr: &asr, vad: VAD })?;
            models.set_threads(threads);
            Transcription::new(&models, LANGUAGE, DEFAULT_BEAM)?;
            Ok(Self { models })
        })
        .unwrap_or_else(|_| {
            log::error!("TinyASR model load panicked: {}", path.display());
            Err("TinyASR failed unexpectedly while loading the model".into())
        })
    }

    pub(crate) fn transcribe(&self, samples: &[f32]) -> Result<String, String> {
        let mut run = Transcription::new(&self.models, LANGUAGE, DEFAULT_BEAM)?;
        run.push(samples);
        run.finish();
        let mut text = String::new();
        for word in run.flatten() {
            if !text.is_empty() && !word.join {
                text.push(' ');
            }
            text.push_str(&word.text);
        }
        Ok(text)
    }
}
