package dev.notune.transcribe;

import android.content.Context;
import android.util.Log;

import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.StandardCopyOption;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;

/**
 * Which speech models the app can use: the bundled Canary model (absent in
 * F-Droid builds), TinyASR (copied from the APK on first start) and models imported into {@code files/models/}. The
 * selection is the {@code active_model} marker file read by the Rust engine
 * loader: the file name of an imported model, absent/empty = bundled model.
 */
public final class ModelStore {
    private static final String TAG = "ModelStore";
    private static final String ACTIVE_MODEL_FILE = "active_model";
    private static final String ACTIVE_LANGUAGE_FILE = "model_language";
    private static final String LAST_EXPLICIT_LANGUAGE_FILE = "last_explicit_language";
    /** The Bulgarian-only model to go back to when Bulgarian is picked again. */
    private static final String BULGARIAN_MODEL_FILE = "bulgarian_model";

    /** TinyASR, the small bundled model for Bulgarian (tinyModel in app/build.gradle.kts). */
    static final String TINY_MODEL_FILE = "tinyasr-bg.tzf";

    /** Languages the quick switcher offers (BCP-47 tags the engine understands). */
    public static final String LANG_BG = "bg-BG";
    public static final String LANG_EN = "en-US";
    /** Asset directory of the bundled model (see src/assets.rs). */
    private static final String BUILTIN_ASSET_DIR = "builtin-model";

    /** Engine status when there is nothing to load (NO_MODEL_STATUS in src/engine.rs). */
    public static final String NO_MODEL_STATUS = "Error: no speech model installed";

    /** File name of the bundled model (modelPackFiles in app/build.gradle.kts). */
    static final String BUILTIN_MODEL_FILE = "canary-1b-v2-Q8_0.gguf";

    /** The bundled model, offered as the first download when it isn't bundled. */
    public static final String RECOMMENDED_NAME = "Canary 1B v2 Q8";
    public static final String RECOMMENDED_SIZE = "1.1 GB";
    public static final String RECOMMENDED_URL =
            "https://huggingface.co/handy-computer/canary-1b-v2-gguf/resolve/main/" + BUILTIN_MODEL_FILE;

    private static Boolean builtin;

    private ModelStore() {}

    /** True if this build bundles a model (F-Droid builds don't). */
    public static synchronized boolean hasBuiltinModel(Context ctx) {
        if (builtin == null) {
            boolean found = false;
            try {
                String[] names = ctx.getAssets().list(BUILTIN_ASSET_DIR);
                if (names != null) {
                    for (String name : names) {
                        if (name.toLowerCase(Locale.ROOT).endsWith(".gguf")) found = true;
                    }
                }
            } catch (IOException e) {
                Log.w(TAG, "Failed to list bundled model assets", e);
            }
            builtin = found;
        }
        return builtin;
    }

    /** Asset directory of TinyASR and of ONNX models baked in with -PbundleOnnx (app/build.gradle.kts). */
    static final String BUNDLED_ASSET_DIR = "bundled-models";

    /**
     * Bundled ONNX models not yet copied to {@link #modelsDir}. Each is offered
     * once: after it has been copied (or was already there) a marker file keeps
     * a later delete from bringing it back.
     */
    public static List<String> pendingBundledModels(Context ctx) {
        List<String> pending = new ArrayList<>();
        if (!BuildConfig.SUPPORTS_BGMASR_ONNX) return pending;
        try {
            String[] names = ctx.getAssets().list(BUNDLED_ASSET_DIR);
            if (names == null) return pending;
            for (String name : names) {
                if (!isOnnxModel(name) || bundledMarker(ctx, name).exists()) continue;
                if (new File(modelsDir(ctx), name).exists()) {
                    markBundledInstalled(ctx, name);
                } else {
                    pending.add(name);
                }
            }
        } catch (IOException e) {
            Log.w(TAG, "Failed to list bundled ONNX models", e);
        }
        return pending;
    }

