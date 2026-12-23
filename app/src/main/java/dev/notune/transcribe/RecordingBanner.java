package dev.notune.transcribe;

import android.annotation.SuppressLint;
import android.content.Context;
import android.graphics.PixelFormat;
import android.os.SystemClock;
import android.provider.Settings;
import android.util.DisplayMetrics;
import android.util.Log;
import android.view.ContextThemeWrapper;
import android.view.Gravity;
import android.view.LayoutInflater;
import android.view.MotionEvent;
import android.view.View;
import android.view.WindowManager;
import android.widget.Chronometer;

import com.google.android.material.color.DynamicColors;

import java.io.File;

/**
 * A bar on top of other apps that says the keyboard is still recording, with
 * the notification's buttons. A window of our own, because Android takes a
 * notification's banner off the screen after a few seconds. Main thread only.
 */
final class RecordingBanner {
    static final String ENABLED_FILE = "recording_banner";
    private static final String TAG = "RecordingBanner";
    private static final String PREFS = "recording_banner";
    private static final String PREF_Y = "y";
    private static final int MAX_WIDTH_DP = 440;

    private static View view;

    private RecordingBanner() { }

    static boolean isEnabled(Context context) {
        return new File(context.getFilesDir(), ENABLED_FILE).exists()
                && Settings.canDrawOverlays(context);
    }

    static void show(Context app, long startedAt) {
        if (view != null) return;
        // Outside an activity: theme it like the keyboard.
        Context themed = DynamicColors.wrapContextIfAvailable(new ContextThemeWrapper(
                ThemePrefs.wrapForNight(app, ThemePrefs.getMode(app)), R.style.AppTheme));
        View banner = LayoutInflater.from(themed).inflate(R.layout.recording_banner, null);
        Chronometer time = banner.findViewById(R.id.banner_time);
        time.setFormat(app.getString(R.string.recording_active_time));
        time.setBase(SystemClock.elapsedRealtime() - (System.currentTimeMillis() - startedAt));
        time.start();
        banner.findViewById(R.id.banner_done).setOnClickListener(
                v -> RustInputMethodService.stopFromNotification());
        banner.findViewById(R.id.banner_discard).setOnClickListener(
                v -> RustInputMethodService.discardFromNotification());

        DisplayMetrics screen = app.getResources().getDisplayMetrics();
        WindowManager.LayoutParams params = new WindowManager.LayoutParams(
                Math.min(screen.widthPixels, Math.round(MAX_WIDTH_DP * screen.density)),
                WindowManager.LayoutParams.WRAP_CONTENT,
                WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY,
                WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE,
                PixelFormat.TRANSLUCENT);
        params.gravity = Gravity.TOP | Gravity.CENTER_HORIZONTAL;
        params.y = app.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getInt(PREF_Y, 0);
        params.windowAnimations = android.R.style.Animation_Toast;
        params.setTitle("Recording banner");
        WindowManager windows = app.getSystemService(WindowManager.class);
        makeDraggable(banner, params, windows);
        try {
            windows.addView(banner, params);
            view = banner;
        } catch (RuntimeException e) {
            // The notification still has the buttons.
            Log.w(TAG, "Android refused the banner", e);
        }
    }

    static void hide() {
        if (view == null) return;
        view.getContext().getSystemService(WindowManager.class).removeView(view);
        view = null;
    }

    /** Up and down, so that it need not cover what is below it. Remembers where it was left. */
    @SuppressLint("ClickableViewAccessibility") // Dragging has no click to perform.
    private static void makeDraggable(View banner, WindowManager.LayoutParams params,
                                      WindowManager windows) {
        banner.setOnTouchListener(new View.OnTouchListener() {
            private float grabbedAt;

            @Override
            public boolean onTouch(View v, MotionEvent event) {
                switch (event.getAction()) {
                    case MotionEvent.ACTION_DOWN:
                        grabbedAt = event.getRawY() - params.y;
                        return true;
                    case MotionEvent.ACTION_MOVE:
                        int bottom = v.getResources().getDisplayMetrics().heightPixels
                                - v.getHeight();
                        params.y = Math.max(0, Math.min(bottom,
                                Math.round(event.getRawY() - grabbedAt)));
                        if (v == view) windows.updateViewLayout(v, params);
                        return true;
                    case MotionEvent.ACTION_UP:
                        v.getContext().getSharedPreferences(PREFS, Context.MODE_PRIVATE)
                                .edit().putInt(PREF_Y, params.y).apply();
                        return true;
                    default:
                        return false;
                }
            }
        });
    }
}
