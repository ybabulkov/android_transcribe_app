//! ONNX Runtime backend for the Bulgarian bgmasr CTC model.

use std::path::Path;
use std::time::Instant;

use once_cell::sync::OnceCell;
use ort::environment::Environment;
use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::{Tensor, TensorElementType};

const SAMPLE_RATE: usize = 16_000;
const MAX_PIECE_SAMPLES: usize = 30 * SAMPLE_RATE;
const SPLIT_START_SAMPLES: usize = 20 * SAMPLE_RATE;
const MIN_PIECE_SAMPLES: usize = SAMPLE_RATE / 5;

static ENVIRONMENT: OnceCell<Environment> = OnceCell::new();

pub(crate) struct CtcEngine {
    session: Session,
    vocab: Vec<String>,
}

impl CtcEngine {
    pub(crate) fn load(path: &Path, threads: usize) -> Result<Self, String> {
        std::panic::catch_unwind(|| Self::load_session(path, threads)).unwrap_or_else(|_| {
            log::error!("ONNX model load panicked: {}", path.display());
            Err("ONNX Runtime failed unexpectedly while loading the model".into())
        })
    }

    fn load_session(path: &Path, threads: usize) -> Result<Self, String> {
        let started = Instant::now();
        let environment = ENVIRONMENT.get_or_try_init(|| {
            ort::init_from("libonnxruntime.so")
                .map_err(|e| format!("ONNX Runtime unavailable: {e}"))?
                .with_telemetry(false)
                .build()
                .map_err(|e| format!("could not initialize ONNX Runtime: {e}"))
        })?;
        let session = (|| -> ort::Result<Session> {
            Session::builder(environment)?
                .with_memory_pattern(false)?
                .with_execution_providers([ort::ep::CPU::default()
                    .with_arena_allocator(false)
                    .build()
                    .error_on_failure()])?
                .with_intra_op_spinning(false)?
                .with_intra_threads(threads)?
                .with_inter_threads(1)?
                .with_optimization_level(GraphOptimizationLevel::Level2)?
                .commit_from_file(path)
        })()
        .map_err(|e| format!("could not load ONNX model: {e}"))?;

        let vocab = {
            let metadata = session
                .metadata()
                .map_err(|e| format!("could not read ONNX model metadata: {e}"))?;
            if metadata.custom("bgmasr.format").as_deref() != Some("1") {
                return Err("unsupported ONNX model: expected bgmasr.format=1".into());
            }
            if metadata.custom("bgmasr.sample_rate").as_deref() != Some("16000") {
                return Err("bgmasr model must use a 16000 Hz sample rate".into());
            }
            let vocab_json = metadata
                .custom("bgmasr.vocab")
                .ok_or("missing bgmasr.vocab metadata")?;
            parse_vocab(&vocab_json)?
        };

        let [input] = session.inputs() else {
            return Err("bgmasr model must have one input: wav".into());
        };
        if input.name() != "wav"
            || input.dtype().tensor_type() != Some(TensorElementType::Float32)
            || !input
                .dtype()
                .tensor_shape()
                .is_some_and(|shape| matches!(&shape[..], [1 | -1, -1]))
        {
            return Err("bgmasr wav input must be float32 [1, L] with variable length".into());
        }
        let output = session
            .outputs()
            .iter()
            .find(|output| output.name() == "logits")
            .ok_or("missing bgmasr logits output")?;
        if output.dtype().tensor_type() != Some(TensorElementType::Float32)
            || !output.dtype().tensor_shape().is_some_and(|shape| {
                matches!(&shape[..], [1 | -1, _, width] if *width == -1 || *width == vocab.len() as i64)
            })
        {
            return Err("bgmasr logits must be float32 [1, T, vocabulary size]".into());
        }

        log::info!(
            "loaded bgmasr model in {:.2}s using {} threads",
            started.elapsed().as_secs_f64(),
            threads
        );
        Ok(Self { session, vocab })
    }

    // The shared engine's transcribe_guarded catches panics for both backends.
    pub(crate) fn transcribe(&mut self, mut samples: &[f32]) -> Result<String, String> {
        let mut text = String::new();
        while samples.len() >= MIN_PIECE_SAMPLES {
            let take = next_piece_len(samples);
            let input = Tensor::from_array(([1usize, take], samples[..take].to_vec()))
                .map_err(|e| format!("could not create bgmasr audio tensor: {e}"))?;
            let outputs = self
                .session
                .run(ort::inputs! { "wav" => input })
                .map_err(|e| format!("bgmasr inference failed: {e}"))?;
            let (shape, scores) = outputs
                .get("logits")
                .ok_or("missing bgmasr logits output")?
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("could not read bgmasr logits: {e}"))?;
            let [1, frames, width] = &shape[..] else {
                return Err("bgmasr logits must have shape [1, T, vocabulary size]".into());
            };
            let piece = ctc_greedy(scores, *frames as usize, *width as usize, &self.vocab)?;
            if !piece.is_empty() {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&piece);
            }
            samples = &samples[take..];
        }
        Ok(text)
    }
}