    /**
     * Copies TinyASR out of the APK the first time the app runs with it and
     * makes it the model for Bulgarian; it becomes the active one unless
     * another language is set, which it can't do. Happens once: a later
     * delete or choice of another model stays.
     */
    public static void installTinyModel(Context ctx) {
        if (bundledMarker(ctx, TINY_MODEL_FILE).exists()) return;
        File dest = new File(modelsDir(ctx), TINY_MODEL_FILE);
        File tmp = new File(modelsDir(ctx), TINY_MODEL_FILE + ".part");
        try (InputStream in = ctx.getAssets().open(BUNDLED_ASSET_DIR + "/" + TINY_MODEL_FILE)) {
            Files.copy(in, tmp.toPath(), StandardCopyOption.REPLACE_EXISTING);
        } catch (FileNotFoundException e) {
            return; // F-Droid builds don't bundle it
        } catch (IOException e) {
            Log.e(TAG, "Failed to install TinyASR", e);
            tmp.delete();
            return;
        }
        if (!tmp.renameTo(dest)) {
            tmp.delete();
            return;
        }
        rememberBulgarianModel(ctx, TINY_MODEL_FILE);
        if (becomesDefault(activeLanguage(ctx))) {
            setActiveModel(ctx, TINY_MODEL_FILE);
            setActiveLanguage(ctx, LANG_BG);
        }
        markBundledInstalled(ctx, TINY_MODEL_FILE);
    }

    /** True if TinyASR should take over from the model used so far with {@code language}. */
    static boolean becomesDefault(String language) {
        return language.isEmpty() || language.equalsIgnoreCase("auto")
                || language.toLowerCase(Locale.ROOT).startsWith("bg");
    }

    public static void markBundledInstalled(Context ctx, String name) {
        try {
            bundledMarker(ctx, name).createNewFile();
        } catch (IOException e) {
            Log.w(TAG, "Failed to mark bundled model " + name, e);
        }
    }

    private static File bundledMarker(Context ctx, String name) {
        return new File(ctx.getFilesDir(), ".bundled-" + name);
    }

    public static boolean hasAnyModel(Context ctx) {
        return hasBuiltinModel(ctx) || !importedModels(ctx).isEmpty();
    }

    public static File modelsDir(Context ctx) {
        File dir = new File(ctx.getFilesDir(), "models");
        dir.mkdirs();
        return dir;
    }

    /** File names of the imported models, sorted for display. */
    public static List<String> importedModels(Context ctx) {
        return importedModelsInDir(modelsDir(ctx), BuildConfig.SUPPORTS_BGMASR_ONNX);
    }

    static List<String> importedModelsInDir(File modelsDir, boolean supportsOnnx) {
        List<String> names = new ArrayList<>();
        File[] files = modelsDir.listFiles(file -> file.isFile()
                && isModelFile(file.getName())
                && (supportsOnnx || !isOnnxModel(file.getName())));
        if (files != null) {
            for (File f : files) names.add(f.getName());
        }
        names.sort(String.CASE_INSENSITIVE_ORDER);
        return names;
    }

    static boolean isModelFile(String name) {
        return name != null && (name.toLowerCase(Locale.ROOT).endsWith(".gguf")
                || isBulgarianOnly(name));
    }

    static boolean isOnnxModel(String name) {
        return name.toLowerCase(Locale.ROOT).endsWith(".onnx");
    }

    /** True for the models that only know Bulgarian: bgmasr and TinyASR. */
    static boolean isBulgarianOnly(String name) {
        return isOnnxModel(name) || name.equals(TINY_MODEL_FILE);
    }

    /** The selected imported model, or "" for the bundled one. */
    public static String activeModel(Context ctx) {
        File f = new File(ctx.getFilesDir(), ACTIVE_MODEL_FILE);
        if (!f.exists()) return "";
        try {
            return new String(Files.readAllBytes(f.toPath()), StandardCharsets.UTF_8).trim();
        } catch (IOException e) {
            return "";
        }
    }

    /** Selects an imported model; null or "" selects the bundled one. */
    public static void setActiveModel(Context ctx, String fileName) {
        File f = new File(ctx.getFilesDir(), ACTIVE_MODEL_FILE);
        if (fileName == null || fileName.isEmpty()) {
            f.delete();
            return;
        }
        try {
            Files.write(f.toPath(), fileName.getBytes(StandardCharsets.UTF_8));
        } catch (IOException e) {
            Log.e(TAG, "Failed to write " + ACTIVE_MODEL_FILE, e);
        }
    }

    /**
     * Keeps the selection pointing at a model that exists: a deleted model
     * falls back to the bundled one, or without one to the first imported
     * model. Returns the (possibly updated) selection.
     */
    public static String ensureValidSelection(Context ctx) {
        String active = activeModel(ctx);
        List<String> names = importedModels(ctx);
        if (!active.isEmpty() && names.contains(active)) return active;
        if (active.isEmpty() && hasBuiltinModel(ctx)) return active;

        String fallback = hasBuiltinModel(ctx) || names.isEmpty() ? "" : names.get(0);
        if (!fallback.equals(active)) setActiveModel(ctx, fallback);
        return fallback;
    }

    // --- Language -------------------------------------------------------------

