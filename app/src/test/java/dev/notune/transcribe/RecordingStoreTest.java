package dev.notune.transcribe;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;

import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.Arrays;
import java.util.Collections;

import org.junit.Before;
import org.junit.Rule;
import org.junit.Test;
import org.junit.rules.TemporaryFolder;

public class RecordingStoreTest {
    @Rule public TemporaryFolder folder = new TemporaryFolder();
    private RecordingStore store;

    @Before
    public void setUp() {
        store = new RecordingStore(folder.getRoot());
    }

    private void writeAudio(long id, int millis) throws Exception {
        File audio = store.audioFile(id);
        audio.getParentFile().mkdirs();
        Files.write(audio.toPath(), new byte[44 + millis * 32]);
    }

    @Test
    public void takesWithoutTranscriptAreListedNewestFirst() throws Exception {
        writeAudio(100, 1500);
        writeAudio(300, 500);
        store.saveTranscript(200, "text only", "", "");
        store.saveTranscript(100, " Здравей,\n\"свят\" = \\ \u2026 ", "bg-BG", "m.onnx");

        assertEquals(Arrays.asList(300L, 200L, 100L), store.ids());
        assertNull(store.load(300).text);
        assertNull(store.load(200).audio);
        RecordingStore.Entry entry = store.load(100);
        assertEquals("Здравей,\n\"свят\" = \\ \u2026", entry.text);
        assertEquals("bg-BG", entry.language);
        assertEquals("m.onnx", entry.model);
        assertEquals(1500, entry.durationMs);
    }

    @Test
    public void anotherTranscriptionReplacesTheTextButAnEmptyOneDoesNot() throws Exception {
        store.saveTranscript(1, "", "bg-BG", "");
        assertEquals("", store.load(1).text);
        store.saveTranscript(1, "hello", "en-US", "");
        store.saveTranscript(1, " ", "bg-BG", "");
        assertEquals("hello", store.load(1).text);
        assertEquals("en-US", store.load(1).language);
    }

    @Test
    public void newRecordingNeverReusesAnId() throws Exception {
        writeAudio(100, 1000);
        store.saveTranscript(101, "x", "", "");
        assertEquals(102, store.newRecording(100));
    }

    @Test
    public void onlyTheLatestEightTakesAreKept() throws Exception {
        for (long id = 1; id <= 9; id++) writeAudio(id, 1000);
        store.saveTranscript(1, "oldest", "", "");
        assertEquals(Arrays.asList(9L, 8L, 7L, 6L, 5L, 4L, 3L, 2L), store.ids());
        assertFalse(store.audioFile(1).exists());
        assertNull(store.load(1).text);

        writeAudio(store.newRecording(10), 1000);
        assertEquals(10L, (long) store.ids().get(0));
        assertEquals(8, store.ids().size());
        store.newRecording(11);
        assertFalse(store.audioFile(2).exists());
        assertTrue(store.audioFile(3).exists());
        store.deleteAll();
        assertEquals(Collections.emptyList(), store.ids());
    }

    @Test
    public void importsFilesOfOlderVersionsOnce() throws Exception {
        File history = new File(folder.getRoot(), "transcript_history.txt");
        Files.write(history.toPath(),
                "50\tline\\nbreak \\\\ tab\\t.\nbroken\n40\tстар\n".getBytes(StandardCharsets.UTF_8));
        File last = new File(folder.getRoot(), "last_recording.wav");
        Files.write(last.toPath(), new byte[44 + 32]);
        assertTrue(last.setLastModified(60_000));

        store.importOldFiles();
        store.importOldFiles();

        assertEquals(Arrays.asList(60_000L, 50L, 40L), store.ids());
        assertEquals("line\nbreak \\ tab\t.", store.load(50).text);
        assertEquals("стар", store.load(40).text);
        assertFalse(history.exists());
        assertFalse(last.exists());
        assertEquals(Collections.emptyList(), new RecordingStore(folder.newFolder()).ids());
    }
}
