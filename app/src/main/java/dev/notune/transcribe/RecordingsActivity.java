package dev.notune.transcribe;

import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Intent;
import android.media.MediaPlayer;
import android.os.Bundle;
import android.text.Editable;
import android.text.SpannableStringBuilder;
import android.text.Spanned;
import android.text.TextWatcher;
import android.text.style.ForegroundColorSpan;
import android.util.Log;
import android.view.LayoutInflater;
import android.view.View;
import android.view.ViewGroup;
import android.widget.EditText;
import android.widget.ImageButton;
import android.widget.TextView;

import androidx.annotation.NonNull;
import androidx.appcompat.app.AlertDialog;
import androidx.appcompat.app.AppCompatActivity;
import androidx.core.content.FileProvider;
import androidx.recyclerview.widget.LinearLayoutManager;
import androidx.recyclerview.widget.RecyclerView;

import com.google.android.material.appbar.MaterialToolbar;
import com.google.android.material.button.MaterialButton;
import com.google.android.material.chip.Chip;
import com.google.android.material.chip.ChipGroup;
import com.google.android.material.color.MaterialColors;
import com.google.android.material.dialog.MaterialAlertDialogBuilder;
import com.google.android.material.snackbar.Snackbar;

import java.io.File;
import java.io.IOException;
import java.util.ArrayList;
import java.util.List;

/**
 * The saved takes: transcribe one again with the model and language picked in
 * the chip bar, listen to it, copy its text, share or delete it.
 */
public class RecordingsActivity extends AppCompatActivity {
    private static final String TAG = "RecordingsActivity";