    /** The language hint passed to the model; "" = automatic. */
    public static String activeLanguage(Context ctx) {
        return activeLanguageInDir(ctx.getFilesDir());
    }

    static String activeLanguageInDir(File filesDir) {
        return readFile(new File(filesDir, ACTIVE_LANGUAGE_FILE));
    }

    /**
     * Stores the language hint ("" or null = automatic). An explicit language
     * is also remembered as the one to fall back to when a model needs one.
     */
    public static void setActiveLanguage(Context ctx, String tag) {
        setActiveLanguageInDir(ctx.getFilesDir(), tag);
    }

    static void setActiveLanguageInDir(File filesDir, String tag) {
        String value = tag == null ? "" : tag.trim();
        writeFile(new File(filesDir, ACTIVE_LANGUAGE_FILE), value);
        if (!value.isEmpty() && !value.equalsIgnoreCase("auto")) {
            writeFile(new File(filesDir, LAST_EXPLICIT_LANGUAGE_FILE), value);
        }
    }

    /** The last explicitly chosen language, {@link #LANG_BG} if none yet. */
    public static String lastExplicitLanguage(Context ctx) {
        return lastExplicitLanguageInDir(ctx.getFilesDir());
    }

    static String lastExplicitLanguageInDir(File filesDir) {
        String value = readFile(new File(filesDir, LAST_EXPLICIT_LANGUAGE_FILE));
        return value.isEmpty() ? LANG_BG : value;
    }

    /** True for Canary models, which cannot run without an explicit language. */
    public static boolean isCanaryModel(String fileName) {
        return fileName != null && !isOnnxModel(fileName)
                && fileName.toLowerCase(Locale.ROOT).contains("canary");
    }

    /**
     * True if the model with this key ("" = bundled) needs an explicit
     * language, i.e. is a Canary model.
     */
    public static boolean needsExplicitLanguage(String modelKey) {
        return isCanaryModel(modelKey == null || modelKey.isEmpty() ? BUILTIN_MODEL_FILE : modelKey);
    }

    /**
     * Canary has no automatic mode: if it is the model and the language is
     * empty/auto, applies the last explicit language. Returns the language in
     * effect afterwards.
     */
    public static String ensureValidLanguageForModel(Context ctx, String modelFileName) {
        return ensureValidLanguageInDir(ctx.getFilesDir(), modelFileName);
    }

    static String ensureValidLanguageInDir(File filesDir, String modelFileName) {
        String lang = activeLanguageInDir(filesDir);
        if (needsExplicitLanguage(modelFileName) && (lang.isEmpty() || lang.equalsIgnoreCase("auto"))) {
            lang = lastExplicitLanguageInDir(filesDir);
            setActiveLanguageInDir(filesDir, lang);
        }
        return lang;
    }

    /**
     * The language a transcript comes out in: bgmasr and TinyASR only
     * know Bulgarian, whatever the language setting says.
     */
    public static String spokenLanguage(String model, String language) {
        return isBulgarianOnly(model) ? LANG_BG : language;
    }

    /** Remembers a Bulgarian-only {@code model} the user picked; another model forgets it. */
    public static void rememberBulgarianModel(Context ctx, String model) {
        writeFile(new File(ctx.getFilesDir(), BULGARIAN_MODEL_FILE), isBulgarianOnly(model) ? model : "");
    }

    /**
     * The model to use when the user picks {@code language}: a Bulgarian-only
     * model can't do any other, so English moves to one that can, and
     * Bulgarian returns to the Bulgarian-only one.
     */
    public static String modelForLanguage(Context ctx, String language) {
        return modelForLanguage(language, activeModel(ctx),
                readFile(new File(ctx.getFilesDir(), BULGARIAN_MODEL_FILE)),
                hasBuiltinModel(ctx), importedModels(ctx));
    }

    static String modelForLanguage(String language, String active, String bulgarianModel,
                                   boolean hasBuiltin, List<String> imported) {
        if (LANG_BG.equals(language)) {
            return imported.contains(bulgarianModel) ? bulgarianModel : active;
        }
        if (!isBulgarianOnly(active) || hasBuiltin) return isBulgarianOnly(active) ? "" : active;
        for (String name : imported) {
            if (!isBulgarianOnly(name)) return name;
        }
        return active;
    }

    // --- Display names --------------------------------------------------------

