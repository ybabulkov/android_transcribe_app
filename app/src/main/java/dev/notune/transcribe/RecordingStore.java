package dev.notune.transcribe;

import java.io.File;
import java.io.IOException;
import java.io.Reader;
import java.io.Writer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.NoSuchFileException;
import java.nio.file.StandardCopyOption;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Properties;
import java.util.Set;
import java.util.TreeSet;

/**
 * The latest takes the user recorded, in {@code files/recordings/}: the audio as
 * {@code <id>.wav} (written by src/recording.rs while recording) and its latest
 * transcript as {@code <id>.txt}. The id is the start time in milliseconds.
 * Pure Java: no Android dependencies.
 */
public final class RecordingStore {
    /** How many takes are kept unless the user picks another number. */
    static final int DEFAULT_LIMIT = 20;
    static final int MAX_LIMIT = 999;
    private static final long WAV_HEADER_BYTES = 44;
    private static final long WAV_BYTES_PER_MS = 32;
    private static final String AUDIO = ".wav";
    private static final String TRANSCRIPT = ".txt";

    public static final class Entry {
        public final long id;
        /** Null for a transcript taken over from an older version. */
        public final File audio;
        public final long durationMs;
        /** Null if it was never transcribed, empty if no speech was recognized. */
        public final String text;
        public final String language;
        public final String model;

        private Entry(long id, File audio, Properties transcript) {
            this.id = id;
            this.audio = audio.isFile() ? audio : null;
            this.durationMs = Math.max(0, audio.length() - WAV_HEADER_BYTES) / WAV_BYTES_PER_MS;
            this.text = transcript.getProperty("text");
            this.language = transcript.getProperty("language", "");
            this.model = transcript.getProperty("model", "");
        }

        public boolean hasText() {
            return text != null && !text.isEmpty();
        }
    }

    private final File filesDir;
    private final File dir;
    private final File limitFile;

    public RecordingStore(File filesDir) {
        this.filesDir = filesDir;
        this.limitFile = new File(filesDir, "recordings_to_keep");
        this.dir = new File(filesDir, "recordings");
    }

    /** How many takes are kept; older ones are deleted, audio and transcript. */
    public int limit() {
        try {
            int limit = Integer.parseInt(new String(Files.readAllBytes(limitFile.toPath()),
                    StandardCharsets.UTF_8).trim());
            return Math.max(1, Math.min(limit, MAX_LIMIT));
        } catch (NoSuchFileException e) {
            return DEFAULT_LIMIT;
        } catch (IOException | NumberFormatException e) {
            // The user picked a number we can't read: don't delete takes they may want.
            return MAX_LIMIT;
        }
    }

    /** Deletes the takes beyond the new limit, see {@link #countBeyond}. */
    public void setLimit(int limit) throws IOException {
        File temp = new File(filesDir, limitFile.getName() + ".tmp");
        Files.write(temp.toPath(), String.valueOf(limit).getBytes(StandardCharsets.UTF_8));
        Files.move(temp.toPath(), limitFile.toPath(), StandardCopyOption.REPLACE_EXISTING);
        dropOldTakes();
    }

    /** How many of the saved takes a limit would delete. */
    public int countBeyond(int limit) {
        return Math.max(0, allIds().size() - limit);
    }

    /** Returns the id for a take starting now. */
    public long newRecording(long now) {
        dropOldTakes();
        long id = now;
        while (audioFile(id).exists() || transcriptFile(id).exists()) id++;
        return id;
    }

    public File audioFile(long id) {
        return new File(dir, id + AUDIO);
    }

    private File transcriptFile(long id) {
        return new File(dir, id + TRANSCRIPT);
    }

    /** Ids of the kept takes, newest first. */
    public List<Long> ids() {
        List<Long> ids = allIds();
        return ids.subList(0, Math.min(ids.size(), limit()));
    }

    private List<Long> allIds() {
        Set<Long> ids = new TreeSet<>(Collections.reverseOrder());
        String[] names = dir.list();
        if (names == null) return new ArrayList<>();
        for (String name : names) {
            if (!name.endsWith(AUDIO) && !name.endsWith(TRANSCRIPT)) continue;
            try {
                ids.add(Long.parseLong(name.substring(0, name.length() - AUDIO.length())));
            } catch (NumberFormatException ignored) {
                // Not one of ours.
            }
        }
        return new ArrayList<>(ids);
    }

    public Entry load(long id) {
        Properties transcript = new Properties();
        try (Reader reader = Files.newBufferedReader(transcriptFile(id).toPath(),
                StandardCharsets.UTF_8)) {
            transcript.load(reader);
        } catch (IOException | IllegalArgumentException ignored) {
            // Missing or unreadable: the audio can be transcribed again.
        }
        return new Entry(id, audioFile(id), transcript);
    }

    /** An empty result never replaces a text recognized earlier. */
    public void saveTranscript(long id, String text, String language, String model)
            throws IOException {
        String trimmed = text == null ? "" : text.trim();
        if (trimmed.isEmpty() && load(id).hasText()) return;
        Properties transcript = new Properties();
        transcript.setProperty("text", trimmed);
        transcript.setProperty("language", language);
        transcript.setProperty("model", model);
        Files.createDirectories(dir.toPath());
        File temp = new File(dir, id + ".tmp");
        try (Writer writer = Files.newBufferedWriter(temp.toPath(), StandardCharsets.UTF_8)) {
            transcript.store(writer, null);
        }
        Files.move(temp.toPath(), transcriptFile(id).toPath(), StandardCopyOption.REPLACE_EXISTING);
        dropOldTakes();
    }

    public void delete(long id) {
        audioFile(id).delete();
        transcriptFile(id).delete();
    }

    public void deleteAll() {
        for (long id : allIds()) delete(id);
    }

    private void dropOldTakes() {
        List<Long> ids = allIds();
        for (long id : ids.subList(Math.min(ids.size(), limit()), ids.size())) delete(id);
    }

    /** Takes over the single "last recording" and the texts older versions kept. */
    public void importOldFiles() throws IOException {
        File history = new File(filesDir, "transcript_history.txt");
        if (history.isFile()) {
            for (String line : Files.readAllLines(history.toPath(), StandardCharsets.UTF_8)) {
                int tab = line.indexOf('\t');
                if (tab <= 0) continue;
                try {
                    saveTranscript(Long.parseLong(line.substring(0, tab)),
                            unescape(line.substring(tab + 1)), "", "");
                } catch (NumberFormatException ignored) {
                    // Damaged line.
                }
            }
            history.delete();
        }
        File last = new File(filesDir, "last_recording.wav");
        if (last.isFile()) {
            Files.createDirectories(dir.toPath());
            Files.move(last.toPath(), audioFile(newRecording(last.lastModified())).toPath());
        }
        new File(filesDir, "last_recording.wav.tmp").delete();
    }

    private static String unescape(String text) {
        StringBuilder result = new StringBuilder(text.length());
        for (int i = 0; i < text.length(); i++) {
            char ch = text.charAt(i);
            if (ch == '\\' && i + 1 < text.length()) {
                ch = text.charAt(++i);
                if (ch == 'n') ch = '\n';
                else if (ch == 'r') ch = '\r';
                else if (ch == 't') ch = '\t';
            }
            result.append(ch);
        }
        return result.toString();
    }
}