    private RecordingStore recordings;
    private final List<Long> ids = new ArrayList<>();
    private final Adapter adapter = new Adapter();
    private QuickSwitchBarHelper quickSwitchBar;
    /** The take being transcribed, 0 = none. */
    private long busyId;
    private String busyModel = "";
    private String busyLanguage = "";
    private MediaPlayer player;
    private long playingId;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        setContentView(R.layout.activity_recordings);
        recordings = new RecordingStore(getFilesDir());
        quickSwitchBar = new QuickSwitchBarHelper(findViewById(android.R.id.content),
                new PendingSwitchState(), new QuickSwitchBarHelper.Host() {
                    @Override
                    public boolean isRecording() {
                        return false;
                    }

                    @Override
                    public boolean isTranscribing() {
                        return busyId != 0;
                    }

                    @Override
                    public void onSelectionApplied(boolean modelChanged, boolean langChanged) {
                        if (modelChanged || langChanged) {
                            EngineBridge.reloadEngine(getApplicationContext());
                        }
                    }

                    @Override
                    public void onSwitchTapped() {}

                    @Override
                    public void onPendingChanged() {}

                    @Override
                    public void onManageModelsClicked() {
                        startActivity(new Intent(RecordingsActivity.this, ModelsActivity.class));
                    }
                });
        MaterialToolbar toolbar = findViewById(R.id.toolbar);
        toolbar.getMenu().add(R.string.recordings_delete_all).setOnMenuItemClickListener(item -> {
            confirmDeleteAll();
            return true;
        });
        findViewById(R.id.recordings_info).setOnClickListener(v -> pickLimit());
        RecyclerView list = findViewById(R.id.recordings_list);
        list.setLayoutManager(new LinearLayoutManager(this));
        list.setItemAnimator(null);
        list.setAdapter(adapter);
    }

    @Override
    protected void onResume() {
        super.onResume();
        quickSwitchBar.refresh();
        reload();
    }

    @Override
    protected void onStop() {
        super.onStop();
        stopPlaying();
    }

    private void reload() {
        ids.clear();
        ids.addAll(recordings.ids());
        TextView info = findViewById(R.id.recordings_info);
        SpannableStringBuilder text = new SpannableStringBuilder(
                getString(R.string.recordings_info, recordings.limit())).append(' ');
        text.append(getString(R.string.recordings_limit_change), new ForegroundColorSpan(
                MaterialColors.getColor(info, androidx.appcompat.R.attr.colorPrimary)),
                Spanned.SPAN_EXCLUSIVE_EXCLUSIVE);
        info.setText(text);
        findViewById(R.id.recordings_empty).setVisibility(ids.isEmpty() ? View.VISIBLE : View.GONE);
        adapter.notifyDataSetChanged();
    }

    private void transcribe(RecordingStore.Entry entry) {
        if (busyId != 0) return;
        if (!ModelStore.hasAnyModel(this)) {
            startActivity(new Intent(this, ModelsActivity.class));
            return;
        }
        busyId = entry.id;
        busyModel = ModelStore.activeModel(this);
        busyLanguage = ModelStore.spokenLanguage(busyModel, ModelStore.activeLanguage(this));
        adapter.notifyDataSetChanged();
        EngineBridge.transcribeRecording(this, entry.audio);
    }

    private void transcriptionEnded() {
        busyId = 0;
        quickSwitchBar.flushPending();
        reload();
    }

    // Called from Rust
    public void onStatusUpdate(String status) {
        runOnUiThread(() -> {
            if (busyId == 0 || !ModelStore.isTerminalSessionStatus(status, false, true)) return;
            transcriptionEnded();
            snackbar(ModelStore.displayStatus(this, status));
        });
    }

    // Called from Rust
    public void onTextTranscribed(String text) {
        runOnUiThread(() -> {
            try {
                recordings.saveTranscript(busyId, text, busyLanguage, busyModel);
            } catch (IOException e) {
                Log.w(TAG, "Could not save the transcript", e);
            }
            transcriptionEnded();
            if (text.trim().isEmpty()) snackbar(getString(R.string.voice_no_speech));
        });
    }

    private void togglePlaying(RecordingStore.Entry entry) {
        boolean wasPlaying = playingId == entry.id;
        stopPlaying();
        if (wasPlaying) return;
        MediaPlayer next = new MediaPlayer();
        try {
            next.setDataSource(entry.audio.getPath());
            next.prepare();
        } catch (IOException e) {
            Log.w(TAG, "Could not play " + entry.audio.getName(), e);
            next.release();
            snackbar(getString(R.string.recording_play_failed));
            return;
        }
        next.setOnCompletionListener(p -> stopPlaying());
        next.start();
        player = next;
        playingId = entry.id;
        adapter.notifyDataSetChanged();
    }

    private void stopPlaying() {
        if (player == null) return;
        player.release();
        player = null;
        playingId = 0;
        adapter.notifyDataSetChanged();
    }

    private void copy(String text) {
        getSystemService(ClipboardManager.class)
                .setPrimaryClip(ClipData.newPlainText(getString(R.string.recordings_title), text));
        snackbar(getString(R.string.recording_copied));
    }

    private void share(File audio) {
        Intent send = new Intent(Intent.ACTION_SEND)
                .setType("audio/wav")
                .putExtra(Intent.EXTRA_STREAM,
                        FileProvider.getUriForFile(this, getPackageName() + ".files", audio))
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        startActivity(Intent.createChooser(send, null));
    }

    private void confirmDelete(long id) {
        new MaterialAlertDialogBuilder(this)
                .setTitle(R.string.recording_delete_title)
                .setMessage(R.string.recording_delete_body)
                .setNegativeButton(android.R.string.cancel, null)
                .setPositiveButton(R.string.recording_delete, (dialog, which) -> {
                    if (playingId == id) stopPlaying();
                    recordings.delete(id);
                    reload();
                })
                .show();
    }

    private void confirmDeleteAll() {
        if (busyId != 0 || ids.isEmpty()) return;
        new MaterialAlertDialogBuilder(this)
                .setTitle(R.string.recordings_delete_all_title)
                .setMessage(R.string.recordings_delete_all_body)
                .setNegativeButton(android.R.string.cancel, null)
                .setPositiveButton(R.string.recordings_delete_all, (dialog, which) -> {
                    stopPlaying();
                    recordings.deleteAll();
                    reload();
                })
                .show();
    }

    private void pickLimit() {
        View content = getLayoutInflater().inflate(R.layout.dialog_recordings_limit, null);
        EditText input = content.findViewById(R.id.limit_input);
        AlertDialog dialog = new MaterialAlertDialogBuilder(this)
                .setTitle(R.string.recordings_limit_title)
                .setView(content)
                .setNegativeButton(android.R.string.cancel, null)
                .setPositiveButton(R.string.recordings_limit_save,
                        (d, which) -> confirmLimit(parseLimit(input.getText())))
                .show();
        input.addTextChangedListener(new TextWatcher() {
            @Override
            public void beforeTextChanged(CharSequence s, int start, int count, int after) {}

            @Override
            public void onTextChanged(CharSequence s, int start, int before, int count) {}

            @Override
            public void afterTextChanged(Editable s) {
                dialog.getButton(AlertDialog.BUTTON_POSITIVE).setEnabled(parseLimit(s) > 0);
            }
        });
        input.setText(String.valueOf(recordings.limit()));
        // The voice keyboard has no digits, so common numbers can be tapped.
        ChipGroup choices = content.findViewById(R.id.limit_choices);
        for (int limit : new int[] {10, 20, 50, 100, 200}) {
            Chip chip = new Chip(this);
            chip.setText(String.valueOf(limit));
            chip.setOnClickListener(v -> {
                input.setText(chip.getText());
                input.setSelection(input.length());
            });
            choices.addView(chip);
        }
    }

    /** 0 = not a usable number. The field only takes three digits. */
    private static int parseLimit(CharSequence text) {
        return text.length() == 0 ? 0 : Integer.parseInt(text.toString());
    }

    private void confirmLimit(int limit) {
        int dropped = recordings.countBeyond(limit);
        if (dropped == 0) {
            setLimit(limit);
            return;
        }
        new MaterialAlertDialogBuilder(this)
                .setTitle(getResources().getQuantityString(
                        R.plurals.recordings_limit_delete_title, dropped, dropped))
                .setMessage(getResources().getQuantityString(
                        R.plurals.recordings_limit_delete_body, limit, limit))
                .setNegativeButton(android.R.string.cancel, null)
                .setPositiveButton(R.string.recording_delete, (dialog, which) -> setLimit(limit))
                .show();
    }

    private void setLimit(int limit) {
        stopPlaying();
        try {
            recordings.setLimit(limit);
        } catch (IOException e) {
            Log.w(TAG, "Could not save the number of recordings to keep", e);
            snackbar(getString(R.string.recordings_limit_failed));
        }
        reload();
    }

    private void snackbar(String message) {
        Snackbar.make(findViewById(android.R.id.content), message, Snackbar.LENGTH_SHORT).show();
    }

    private final class Adapter extends RecyclerView.Adapter<Holder> {
        @NonNull
        @Override
        public Holder onCreateViewHolder(@NonNull ViewGroup parent, int viewType) {
            return new Holder(LayoutInflater.from(parent.getContext())
                    .inflate(R.layout.item_recording, parent, false));
        }

        @Override
        public void onBindViewHolder(@NonNull Holder holder, int position) {
            holder.bind(recordings.load(ids.get(position)));
        }

        @Override
        public int getItemCount() {
            return ids.size();
        }
    }

    private final class Holder extends RecyclerView.ViewHolder {
        private final TextView meta = itemView.findViewById(R.id.recording_meta);
        private final TextView text = itemView.findViewById(R.id.recording_text);
        private final MaterialButton transcribe = itemView.findViewById(R.id.recording_transcribe);
        private final ImageButton play = itemView.findViewById(R.id.recording_play);
        private final View copy = itemView.findViewById(R.id.recording_copy);
        private final View share = itemView.findViewById(R.id.recording_share);
        private final View delete = itemView.findViewById(R.id.recording_delete);

        Holder(View view) {
            super(view);
        }

        void bind(RecordingStore.Entry entry) {
            meta.setText(RecordingLabels.details(RecordingsActivity.this, entry,
                    System.currentTimeMillis()));
            text.setText(RecordingLabels.text(RecordingsActivity.this, entry));
            text.setAlpha(entry.hasText() ? 1f : 0.6f);

            int audio = entry.audio != null ? View.VISIBLE : View.GONE;
            boolean busy = busyId == entry.id;
            transcribe.setVisibility(audio);
            transcribe.setEnabled(busyId == 0);
            transcribe.setText(busy ? R.string.voice_processing
                    : entry.text == null ? R.string.transcribe : R.string.transcribe_again);
            transcribe.setOnClickListener(v -> transcribe(entry));

            boolean playing = playingId == entry.id;
            play.setVisibility(audio);
            play.setImageResource(playing ? R.drawable.ic_stop : R.drawable.ic_play);
            play.setContentDescription(getString(
                    playing ? R.string.recording_stop : R.string.recording_play));
            play.setOnClickListener(v -> togglePlaying(entry));

            copy.setVisibility(entry.hasText() ? View.VISIBLE : View.GONE);
            copy.setOnClickListener(v -> copy(entry.text));
            share.setVisibility(audio);
            share.setOnClickListener(v -> share(entry.audio));
            delete.setEnabled(!busy);
            delete.setOnClickListener(v -> confirmDelete(entry.id));
        }
    }
}
