package dev.notune.transcribe;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ServiceInfo;
import android.graphics.drawable.Icon;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.util.Log;

/**
 * Keeps the keyboard's recording alive while the keyboard isn't on screen.
 * Android delivers silence to an app that is out of sight unless it runs a
 * foreground service of the microphone type, which has to start while the
 * keyboard is still visible. The recording itself stays with
 * {@link RustInputMethodService}; this service shows the notification with
 * the Done and Discard buttons and keeps the phone from sleeping. The optional
 * {@link RecordingBanner} offers the same buttons on top of other apps.
 */
public class RecordingService extends Service {
    private static final String TAG = "RecordingService";
    private static final String CHANNEL_ID = "recording";
    private static final int NOTIFICATION_ID = 2;
    private static final int RESULT_NOTIFICATION_ID = 3;
    private static final String ACTION_STOP = "dev.notune.transcribe.STOP_RECORDING";
    private static final String ACTION_DISCARD = "dev.notune.transcribe.DISCARD_RECORDING";
    private static final String ACTION_COPY = "dev.notune.transcribe.COPY_TEXT";
    private static final String EXTRA_TEXT = "text";
    private static final int FAST_ATTEMPTS = 30;
    private static final long FAST_RETRY_DELAY = 100; // ms
    private static final long SLOW_RETRY_DELAY = 1000; // ms

    private enum Phase { IDLE, RECORDING, PROCESSING }

    // Main thread only.
    private static Phase phase = Phase.IDLE;
    private static long startedAt;
    private static RecordingService instance;
    private static final Handler handler = new Handler(Looper.getMainLooper());
    private static int attempts;
    private static boolean keyboardVisible;

    private PowerManager.WakeLock wakeLock;
    private boolean inForeground;

    /** Call when a recording starts, while the keyboard is visible. Harmless if repeated. */
    static void recording(Context context) {
        if (phase != Phase.RECORDING) {
            phase = Phase.RECORDING;
            startedAt = System.currentTimeMillis();
            context.getSystemService(NotificationManager.class).cancel(RESULT_NOTIFICATION_ID);
        }
        if (instance != null && instance.inForeground) {
            instance.updateNotification();
            return;
        }
        attempts = 0;
        updateBanner(context);
        request(context.getApplicationContext());
    }

    /**
     * Asks for the foreground state until Android grants it. It refuses while
     * the keyboard's window isn't on screen, and a recording that starts by
     * itself starts just before that (onWindowShown() precedes the window).
     * Android decides in startService(): repeating only startForeground()
     * would get the first answer again for 10 seconds.
     */
    private static void request(Context context) {
        handler.removeCallbacksAndMessages(null);
        if (phase != Phase.RECORDING || (instance != null && instance.inForeground)) return;
        try {
            // Not startForegroundService(): that crashes the app if Android
            // then refuses the foreground state.
            context.startService(new Intent(context, RecordingService.class));
        } catch (IllegalStateException e) {
            Log.w(TAG, "Android refused the recording service", e);
        }
        handler.postDelayed(() -> request(context),
                ++attempts <= FAST_ATTEMPTS ? FAST_RETRY_DELAY : SLOW_RETRY_DELAY);
    }

    /** The banner is only needed while the keyboard, which shows the recording itself, is away. */
    static void keyboardVisible(Context context, boolean visible) {
        keyboardVisible = visible;
        updateBanner(context);
    }

    private static void updateBanner(Context context) {
        if (phase == Phase.RECORDING && !keyboardVisible && RecordingBanner.isEnabled(context)) {
            RecordingBanner.show(context.getApplicationContext(), startedAt);
        } else {
            RecordingBanner.hide();
        }
    }

    /** The recording has ended; its text is still being worked on. */
    static void processing() {
        if (phase != Phase.RECORDING) return;
        phase = Phase.PROCESSING;
        RecordingBanner.hide();
        if (instance != null && instance.inForeground) instance.updateNotification();
    }

    static void end() {
        phase = Phase.IDLE;
        RecordingBanner.hide();
        handler.removeCallbacksAndMessages(null);
        if (instance != null) instance.finish();
    }