fn parse_vocab(json: &str) -> Result<Vec<String>, String> {
    let vocab: Vec<String> =
        serde_json::from_str(json).map_err(|e| format!("invalid bgmasr.vocab JSON: {e}"))?;
    if !matches!(vocab.as_slice(), [blank, unk, _, ..] if blank == "<blank>" && unk == "<unk>") {
        return Err("bgmasr.vocab must start with <blank> and <unk> followed by tokens".into());
    }
    Ok(vocab)
}

fn next_piece_len(samples: &[f32]) -> usize {
    if samples.len() <= MAX_PIECE_SAMPLES {
        samples.len()
    } else {
        crate::audio::find_quietest_split(samples, SPLIT_START_SAMPLES, MAX_PIECE_SAMPLES)
    }
}

fn ctc_greedy(
    scores: &[f32],
    frames: usize,
    width: usize,
    vocab: &[String],
) -> Result<String, String> {
    if width == 0 || width != vocab.len() || frames.checked_mul(width) != Some(scores.len()) {
        return Err("bgmasr logits dimensions do not match the vocabulary".into());
    }
    let mut previous = 0;
    let mut text = String::new();
    for frame in scores.chunks_exact(width) {
        let mut best = 0;
        for id in 1..width {
            // Ties keep the first token, like NumPy argmax.
            if frame[id] > frame[best] {
                best = id;
            }
        }
        // "▁|" is a segment separator the model emits at abrupt breaks
        // between utterances; it is never part of the text.
        if best >= 2 && best != previous && vocab[best].trim_start_matches('▁') != "|" {
            text.push_str(&vocab[best]);
        }
        previous = best;
    }
    Ok(text.replace('▁', " ").trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VOCAB: &str = r#"["<blank>","<unk>","▁здравей","!", "▁свят"]"#;

    #[test]
    fn greedy_collapses_repeats_before_removing_blank_and_unknown() {
        let vocab = parse_vocab(VOCAB).unwrap();
        let ids = [0, 2, 2, 0, 2, 1, 2, 3, 4, 4];
        let mut scores = vec![0.0; ids.len() * vocab.len()];
        for (frame, id) in ids.iter().enumerate() {
            scores[frame * vocab.len() + id] = 1.0;
        }
        assert_eq!(
            ctc_greedy(&scores, ids.len(), vocab.len(), &vocab).unwrap(),
            "здравей здравей здравей! свят"
        );
        assert_eq!(ctc_greedy(&[0.0; 5], 1, 5, &vocab).unwrap(), "");

        let piped = parse_vocab(r#"["<blank>","<unk>","▁а","▁|","▁б"]"#).unwrap();
        let ids = [2, 3, 4];
        let mut scores = vec![0.0; ids.len() * piped.len()];
        for (frame, id) in ids.iter().enumerate() {
            scores[frame * piped.len() + id] = 1.0;
        }
        assert_eq!(ctc_greedy(&scores, ids.len(), piped.len(), &piped).unwrap(), "а б");
        assert_eq!(ctc_greedy(&[], 0, 5, &vocab).unwrap(), "");
        assert!(ctc_greedy(&scores, ids.len(), 4, &vocab).is_err());
        assert!(ctc_greedy(&scores, ids.len() + 1, 5, &vocab).is_err());
    }

    #[test]
    fn pieces_fit_limit_and_split_at_a_quiet_point() {
        let mut samples = vec![1.0; 85 * SAMPLE_RATE];
        let quiet_at = 25 * SAMPLE_RATE;
        samples[quiet_at..quiet_at + 1600].fill(0.0);
        assert_eq!(next_piece_len(&samples), quiet_at + 800);
        assert_eq!(
            next_piece_len(&samples[..MAX_PIECE_SAMPLES]),
            MAX_PIECE_SAMPLES
        );
        assert_eq!(next_piece_len(&[]), 0);

        let mut rest = samples.as_slice();
        while rest.len() > MAX_PIECE_SAMPLES {
            let take = next_piece_len(rest);
            assert!((SPLIT_START_SAMPLES..=MAX_PIECE_SAMPLES).contains(&take));
            rest = &rest[take..];
        }
        assert_eq!(next_piece_len(rest), rest.len());
    }

    #[test]
    fn vocab_parses_sentencepiece_and_rejects_bad_metadata() {
        assert_eq!(parse_vocab(VOCAB).unwrap()[2], "▁здравей");
        for bad in [
            "not JSON",
            "[]",
            r#"["<unk>","<blank>","a"]"#,
            r#"["<blank>","<unk>",2]"#,
        ] {
            assert!(parse_vocab(bad).is_err());
        }
    }
}
