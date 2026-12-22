package dev.notune.transcribe;

import android.content.Context;
import android.text.format.DateUtils;

/** How a saved take is described in the keyboard's history and the recordings screen. */
final class RecordingLabels {
    private RecordingLabels() {}

    static String text(Context context, RecordingStore.Entry entry) {
        if (entry.hasText()) return entry.text;
        return context.getString(entry.text == null
                ? R.string.recording_not_transcribed : R.string.voice_no_speech);
    }

    /** "5 minutes ago · 1:23 · BG · Canary 1B v2" */
    static String details(Context context, RecordingStore.Entry entry, long now) {
        StringBuilder out = new StringBuilder(now - entry.id < DateUtils.MINUTE_IN_MILLIS
                ? context.getString(R.string.recording_just_now)
                : DateUtils.getRelativeTimeSpanString(entry.id, now, DateUtils.MINUTE_IN_MILLIS));
        if (entry.audio != null) {
            out.append(" \u00B7 ").append(DateUtils.formatElapsedTime(entry.durationMs / 1000));
        }
        if (entry.hasText() && !entry.language.isEmpty()) {
            out.append(" \u00B7 ").append(language(context, entry.language))
                    .append(" \u00B7 ").append(ModelStore.shortModelLabel(entry.model,
                            context.getString(R.string.quick_builtin_short)));
        }
        return out.toString();
    }

    private static String language(Context context, String tag) {
        if (ModelStore.LANG_BG.equals(tag)) return context.getString(R.string.quick_lang_bg);
        if (ModelStore.LANG_EN.equals(tag)) return context.getString(R.string.quick_lang_en);
        return tag;
    }
}