    /** Offers text that could not be typed, because no text field was focused. */
    static void offerText(Context context, String text) {
        createChannel(context);
        Intent copy = new Intent(context, RecordingService.class)
                .setAction(ACTION_COPY).putExtra(EXTRA_TEXT, text);
        PendingIntent pendingCopy = PendingIntent.getService(context, 1, copy,
                PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        context.getSystemService(NotificationManager.class).notify(RESULT_NOTIFICATION_ID,
                new Notification.Builder(context, CHANNEL_ID)
                        .setSmallIcon(R.drawable.ic_mic)
                        .setContentTitle(context.getString(R.string.recording_text_ready))
                        .setContentText(text)
                        .setStyle(new Notification.BigTextStyle().bigText(text))
                        .setContentIntent(openRecordings(context))
                        .setAutoCancel(true)
                        .addAction(action(context, R.drawable.ic_copy,
                                R.string.recording_copy, pendingCopy))
                        .build());
    }

    /** The offered text has been typed after all. */
    static void withdrawText(Context context) {
        context.getSystemService(NotificationManager.class).cancel(RESULT_NOTIFICATION_ID);
    }

    @Override
    public void onCreate() {
        super.onCreate();
        instance = this;
        createChannel(this);
        wakeLock = getSystemService(PowerManager.class)
                .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "transcribe:recording");
        wakeLock.setReferenceCounted(false);
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        String action = intent == null ? null : intent.getAction();
        if (ACTION_STOP.equals(action)) {
            RustInputMethodService.stopFromNotification();
        } else if (ACTION_DISCARD.equals(action)) {
            RustInputMethodService.discardFromNotification();
        } else if (ACTION_COPY.equals(action)) {
            copy(intent.getStringExtra(EXTRA_TEXT));
        }
        if (phase == Phase.IDLE) {
            finish();
        } else if (!inForeground) {
            goForeground();
        }
        return START_NOT_STICKY;
    }

    private void goForeground() {
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                startForeground(NOTIFICATION_ID, notification(),
                        ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE);
            } else {
                startForeground(NOTIFICATION_ID, notification());
            }
            inForeground = true;
            handler.removeCallbacksAndMessages(null);
            wakeLock.acquire();
        } catch (RuntimeException e) {
            Log.w(TAG, "No recording in the background yet, attempt " + attempts + ": " + e);
        }
    }

    /** Not startForeground() again: Android would re-check the right to the microphone. */
    private void updateNotification() {
        getSystemService(NotificationManager.class).notify(NOTIFICATION_ID, notification());
    }

    private void finish() {
        if (wakeLock.isHeld()) wakeLock.release();
        inForeground = false;
        stopForeground(true);
        stopSelf();
    }

    private Notification notification() {
        boolean recording = phase == Phase.RECORDING;
        Notification.Builder builder = new Notification.Builder(this, CHANNEL_ID)
                .setSmallIcon(R.drawable.ic_mic)
                .setContentTitle(getString(
                        recording ? R.string.recording_active : R.string.voice_processing))
                .setContentIntent(openRecordings(this))
                .setVisibility(Notification.VISIBILITY_PUBLIC)
                .setOnlyAlertOnce(true)
                .setOngoing(true);
        if (recording) {
            builder.setContentText(getString(R.string.recording_active_desc))
                    .setWhen(startedAt)
                    .setShowWhen(true)
                    .setUsesChronometer(true)
                    .addAction(action(this, R.drawable.ic_stop, R.string.recording_done,
                            command(ACTION_STOP)))
                    .addAction(action(this, R.drawable.ic_close, R.string.recording_discard,
                            command(ACTION_DISCARD)));
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            builder.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE);
        }
        return builder.build();
    }

    private PendingIntent command(String action) {
        return PendingIntent.getService(this, 0,
                new Intent(this, RecordingService.class).setAction(action),
                PendingIntent.FLAG_IMMUTABLE);
    }

    private void copy(String text) {
        getSystemService(ClipboardManager.class)
                .setPrimaryClip(ClipData.newPlainText(getString(R.string.app_name), text));
        RustInputMethodService.discardPendingText();
        withdrawText(this);
    }

    private static Notification.Action action(Context context, int icon, int label,
                                              PendingIntent intent) {
        return new Notification.Action.Builder(Icon.createWithResource(context, icon),
                context.getString(label), intent).build();
    }

    private static PendingIntent openRecordings(Context context) {
        return PendingIntent.getActivity(context, 0,
                new Intent(context, RecordingsActivity.class), PendingIntent.FLAG_IMMUTABLE);
    }

    private static void createChannel(Context context) {
        context.getSystemService(NotificationManager.class).createNotificationChannel(
                new NotificationChannel(CHANNEL_ID, context.getString(R.string.recording_channel),
                        NotificationManager.IMPORTANCE_LOW));
    }

    @Override
    public void onDestroy() {
        if (wakeLock.isHeld()) wakeLock.release();
        if (instance == this) instance = null;
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