    /**
     * A concise chip label for a model file, e.g. "canary-1b-v2-Q8_0.gguf" ->
     * "Canary 1B v2 Q8". An empty name is the bundled model: {@code builtinFallback}.
     */
    public static String shortModelLabel(String fileName, String builtinFallback) {
        if (fileName == null || fileName.isEmpty()) return builtinFallback;
        String base = fileName;
        if (isOnnxModel(base) && base.toLowerCase(Locale.ROOT).contains("bgmasr")) return "BG+";
        if (base.equals(TINY_MODEL_FILE)) return "TinyASR";
        if (isModelFile(base)) {
            base = base.substring(0, base.length() - 5);
        }
        String[] tokens = base.replace('_', ' ').replace('-', ' ').trim().split("\\s+");
        StringBuilder out = new StringBuilder();
        for (String token : tokens) {
            String lower = token.toLowerCase(Locale.ROOT);
            if (lower.isEmpty()) continue;
            // Quantization sub-tokens and architecture noise.
            if (lower.equals("0") || lower.equals("k") || lower.equals("m") || lower.equals("s")
                    || lower.equals("tdt") || lower.equals("ctc")) {
                continue;
            }
            String word;
            if (lower.matches("\\d+(\\.\\d+)?[bm]") || lower.matches("q\\d+")) {
                word = lower.toUpperCase(Locale.ROOT);   // 1b -> 1B, q8 -> Q8
            } else if (lower.matches("[a-z]+")) {
                word = Character.toUpperCase(lower.charAt(0)) + lower.substring(1);
            } else {
                word = lower;                            // v2, v3, ...
            }
            if (out.length() > 0) out.append(' ');
            out.append(word);
        }
        return out.length() == 0 ? fileName : out.toString();
    }

    /**
     * Short labels for the given model keys ("" = bundled), made unique: if
     * two models collapse to the same label, the repeats get " (2)", " (3)", ...
     */
    public static List<String> buildDisambiguatedLabels(List<String> modelKeys, String builtinFallback) {
        List<String> labels = new ArrayList<>(modelKeys.size());
        for (String key : modelKeys) labels.add(shortModelLabel(key, builtinFallback));

        Map<String, Integer> total = new HashMap<>();
        for (String label : labels) {
            Integer n = total.get(label);
            total.put(label, n == null ? 1 : n + 1);
        }
        Map<String, Integer> seen = new HashMap<>();
        for (int i = 0; i < labels.size(); i++) {
            String label = labels.get(i);
            if (total.get(label) > 1) {
                Integer n = seen.get(label);
                int index = n == null ? 1 : n + 1;
                seen.put(label, index);
                labels.set(i, label + " (" + index + ")");
            }
        }
        return labels;
    }

    // --- File helpers ---------------------------------------------------------

    private static String readFile(File f) {
        if (!f.exists()) return "";
        try {
            return new String(Files.readAllBytes(f.toPath()), StandardCharsets.UTF_8).trim();
        } catch (IOException e) {
            return "";
        }
    }

    private static void writeFile(File f, String value) {
        if (value == null || value.isEmpty()) {
            f.delete();
            return;
        }
        try {
            Files.write(f.toPath(), value.getBytes(StandardCharsets.UTF_8));
        } catch (IOException e) {
            Log.e(TAG, "Failed to write " + f.getName(), e);
        }
    }

    /**
     * True if {@code status} ends the current session phase without a result.
     * While recording, only a microphone that never opened (or a cancel) does:
     * a model-load error then comes from the background warm-up, and the
     * recording goes on (the load is retried when capture stops). Once capture
     * has stopped, model-load and transcription failures end the session too.
     */
    public static boolean isTerminalSessionStatus(String status, boolean recording, boolean transcribing) {
        if (recording) return isRecordingFailureStatus(status);
        if (transcribing) return isTranscriptionFailureStatus(status);
        return isRecordingFailureStatus(status) || isTranscriptionFailureStatus(status);
    }

    /** Statuses meaning the microphone is not (or no longer) recording. */
    static boolean isRecordingFailureStatus(String status) {
        return status != null && (
                status.equals("Canceled")
                || status.startsWith("Error: no microphone available")
                || status.startsWith("Error: failed to open microphone"));
    }

    /**
     * Any error ends the attempt so the keyboard cannot stay busy. The
     * built-in-model fallback notice continues the current attempt.
     */
    static boolean isTranscriptionFailureStatus(String status) {
        return status != null && (
                status.equals("Canceled")
                || status.equals(NO_MODEL_STATUS)
                || (status.startsWith("Error") && !status.contains("using built-in model")));
    }

    /** An engine status for display, with the no-model error translated. */
    public static String displayStatus(Context ctx, String status) {
        return NO_MODEL_STATUS.equals(status) ? ctx.getString(R.string.no_model_short) : status;
    }
}
