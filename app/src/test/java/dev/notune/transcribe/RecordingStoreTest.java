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
    public void onlyTheLatestTwentyTakesAreKept() throws Exception {
        for (long id = 1; id <= 21; id++) writeAudio(id, 1000);
        store.saveTranscript(1, "oldest", "", "");
        assertEquals(20, store.ids().size());
        assertFalse(store.audioFile(1).exists());
        assertNull(store.load(1).text);

        writeAudio(store.newRecording(22), 1000);
        assertEquals(22L, (long) store.ids().get(0));
        assertEquals(20, store.ids().size());
        store.newRecording(23);
        assertFalse(store.audioFile(2).exists());
        assertTrue(store.audioFile(3).exists());
        store.deleteAll();
        assertEquals(Collections.emptyList(), store.ids());
    }

    @Test
    public void theUserPicksHowManyTakesAreKept() throws Exception {
        RecordingStore openedBefore = new RecordingStore(folder.getRoot());
        store.setLimit(30);
        for (long id = 1; id <= 30; id++) writeAudio(id, 1000);
        openedBefore.newRecording(31);
        assertEquals(30, openedBefore.ids().size());

        assertEquals(0, store.countBeyond(30));
        assertEquals(28, store.countBeyond(2));
        store.setLimit(2);
        assertEquals(Arrays.asList(30L, 29L), store.ids());
        assertFalse(store.audioFile(28).exists());
        store.setLimit(50);
        assertEquals(50, new RecordingStore(folder.getRoot()).limit());
    }

    @Test
    public void aDamagedLimitDeletesNothing() throws Exception {
        for (long id = 1; id <= 25; id++) writeAudio(id, 1000);
        Files.write(new File(folder.getRoot(), "recordings_to_keep").toPath(), new byte[0]);
        store.newRecording(26);
        assertEquals(25, store.ids().size());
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
