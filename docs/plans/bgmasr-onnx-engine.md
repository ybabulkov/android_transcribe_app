# Plan: bgmasr (Bulgarian CTC, ONNX) as an importable model

## Goal
Let the user import `bgmasr-bg-int8.onnx` (357 MB, single file) like a GGUF model. It gets its own
model chip; when selected, speech is transcribed by an ONNX Runtime engine instead of transcribe.cpp.
Canary (bundled) and every GGUF model keep working exactly as today.

## The model file (already built and verified on desktop)
- Path on dev machine: `~/.local/share/bgmasr-onnx/bgmasr-bg-int8.onnx` (scripts in `scripts/`).
- Input `wav`: float32 `[1, L]`, 16 kHz mono, [-1, 1]. Log-mel is computed inside the graph.
- Output `logits`: float32 `[1, T, 8802]` (25 frames/s). Opset 17, dynamic int8 (MatMulInteger /
  DynamicQuantizeLinear) + standard ops.
- Custom metadata (`custom_metadata_map`):
  - `bgmasr.format` = `"1"` (identifies the file; reject an .onnx without it)
  - `bgmasr.vocab` = JSON array of 8802 strings; index 0 `<blank>`, 1 `<unk>`, rest SentencePiece
    pieces using `▁` (U+2581) as word separator. No byte-fallback pieces.
  - `bgmasr.sample_rate` = `"16000"`, `bgmasr.language` = `"bg"`, `bgmasr.blank` = `"0"`.
- Decode (verified identical to the HF tokenizer on 20/20 clips): per frame argmax → collapse
  consecutive repeats → drop ids 0 and 1 → concat `vocab[id]` → replace `▁` with space → trim.
- Verified on 60 FLEURS bg clips: WER 9.63; empty string for silence / 0.3 s noise; 60 s input runs
  in 1.3 s on desktop CPU (8 threads). Trained/evaluated on ≤30 s pieces.

## Rust changes (`src/`)
1. `Cargo.toml`: add `ort = { version = "=2.0.0-rc.15", default-features = false, features = ["std", "load-dynamic", "api-<N>"] }`
   (pick the api feature matching the bundled ORT version; check the crate source/docs.rs for the
   exact feature names and the `load-dynamic` init call, e.g. `ort::init_from(path)` / env var
   `ORT_DYLIB_PATH`). No download-binaries (no network at build time beyond crates).
   `ndarray` feature only if needed; prefer `ort::value::Tensor::from_array(([1, n], vec))`.
2. New `src/ctc_engine.rs`: `CtcEngine { session, vocab: Vec<String> }`
   - `load(path, threads)`: init ORT once (process-wide `OnceCell`) from `libonnxruntime.so`
     (dlopen by soname; the .so is packaged in the APK by Gradle), build session with
     `intra_threads = threads`, graph optimization level 3 (all); read and validate metadata
     (`bgmasr.format == "1"`, vocab length == logits dim if checkable, sample_rate 16000).
     Clear error strings on failure (shown in status).
   - `transcribe(&mut self, samples: &[f32]) -> Result<String, String>`: split into ≤30 s pieces
     using `crate::audio::find_quietest_split` (search window 20–30 s, mirroring the Python
     `pieces()`; skip pieces < 0.2 s), run each, greedy-decode, join with single spaces.
3. `src/engine.rs`: turn the backend into an enum.
   - `enum Backend { Transcribe { session, task, run_ext }, Ctc(CtcEngine) }` inside `Engine`
     (keep `language`, `ready_status`, `needs_language`).
   - `Engine::load`: if the file extension is `.onnx` → `Backend::Ctc` (task = Transcribe,
     translate ignored); `ready_status`:
       - translate on → `"Ready (this model can't translate)"`
       - language set to something not starting with `bg` → `"Ready (Bulgarian-only model)"`
       - else `"Ready"`.
   - `Engine::run` / `transcribe`: for `Ctc`, call `CtcEngine::transcribe` (it does its own 30 s
     splitting; the existing 60 s outer split may stay — it only feeds ≤60 s blocks).
   - In-place language update: for `Ctc`, just store the language (it is ignored) and recompute
     the Bulgarian-only ready status if the status is re-reported there.
   - `model_needs_language` must stay false for `.onnx`.
4. Nothing else in Rust should need to know about the backend (all callers go through
   `transcribe_speech` / `transcribe_shared` / `transcribe_background`).

## Android / Gradle changes
5. `app/build.gradle.kts`: `implementation("com.microsoft.onnxruntime:onnxruntime-android:<ver>")`
   with `<ver>` matching the ort api feature (1.31.x or 1.32.0; must be ≥ the api level ort was
   built for). This packages `libonnxruntime.so` (+ its JNI lib, unused) for each ABI in
   `abiFilters`. Make sure `packaging.jniLibs` settings (keepDebugSymbols / pickFirst / legacy
   packaging) don't strip or conflict. Check APK size delta and note it.
   Verify 16 KB page-size alignment is still OK (AAR ≥1.20 is 16 KB aligned).
6. `ModelStore.java`: accept `.onnx` next to `.gguf` everywhere `isGguf` is used (rename to
   `isModelFile`, keep behaviour for gguf); chip label: strip `.onnx` too; `isCanaryModel` false.
   Label for `bgmasr-bg-int8.onnx` should read e.g. `bgmasr` / `BG+` (keep the existing label
   logic style; a short readable chip).
7. `ModelsActivity.java` (import at ~line 427): allow `.onnx`; update the "unsupported file"
   message and the in-app "Where to get models" text to mention the bgmasr ONNX file (no direct
   download URL exists yet — say it's a converted file from monydochev/bgmasr; leave a TODO
   constant for a URL).
8. Unit tests (`app/src/test/.../ModelStoreTest.java`): `.onnx` is listed/imported, label, not
   Canary. Rust: a unit test for the greedy CTC decode (pure function `ctc_greedy(&[f32], T, V,
   &vocab)`), and for piece splitting bounds.

## Build, verify
9. `cargo test` for host-side unit tests that don't need ORT; `./gradlew testStandardDebugUnitTest`;
   `./gradlew assembleStandardDebug -PtargetAbis=arm64-v8a` (phone) and an x86_64 build for the
   emulator.
10. Emulator smoke test (orchestrator does this, not the implementer): import the .onnx, select
    its chip, transcribe a Bulgarian clip (`adb emu` mic injection not needed — use the
    "Transcribe file" activity with a FLEURS wav), compare text with desktop output.
11. Bump `versionCode`/`versionName` (`0.2.4-mod.1` / 25). README: short section on the bgmasr
    model (what it is, accuracy table from the desktop test, numbers come out as words,
    Bulgarian only, how to import).

## Out of scope
- Number words → digits (inverse text normalization).
- KenLM beam search. Bundling the model in the APK. Live subtitles tuning (it works through the
  same engine; just make sure nothing panics).

## Risks
- `ort` load-dynamic API/feature names differ from what's written here → read crate source.
- ORT AAR version vs ort api feature mismatch → runtime "API version" error; test on emulator.
- Memory: int8 model ~360 MB file, peak RAM est. 0.6–0.9 GB for 30 s piece (attention is
  chunked/local in the encoder; the 6 reader layers use full attention over ≤750 frames → small).

## Review fixes (Opus review — these override the steps above)
1. **ort features**: `ort = { version = "=2.0.0-rc.15", default-features = false, features = ["std", "load-dynamic"] }`
   (no api-N feature → min runtime API 17). No ndarray: input via `Tensor::from_array(([1usize, n], vec))`,
   output via `try_extract_tensor::<f32>()`. Pin the AAR to an exact version (`onnxruntime-android:1.32.0`).
2. **No panics on load**: call `ort::init_from("libonnxruntime.so")` → `Result`, then `.commit()`/build
   (check exact API in crate source) BEFORE any other ort call; map errors to strings; keep the
   environment in a static (ort holds only a weak ref). Wrap `CtcEngine::load` (and the run) in
   `std::panic::catch_unwind` so a failure falls back to the bundled model instead of leaving
   "Loading model…" forever. Retry-able if init fails. Do not rely on `ORT_DYLIB_PATH`.
3. **Ready status as a method**: replace `ready_status: &'static str` with a method computing it from the
   engine's current language + translate + backend; use it in all the places that report "Ready"
   (engine.rs ~333-337, ~551, ~560, ~574, ~583 and after in-place language update). Statuses must
   still start with "Ready".
4. Add `serde_json = "1"` for the vocab.
5. **Session options**: `with_memory_pattern(false)`, CPU EP with arena allocator off,
   `with_intra_op_spinning(false)`, `with_intra_threads(threads)` (existing heuristic), inter threads 1,
   optimization level 2 (Extended); log load time.
6. **Packaging**: after Gradle resolves the AAR, `unzip -l` it and `readelf -d libonnxruntime.so`.
   If it ships libc++_shared.so add `pickFirsts += "**/libc++_shared.so"`; exclude
   `**/libonnxruntime4j_jni.so`. Report APK size delta.
7. **F-Droid flavor**: `standardImplementation(...)` only. fdroid: BuildConfig flag that rejects `.onnx`
   import with a clear message; `CtcEngine::load` fails cleanly if dlopen fails.
8. **Strings**: update GGUF-only texts in `res/values/strings.xml` and all translated `values-*`
   folders (import label, "Not a GGUF model", etc.) to say GGUF or bgmasr ONNX. No MODEL_LINKS row
   with an empty URL; mention bgmasr in the description text.
9. **Chip label**: `bgmasr-bg-int8.onnx` → `BG+` (special-case names containing "bgmasr"); otherwise
   strip `.onnx` like `.gguf`. Test in ModelStoreTest.
10. Translate toggle may still force a reload for .onnx — acceptable.
