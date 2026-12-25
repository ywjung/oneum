package app.oneum.android;

import android.Manifest;
import android.app.AlertDialog;
import android.app.NativeActivity;
import android.content.ContentResolver;
import android.content.ContentUris;
import android.content.Intent;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.content.res.Configuration;
import android.database.Cursor;
import android.graphics.Insets;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Environment;
import android.os.Looper;
import android.os.SystemClock;
import android.provider.DocumentsContract;
import android.provider.MediaStore;
import android.provider.OpenableColumns;
import android.provider.Settings;
import android.system.ErrnoException;
import android.system.Os;
import android.util.Log;
import android.util.SparseArray;
import android.util.SparseIntArray;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.InputMethodManager;

import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.ByteBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.Charset;
import java.nio.charset.CodingErrorAction;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/**
 * The one screen of OnEum. The app itself is liboneum.so (Rust), which this native
 * activity loads and which draws the whole screen. This class is what the app cannot
 * do without Java: it tells the app its folders, the margins the system keeps, the
 * theme and what the keyboard types, and it does for the app what only Java offers
 * (pickers, the settings page for storage access, the playback notification).
 * The methods below "for the app" are called from Rust (src/platform/android/java.rs),
 * on a thread of the app's; what must happen on the main thread is posted there.
 */
public final class MainActivity extends NativeActivity {
    private static final String TAG = "OnEum";
    private static final int ASK_NOTIFICATIONS = 2;
    private static final int ASK_MUSIC = 3;
    /**
     * An answer to the question for a right that comes sooner than this was not given
     * by a person: the system did not ask (see onRequestPermissionsResult). On a slow
     * phone the answer of a system that did not ask may come later than this, so the
     * clock is not all that is gone by (see questionSeen).
     */
    private static final long NOT_ASKED_MS = 300;
    /**
     * Under this, with the right's name, it is kept that the system no longer asks
     * for a right: the second "no" was seen. (Under the name alone earlier versions
     * kept the same, but also after a question that was only put away. Such a mark
     * may be right or wrong: see onRequestPermissionsResult for what is made of it.)
     */
    private static final String NO_LONGER_ASKED = "refused:";
    /** What became of a file that was offered (Native.onHandedOut). */
    private static final int HANDED_OUT_KEPT = 0;
    private static final int HANDED_OUT_PUT_AWAY = 1;
    private static final int HANDED_OUT_FAILED = 2;
    /**
     * Pickers and "where to keep this file" are asked for under the ids the app gives
     * (see files.rs: they count up from 1), this added: the request code.
     */
    private static final int PICK_BASE = 1000;

    static {
        // The activity loads the library by itself; loading it here as well is what
        // lets Java find the `native` methods of `Native` in it.
        System.loadLibrary("oneum");
    }

    /**
     * The app is there: its screen was made and has not gone for good. What stays on
     * the home screen when it is not (the widget) asks this before it tells the app
     * anything.
     */
    static volatile boolean up;

    private InputView input;
    /** What TalkBack sees of the app (A11yHost), and the system's word whether it is on. */
    private A11yHost accessibility;
    private android.view.accessibility.AccessibilityManager.AccessibilityStateChangeListener
            accessibilityOn;
    /** Which kind of picker was shown under which request code. */
    private final SparseIntArray picking = new SparseIntArray();
    /** Which file is offered under which request code. */
    private final SparseArray<String> handingOut = new SparseArray<>();
    /**
     * The same two of the run before, where the system ended the app behind a picker (it
     * wanted the memory) and made its screen anew for the answer. Nobody waits for that
     * answer in this run (see answeredLate). Empty in any other run, and from the first
     * picker of this run on.
     */
    private final SparseIntArray pickingBefore = new SparseIntArray();
    private final SparseArray<String> handingOutBefore = new SparseArray<>();
    private static final String KEPT_PICKING = "picking";
    private static final String KEPT_HANDING_OUT = "handingOut";
    private static final String KEPT_FILES = "handingOutFiles";
    private boolean askedForNotifications;
    /** A message that ends the app is on the screen, or on its way there (see alert). */
    private volatile boolean alertUp;
    /**
     * When the system was last asked for the right to read music, and whether it
     * would have explained the question then (see onRequestPermissionsResult).
     */
    private long askedForMusicAt;
    private boolean explainedBefore;
    /**
     * Whether the system's question may have been on the screen since the right to
     * read music was last asked for: the app's window was not the one in front at
     * some moment since. A question is a window of the system's in front of the
     * app's, so where this is false there was none, however long the answer took.
     * (Where it is true there may have been none all the same: the answer's time
     * says the rest.)
     */
    private boolean questionSeen;
    /** 0: the app follows the phone's theme, 1: it is light, 2: it is dark. */
    private int appearance;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        recordCrashes();
        // Off the main thread: the system's record of a crash can be large, and nothing
        // reads the result before the app is up.
        new Thread(this::recordLastExits, "exits").start();
        tellEnvironment();
        super.onCreate(savedInstanceState);
        up = true;
        rememberPickers(savedInstanceState);
        PlaybackService.startAfresh(this);
        Window window = getWindow();
        // The app draws under the system's bars and keeps clear of them itself.
        window.setDecorFitsSystemWindows(false);
        WindowManager.LayoutParams attributes = window.getAttributes();
        attributes.layoutInDisplayCutoutMode =
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES;
        window.setAttributes(attributes);

        // The keyboard comes up when the app asks for it, not by itself (the native
        // activity leaves that to the system, which shows it for a view that takes text).
        window.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_HIDDEN
                | WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE);
        input = new InputView(this);
        addContentView(input, new ViewGroup.LayoutParams(1, 1));
        input.requestFocus();
        // (The text bridge is no field the user knows of: TalkBack leaves it out.)
        input.setImportantForAccessibility(View.IMPORTANT_FOR_ACCESSIBILITY_NO);
        accessibility = new A11yHost(this);
        addContentView(accessibility, new ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        android.view.accessibility.AccessibilityManager manager =
                getSystemService(android.view.accessibility.AccessibilityManager.class);
        accessibilityOn = on -> Native.onAccessibility(on ? 1 : 0);
        manager.addAccessibilityStateChangeListener(accessibilityOn);
        Native.onAccessibility(manager.isEnabled() ? 1 : 0);

        window.getDecorView().setOnApplyWindowInsetsListener((view, insets) -> {
            tellInsets(insets);
            return insets;
        });
        tellTheme(getResources().getConfiguration());
        // A file the app was opened with is opened once. An activity that is made
        // again for a task of old (the system had ended the process and the app is
        // chosen from the recent ones, or by its icon) is handed the intent it was
        // first made with: that file must not play again, in the place of what the
        // listener left.
        Intent first = getIntent();
        boolean old = savedInstanceState != null || (first != null
                && (first.getFlags() & Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0);
        if (!old) {
            open(first);
        }
    }

    /**
     * An exception nothing caught ends the app. What it was is written beside the app's
     * log first, so that "Save the Log" has it: on a phone nobody can look at the
     * system's own record, and the app's log has only what its native side said.
     */
    private void recordCrashes() {
        final File record = new File(new File(getFilesDir(), "logs"), "crash-java.txt");
        final Thread.UncaughtExceptionHandler next = Thread.getDefaultUncaughtExceptionHandler();
        Thread.setDefaultUncaughtExceptionHandler((thread, error) -> {
            try {
                record.getParentFile().mkdirs();
                // Kept short: the last few are what is asked about.
                boolean append = record.length() < 64 * 1024;
                try (java.io.FileWriter out = new java.io.FileWriter(record, append)) {
                    out.write(new java.util.Date() + " on thread " + thread.getName() + "\n"
                            + Log.getStackTraceString(error) + "\n");
                }
            } catch (Throwable ignored) {
                // Nothing more can be done for a crash that cannot be written down.
            }
            if (next != null) {
                next.uncaughtException(thread, error);
            }
        });
    }

    /**
     * How the app's earlier runs ended, as the system remembers it (a crash of the Java
     * side, one of the native side, not answering, ended by the user or for memory),
     * written beside the app's log for "Save the Log". A crash of the native side
     * leaves nothing else that can be read on the phone: for the latest of them the
     * signal and where the crashed thread was follow, on lines that begin with a tab
     * (see {@link Tombstone}).
     */
    private void recordLastExits() {
        try {
            android.app.ActivityManager manager =
                    getSystemService(android.app.ActivityManager.class);
            StringBuilder text = new StringBuilder();
            int detailed = 0;
            for (android.app.ApplicationExitInfo exit
                    : manager.getHistoricalProcessExitReasons(null, 0, 8)) {
                String reason;
                switch (exit.getReason()) {
                    case android.app.ApplicationExitInfo.REASON_CRASH:
                        reason = "crash (Java)";
                        break;
                    case android.app.ApplicationExitInfo.REASON_CRASH_NATIVE:
                        reason = "crash (native)";
                        break;
                    case android.app.ApplicationExitInfo.REASON_ANR:
                        reason = "not answering";
                        break;
                    case android.app.ApplicationExitInfo.REASON_LOW_MEMORY:
                        reason = "low memory";
                        break;
                    case android.app.ApplicationExitInfo.REASON_SIGNALED:
                        reason = "signal " + exit.getStatus();
                        break;
                    case android.app.ApplicationExitInfo.REASON_EXIT_SELF:
                        reason = "exit " + exit.getStatus();
                        break;
                    case android.app.ApplicationExitInfo.REASON_USER_REQUESTED:
                    case android.app.ApplicationExitInfo.REASON_USER_STOPPED:
                        reason = "ended by the user";
                        break;
                    default:
                        reason = "reason " + exit.getReason();
                        break;
                }
                String description = exit.getDescription();
                text.append(new java.util.Date(exit.getTimestamp())).append("  ").append(reason)
                        .append(description == null ? "" : "  " + description).append('\n');
                if (exit.getReason() == android.app.ApplicationExitInfo.REASON_CRASH_NATIVE
                        && detailed < 2) {
                    detailed += 1;
                    for (String line : crashDetails(exit)) {
                        text.append('\t').append(line).append('\n');
                    }
                }
            }
            File record = new File(new File(getFilesDir(), "logs"), "exits.txt");
            record.getParentFile().mkdirs();
            try (java.io.FileWriter out = new java.io.FileWriter(record, false)) {
                out.write(text.toString());
            }
        } catch (IOException | RuntimeException error) {
            Log.w(TAG, "cannot write down how the app ended before", error);
        }
    }

    /** What the system kept of a crash of the native side, in a few lines. */
    private static List<String> crashDetails(android.app.ApplicationExitInfo exit) {
        List<String> lines = new ArrayList<>();
        try (InputStream in = exit.getTraceInputStream()) {
            if (in == null) {
                lines.add("(the system kept no record of it)");
                return lines;
            }
            java.io.ByteArrayOutputStream record = new java.io.ByteArrayOutputStream();
            byte[] part = new byte[64 * 1024];
            int count;
            // A record is a few hundred kilobytes; one far larger is not read to its end.
            while ((count = in.read(part)) > 0 && record.size() < 32 * 1024 * 1024) {
                record.write(part, 0, count);
            }
            byte[] bytes = record.toByteArray();
            try {
                lines.addAll(Tombstone.summary(bytes, 32));
            } catch (IOException | RuntimeException error) {
                // Not the form this was written for: how it begins tells which it is.
                StringBuilder start = new StringBuilder();
                for (int i = 0; i < Math.min(bytes.length, 24); i++) {
                    start.append(String.format("%02x", bytes[i]));
                }
                lines.add("(the system's record of it cannot be read: " + error.getMessage()
                        + "; it begins " + start + ")");
            }
        } catch (IOException | RuntimeException error) {
            lines.add("(the system's record of it cannot be had: " + error + ")");
        }
        return lines;
    }

    /**
     * The app's folders, told through the environment before the library runs. A
     * debuggable build also takes what a verification run passes as extras of the
     * launching intent (ONEUM_SCRIPT and the like).
     */
    private void tellEnvironment() {
        try {
            Os.setenv("ONEUM_DATA_DIR", getFilesDir().getAbsolutePath(), false);
            Os.setenv("TMPDIR", getCacheDir().getAbsolutePath(), true);
            Os.setenv("ONEUM_MUSIC_DIR", Environment
                    .getExternalStoragePublicDirectory(Environment.DIRECTORY_MUSIC)
                    .getAbsolutePath(), false);
            Os.setenv("ONEUM_IMPORT_DIR", importedFolder().getAbsolutePath(), true);
            boolean debuggable =
                    (getApplicationInfo().flags & ApplicationInfo.FLAG_DEBUGGABLE) != 0;
            Bundle extras = getIntent() == null ? null : getIntent().getExtras();
            if (debuggable && extras != null) {
                for (String key : extras.keySet()) {
                    Object value = extras.get(key);
                    if (key.startsWith("ONEUM_") && value != null) {
                        Os.setenv(key, value.toString(), true);
                    }
                    if (key.equals("ONEUM_PAUSED_FOREGROUND_MS") && value != null) {
                        // A verification run does not wait ten minutes to see the
                        // paused service leave the foreground.
                        try {
                            PlaybackService.pausedForegroundMs = Math.max(
                                    1000L, Math.min(3_600_000L, Long.parseLong(value.toString())));
                        } catch (NumberFormatException error) {
                            Log.w(TAG, "not a time: " + value, error);
                        }
                    }
                }
            }
        } catch (ErrnoException error) {
            Log.w(TAG, "cannot tell the app its folders", error);
        }
    }

    private void tellInsets(WindowInsets insets) {
        float density = getResources().getDisplayMetrics().density;
        Insets bars = insets.getInsets(
                WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
        Insets keyboard = insets.getInsets(WindowInsets.Type.ime());
        // Whether the keyboard is on the screen is told apart from what it covers: one
        // that floats over the app covers nothing of it.
        boolean keyboardShown = insets.isVisible(WindowInsets.Type.ime());
        Native.onInsets(bars.top / density, bars.left / density, bars.bottom / density,
                bars.right / density, keyboard.bottom / density, keyboardShown ? 1 : 0);
    }

    private void tellTheme(Configuration configuration) {
        int night = configuration.uiMode & Configuration.UI_MODE_NIGHT_MASK;
        Native.onDark(night == Configuration.UI_MODE_NIGHT_YES ? 1 : 0);
    }

    @Override
    public void onConfigurationChanged(Configuration configuration) {
        super.onConfigurationChanged(configuration);
        tellTheme(configuration);
        showBars();
    }

    @Override
    protected void onStart() {
        super.onStart();
        // The right to read music was given in the settings meanwhile: when it is taken
        // away again there, the system asks anew, and so does the app.
        if (checkSelfPermission(musicPermission()) == PackageManager.PERMISSION_GRANTED) {
            asked().edit()
                    .remove(NO_LONGER_ASKED + musicPermission())
                    .remove(musicPermission())
                    .apply();
        }
        Native.onForeground(1);
    }

    @Override
    protected void onStop() {
        Native.onForeground(0);
        super.onStop();
    }

    @Override
    public void onWindowFocusChanged(boolean hasFocus) {
        super.onWindowFocusChanged(hasFocus);
        if (!hasFocus) {
            questionSeen = true;
        }
    }

    @Override
    public void onRequestPermissionsResult(int request, String[] permissions, int[] results) {
        super.onRequestPermissionsResult(request, permissions, results);
        // The right to read music was given: the library reads its folders again, as
        // when the app comes back (the system's question does not stop the activity,
        // so onStart does not say so).
        if (request != ASK_MUSIC || results.length == 0) {
            return;
        }
        String permission = musicPermission();
        boolean given = results[0] == PackageManager.PERMISSION_GRANTED;
        boolean explains = shouldShowRequestPermissionRationale(permission);
        // The system stops asking with the second "no", and that is when it stops
        // offering to explain: the next ask goes to the settings instead.
        boolean refusedForGood = !given && explainedBefore && !explains;
        // Not given, and nothing to explain before or after: the question was put
        // away without an answer (a touch beside it, Back), which changes nothing and
        // lets the system ask again; or the system did not ask at all (it had stopped
        // asking before that was kept here, or a policy of the phone forbids the
        // right). Both come here as "not given".
        boolean unanswered = !given && !explainedBefore && !explains;
        boolean markedBefore = asked().getBoolean(permission, false);
        android.content.SharedPreferences.Editor kept = asked().edit()
                .putBoolean(NO_LONGER_ASKED + permission, refusedForGood);
        if (!unanswered) {
            // An earlier version's mark has done its work: the right is given, or the
            // system showed by a real answer whether it still asks.
            kept.remove(permission);
        }
        kept.apply();
        if (given) {
            Native.onForeground(1);
            return;
        }
        // Where the system did not ask, the press that asked would do nothing: it
        // leads to the settings. That it did not ask is told by an answer that came
        // at once, by the app's window having been in front all the time (a question
        // is a window in front of it: on a slow phone the answer of a system that did
        // not ask may take longer than "at once"), or by an earlier version's mark
        // (which may also stand after a question that was only put away: then the
        // system has asked now, and the settings follow as they did with that
        // version). Nothing is kept of this guess, so that a question put away in a
        // hurry is asked again the next time.
        boolean atOnce = SystemClock.elapsedRealtime() - askedForMusicAt < NOT_ASKED_MS;
        if (unanswered && (atOnce || !questionSeen || markedBefore)) {
            showAppSettings();
        }
    }

    @Override
    protected void onDestroy() {
        // The app cannot start a second time in one process: when its screen goes for
        // good, it saves what it keeps and the process ends (this call does not return).
        up = false;
        NowPlayingWidget.appGone(this);
        PlaybackService.end(this);
        // Not finishing, for a change of the configuration: the system makes the
        // screen anew for a change it does not leave to the app (an overlay, a font),
        // and means to show the app again at once. It does not, once the process has
        // ended: the app is opened again as after a lost graphics device, and the
        // music that was playing goes on in it.
        if (!isFinishing() && isChangingConfigurations()) {
            startActivity(new Intent(this, RelaunchActivity.class)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    .putExtra(RelaunchActivity.PID, android.os.Process.myPid()));
        }
        Native.onDestroy(isFinishing() ? 1 : 0);
        super.onDestroy();
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        open(intent);
    }

    // ----- for the app ------------------------------------------------------------------

    /** The language the phone is set to ("ko", "en"). */
    public String language() {
        return Locale.getDefault().getLanguage();
    }

    /** Bytes in the Korean code page 949 as text; null if they are not that. */
    public String decodeKorean(byte[] bytes) {
        try {
            Charset korean = Charset.isSupported("x-windows-949")
                    ? Charset.forName("x-windows-949") : Charset.forName("EUC-KR");
            return korean.newDecoder()
                    .onMalformedInput(CodingErrorAction.REPORT)
                    .onUnmappableCharacter(CodingErrorAction.REPORT)
                    .decode(ByteBuffer.wrap(bytes))
                    .toString();
        } catch (CharacterCodingException | IllegalArgumentException error) {
            return null;
        }
    }

    public boolean openWebPage(String address) {
        try {
            startActivity(new Intent(Intent.ACTION_VIEW, Uri.parse(address))
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
            return true;
        } catch (RuntimeException error) {
            Log.w(TAG, "no app opens the web page", error);
            return false;
        }
    }

    /**
     * For the app: a message of something that ends it. The app is told through
     * {@link #alertUp} when the message has been put away, and ends only then: a
     * dialog that is only asked for is gone with the process before it can be read.
     */
    public void alert(String title, String body) {
        alertUp = true;
        runOnUiThread(() -> {
            if (isFinishing() || isDestroyed()) {
                alertUp = false;
                return;
            }
            try {
                // What went wrong can be copied, to be passed on as it is written.
                new AlertDialog.Builder(this)
                        .setTitle(title)
                        .setMessage(body)
                        .setPositiveButton(android.R.string.ok, null)
                        .setNeutralButton(android.R.string.copy,
                                (dialog, which) -> putOnClipboard(title + "\n" + body))
                        .setOnDismissListener(dialog -> alertUp = false)
                        .show();
            } catch (RuntimeException error) {
                // (No window to show it in: the app does not wait for what is not there.)
                Log.w(TAG, "cannot show the message", error);
                alertUp = false;
            }
        });
    }

    /**
     * For the app: whether the message of {@link #alert} is still to be read. Never on
     * the main thread, which must not wait for a dialog that only it can show and put
     * away.
     */
    public boolean alertUp() {
        return alertUp && !Looper.getMainLooper().isCurrentThread();
    }

    /** For the app: keeps the password of a network folder (see {@link Secrets}). */
    public boolean secretPut(String id, String secret) {
        return Secrets.put(getApplicationContext(), id, secret);
    }

    /** For the app: the password kept under this name, or null. */
    public String secretGet(String id) {
        return Secrets.get(getApplicationContext(), id);
    }

    /** For the app: forgets the password kept under this name; false if it is still kept. */
    public boolean secretRemove(String id) {
        return Secrets.remove(getApplicationContext(), id);
    }

    /** For the app: puts a text on the system's clipboard (the app has none of its own). */
    public void copyText(String text) {
        runOnUiThread(() -> putOnClipboard(text));
    }

    private void putOnClipboard(String text) {
        try {
            android.content.ClipboardManager clipboard =
                    getSystemService(android.content.ClipboardManager.class);
            clipboard.setPrimaryClip(android.content.ClipData.newPlainText("OnEum", text));
        } catch (RuntimeException error) {
            // (A text too large for the system to pass between apps, for one.)
            Log.w(TAG, "cannot copy the text", error);
        }
    }

    /**
     * How the app looks: 0 as the phone is set, 1 light, 2 dark. The icons of the
     * system's bars are drawn to be read on it (light ones on a dark app).
     */
    public void setAppearance(int mode) {
        runOnUiThread(() -> {
            appearance = mode;
            showBars();
        });
    }

    private void showBars() {
        int night = getResources().getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK;
        boolean dark = appearance == 2
                || (appearance == 0 && night == Configuration.UI_MODE_NIGHT_YES);
        WindowInsetsController controller = getWindow().getInsetsController();
        if (controller != null) {
            int light = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS
                    | WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS;
            controller.setSystemBarsAppearance(dark ? 0 : light, light);
        }
    }

    public void showKeyboard(boolean show) {
        runOnUiThread(() -> {
            InputMethodManager manager = getSystemService(InputMethodManager.class);
            if (manager == null) {
                return;
            }
            input.setTyping(show);
            if (show) {
                input.requestFocus();
                input.clear();
                manager.showSoftInput(input, 0);
            } else {
                manager.hideSoftInputFromWindow(input.getWindowToken(), 0);
            }
        });
    }

    /** The field that is typed into holds a password, or no longer does. */
    public void secretKeyboard(boolean secret) {
        runOnUiThread(() -> input.setSecret(secret));
    }

    /**
     * The screen was touched while a field is typed into. The input method starts from
     * nothing if it `held` something (the touch may have changed the field), and the
     * keyboard is asked for again, as a text field of the system's asks at every tap:
     * it may have gone without the app hearing of it, and the field that is tapped
     * would not get it back (the app asks only when a field begins to be typed into).
     * Nothing happens if the keyboard is up.
     */
    public void touchedWhileTyping(boolean held) {
        runOnUiThread(() -> {
            if (held) {
                input.clear();
            }
            InputMethodManager manager = getSystemService(InputMethodManager.class);
            if (manager != null && input.isTyping()) {
                input.requestFocus();
                manager.showSoftInput(input, 0);
            }
        });
    }

    /**
     * For the app: it cannot go on in this process (its graphics device is gone) and is
     * about to end itself. {@link RelaunchActivity}, in a process of its own, opens the
     * app again once this process is gone. Not posted to the main thread: the app ends
     * right after this call.
     */
    public void relaunch() {
        PlaybackService.end(this);
        startActivity(new Intent(this, RelaunchActivity.class)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                .putExtra(RelaunchActivity.PID, android.os.Process.myPid()));
    }

    /** For the app: a line the system shows for a moment, also once the app is gone. */
    public void notice(String text) {
        runOnUiThread(() -> android.widget.Toast.makeText(
                getApplicationContext(), text, android.widget.Toast.LENGTH_LONG).show());
    }

    /** The app's accessibility tree (src/platform/android/a11y.rs), for A11yHost. */
    public void accessibilityTree(String json) {
        runOnUiThread(() -> accessibility.update(json));
    }

    /**
     * For verification (debuggable builds): asks of the node that says {@code said} what
     * TalkBack would, 1 moving onto it, 2 a double tap. What came of it is logged.
     */
    public void accessibilityAsk(String said, int what) {
        if ((getApplicationInfo().flags & ApplicationInfo.FLAG_DEBUGGABLE) == 0) {
            return;
        }
        runOnUiThread(() -> Log.i(TAG, "a11y ask " + what + ": "
                + (accessibility.ask(said, what) ? "done" : "no such node")));
    }

    /** Leaves the app without ending it: it goes behind what was there before. */
    public void moveToBack() {
        runOnUiThread(() -> moveTaskToBack(true));
    }

    public boolean hasAllFilesAccess() {
        return Environment.isExternalStorageManager();
    }

    /**
     * Whether this build can be given all files access at all: only one whose manifest
     * asks for it. The build for Google Play does not (Play does not permit it to a
     * music player), and then the system's page has no switch for the app.
     */
    public boolean offersAllFilesAccess() {
        try {
            String[] asked = getPackageManager()
                    .getPackageInfo(getPackageName(), PackageManager.GET_PERMISSIONS)
                    .requestedPermissions;
            if (asked != null) {
                for (String permission : asked) {
                    if (Manifest.permission.MANAGE_EXTERNAL_STORAGE.equals(permission)) {
                        return true;
                    }
                }
            }
        } catch (PackageManager.NameNotFoundException error) {
            Log.w(TAG, "the app's own package was not found", error);
        }
        return false;
    }

    /** The system's right to read music and audio, by Android's version. */
    private static String musicPermission() {
        return Build.VERSION.SDK_INT >= 33
                ? Manifest.permission.READ_MEDIA_AUDIO
                : Manifest.permission.READ_EXTERNAL_STORAGE;
    }

    /** Whether music can be read by its path: with that right, or with all files access. */
    public boolean hasMusicAccess() {
        return Environment.isExternalStorageManager()
                || checkSelfPermission(musicPermission()) == PackageManager.PERMISSION_GRANTED;
    }

    /** Where it is kept that the system no longer asks for the right to read music. */
    private android.content.SharedPreferences asked() {
        return getSharedPreferences("asked", MODE_PRIVATE);
    }

    /**
     * Asks for the right to read music and audio. Where the system no longer asks (the
     * user said no to it twice), the app's page of the system's settings is shown.
     * (Once the right is offered to be explained again, the system asks again: it was
     * changed in the settings meanwhile.)
     */
    public void askMusicAccess() {
        runOnUiThread(() -> {
            String permission = musicPermission();
            boolean explains = shouldShowRequestPermissionRationale(permission);
            if (asked().getBoolean(NO_LONGER_ASKED + permission, false) && !explains) {
                showAppSettings();
                return;
            }
            explainedBefore = explains;
            askedForMusicAt = SystemClock.elapsedRealtime();
            // (A window that is not in front now is not seen to leave the front
            // later: then only the answer's time is gone by.)
            questionSeen = !hasWindowFocus();
            requestPermissions(new String[] {permission}, ASK_MUSIC);
        });
    }

    /** The app's page of the system's settings, where its rights are given. */
    private void showAppSettings() {
        try {
            startActivity(new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                    Uri.parse("package:" + getPackageName())));
        } catch (RuntimeException error) {
            Log.w(TAG, "no settings page of the app", error);
        }
    }

    public void askAllFilesAccess() {
        runOnUiThread(() -> {
            try {
                startActivity(new Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION,
                        Uri.parse("package:" + getPackageName())));
            } catch (RuntimeException error) {
                // Some phones have only the list of all apps.
                try {
                    startActivity(new Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION));
                } catch (RuntimeException second) {
                    Log.w(TAG, "no settings page for all files access", second);
                }
            }
        });
    }

    /** Where it is kept that music was chosen in the system's picker before. */
    private android.content.SharedPreferences picker() {
        return getSharedPreferences("picker", MODE_PRIVATE);
    }

    private static final String PICKED_MUSIC = "picked_music";

    /** Shows the system's picker: 0 a folder, 1 music files, 2 one file of any kind. */
    public void pick(int kind, int id) {
        runOnUiThread(() -> {
            Intent intent;
            if (kind == 0) {
                intent = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
            } else {
                intent = new Intent(Intent.ACTION_OPEN_DOCUMENT)
                        .addCategory(Intent.CATEGORY_OPENABLE)
                        .setType("*/*")
                        .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, kind == 1);
                if (kind == 1) {
                    // Music, and files of no kind the system knows: WavPack, Monkey's
                    // Audio and DSD files are such to Android, and asked for audio
                    // alone the picker shows them greyed out. The picker is the only
                    // way to them for the build that has no all files access. (What
                    // is chosen and is not music does not become a song.)
                    intent.putExtra(Intent.EXTRA_MIME_TYPES,
                            new String[] {"audio/*", "application/octet-stream"});
                }
                // Asked for music the first time, the picker opens on its "Recent"
                // page, which lists nothing that is music to it and shows no way on:
                // it is opened in the Music folder instead. Once music was chosen the
                // picker opens where it was left, which it remembers by itself.
                if (kind == 1 && !picker().getBoolean(PICKED_MUSIC, false)) {
                    intent.putExtra(DocumentsContract.EXTRA_INITIAL_URI,
                            DocumentsContract.buildDocumentUri(
                                    "com.android.externalstorage.documents",
                                    "primary:" + Environment.DIRECTORY_MUSIC));
                }
            }
            forgetPickersBefore();
            try {
                picking.put(PICK_BASE + id, kind);
                startActivityForResult(intent, PICK_BASE + id);
            } catch (RuntimeException error) {
                Log.w(TAG, "no picker", error);
                picking.delete(PICK_BASE + id);
                Native.onPicked(id, "");
            }
        });
    }

    /**
     * Asks where to keep the file at {@code path} and copies it there. The app is told
     * under {@code id} once it is kept there, the question was put away, or it could not
     * be written (Native.onHandedOut).
     */
    public void handOut(String path, String name, int id) {
        runOnUiThread(() -> {
            Intent intent = new Intent(Intent.ACTION_CREATE_DOCUMENT)
                    .addCategory(Intent.CATEGORY_OPENABLE)
                    .setType(name.endsWith(".m3u8") || name.endsWith(".m3u")
                            ? "audio/x-mpegurl" : "application/octet-stream")
                    .putExtra(Intent.EXTRA_TITLE, name);
            forgetPickersBefore();
            try {
                handingOut.put(PICK_BASE + id, path);
                startActivityForResult(intent, PICK_BASE + id);
            } catch (RuntimeException error) {
                Log.w(TAG, "no place to keep a file", error);
                handingOut.remove(PICK_BASE + id);
                Native.onHandedOut(id, HANDED_OUT_FAILED);
            }
        });
    }

    /** What plays, for the notification and the lock screen. Times in milliseconds. */
    /**
     * The app is about to make sound (it calls this from its own thread, not the main
     * one): true if the sound is this app's or is now, false while something else
     * keeps it. See PlaybackService.claim.
     */
    public boolean claimSound() {
        if (PlaybackService.hasSound()) {
            return true;
        }
        FutureTask<Boolean> asked =
                new FutureTask<>(() -> PlaybackService.claim(getApplicationContext()));
        runOnUiThread(asked);
        try {
            return asked.get(1500, TimeUnit.MILLISECONDS);
        } catch (InterruptedException | ExecutionException | TimeoutException error) {
            // The main thread is busy: the music is not held back for it. The service
            // asks when it hears of the playing (PlaybackService.show).
            Log.w(TAG, "could not ask for the sound in time", error);
            return true;
        }
    }

    /** The app's answer to the end of an interruption: it plays on, or it does not. */
    public void soundSettled(boolean resumed) {
        runOnUiThread(() -> PlaybackService.settled(resumed));
    }

    public void updatePlayback(String title, String artist, String album, long durationMs,
            long positionMs, boolean playing, float speed, String artPath) {
        PlaybackService.State state = new PlaybackService.State(
                title, artist, album, durationMs, positionMs, playing, speed, artPath);
        runOnUiThread(() -> {
            if (playing) {
                askForNotifications();
            }
            PlaybackService.update(this, state);
        });
    }

    public void stopPlayback() {
        runOnUiThread(() -> {
            // (The notification goes too, also one the service no longer shows.)
            PlaybackService.end(this);
            NowPlayingWidget.nothing(this);
        });
    }

    // ----- pickers, files from other apps -----------------------------------------------

    /** Once, when music first plays: without the right the notification is not shown. */
    private void askForNotifications() {
        if (askedForNotifications || Build.VERSION.SDK_INT < 33) {
            return;
        }
        askedForNotifications = true;
        if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(
                    new String[] {Manifest.permission.POST_NOTIFICATIONS}, ASK_NOTIFICATIONS);
        }
    }

    /** What is asked of the user in another app's window, for a run after this one. */
    @Override
    protected void onSaveInstanceState(Bundle state) {
        super.onSaveInstanceState(state);
        int[] picks = new int[picking.size()];
        for (int i = 0; i < picks.length; i++) {
            picks[i] = picking.keyAt(i);
        }
        int[] offers = new int[handingOut.size()];
        String[] files = new String[offers.length];
        for (int i = 0; i < offers.length; i++) {
            offers[i] = handingOut.keyAt(i);
            files[i] = handingOut.valueAt(i);
        }
        state.putIntArray(KEPT_PICKING, picks);
        state.putIntArray(KEPT_HANDING_OUT, offers);
        state.putStringArray(KEPT_FILES, files);
    }

    /** What the run before kept in onSaveInstanceState (null: there is nothing). */
    private void rememberPickers(Bundle state) {
        int[] picks = state == null ? null : state.getIntArray(KEPT_PICKING);
        int[] offers = state == null ? null : state.getIntArray(KEPT_HANDING_OUT);
        String[] files = state == null ? null : state.getStringArray(KEPT_FILES);
        for (int i = 0; picks != null && i < picks.length; i++) {
            pickingBefore.put(picks[i], 1);
        }
        for (int i = 0; offers != null && files != null && i < offers.length; i++) {
            handingOutBefore.put(offers[i], files[i]);
        }
    }

    /**
     * This run asks something itself, under numbers the run before used too: an answer
     * from here on is one to this run. (The answer the screen was made anew for comes
     * before anything can be asked.)
     */
    private void forgetPickersBefore() {
        pickingBefore.clear();
        handingOutBefore.clear();
    }

    /**
     * The answer to a question of the run before, whose process the system ended while
     * its picker was up. The file that was to be kept is written now (the place the user
     * chose for it is there already, and empty); what was chosen to be read is asked for
     * again: who asked for it, and what for, went with that run. Either way the user is
     * told. False for any other answer.
     */
    private boolean answeredLate(int request, int result, Intent data) {
        String from = handingOutBefore.get(request);
        boolean picked = pickingBefore.indexOfKey(request) >= 0;
        if (from == null && !picked) {
            return false;
        }
        forgetPickersBefore();
        if (result != RESULT_OK || data == null) {
            return true;
        }
        Uri to = data.getData();
        if (from != null && to != null) {
            new Thread(() -> notice(getString(copyOut(new File(from), to)
                    ? R.string.late_kept : R.string.late_not_kept)), "oneum-export").start();
        } else {
            notice(getString(from != null ? R.string.late_not_kept : R.string.late_picked));
        }
        return true;
    }

    @Override
    protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        if (answeredLate(request, result, data)) {
            return;
        }
        String from = handingOut.get(request);
        if (from != null) {
            handingOut.remove(request);
            int id = request - PICK_BASE;
            if (result != RESULT_OK) {
                Native.onHandedOut(id, HANDED_OUT_PUT_AWAY);
            } else if (data == null || data.getData() == null) {
                Native.onHandedOut(id, HANDED_OUT_FAILED);
            } else {
                Uri to = data.getData();
                new Thread(() -> Native.onHandedOut(id,
                        copyOut(new File(from), to) ? HANDED_OUT_KEPT : HANDED_OUT_FAILED),
                        "oneum-export").start();
            }
            return;
        }
        int index = picking.indexOfKey(request);
        if (index < 0) {
            return;
        }
        int kind = picking.valueAt(index);
        picking.removeAt(index);
        int id = request - PICK_BASE;
        List<Uri> chosen = new ArrayList<>();
        if (result == RESULT_OK && data != null) {
            if (data.getClipData() != null) {
                for (int i = 0; i < data.getClipData().getItemCount(); i++) {
                    chosen.add(data.getClipData().getItemAt(i).getUri());
                }
            } else if (data.getData() != null) {
                chosen.add(data.getData());
            }
        }
        if (chosen.isEmpty()) {
            Native.onPicked(id, "");
        } else if (kind == 0) {
            String folder = folderPath(chosen.get(0));
            boolean told = folder != null && folder.indexOf('\n') < 0 && folder.indexOf('\r') < 0;
            if (told) {
                Native.onPicked(id, folder);
            } else {
                // Chosen, and of no use (a folder of another app's, of a cloud): the
                // listener is told, which a picker that was put away is not.
                Native.onPickFailed(id);
            }
        } else {
            // Music that was chosen is kept; a file that is read once (a playlist, a
            // correction file) is not.
            boolean keep = kind == 1;
            if (keep) {
                picker().edit().putBoolean(PICKED_MUSIC, true).apply();
            }
            new Thread(() -> {
                String paths = pathsOf(chosen, keep);
                if (paths.isEmpty()) {
                    Native.onPickFailed(id);
                } else {
                    Native.onPicked(id, paths);
                }
            }, "oneum-import").start();
        }
    }

    /**
     * The path of a folder chosen in the system's picker, for the folders of shared
     * storage (the phone's own, a card, a drive that is plugged in): the picker hands
     * out an address, and with "all files access" the folder is read by its path.
     */
    private String folderPath(Uri tree) {
        if (!"com.android.externalstorage.documents".equals(tree.getAuthority())) {
            return null;
        }
        String id = DocumentsContract.getTreeDocumentId(tree);
        int colon = id.indexOf(':');
        if (colon < 0) {
            return null;
        }
        String volume = id.substring(0, colon);
        String below = id.substring(colon + 1);
        File root = "primary".equalsIgnoreCase(volume)
                ? Environment.getExternalStorageDirectory()
                : new File("/storage", volume);
        return (below.isEmpty() ? root : new File(root, below)).getAbsolutePath();
    }

    /** Copies what the addresses name into the app's cache; the paths, one a line. */
    /**
     * Where the app keeps its copies of music it cannot read where it is (a file of a
     * cloud drive, of another app). Not in the cache: the system empties that when
     * the phone runs short of room, and the songs would be gone from the library.
     * The app deletes a copy when its song is removed from the library.
     */
    private File importedFolder() {
        return new File(getFilesDir(), "Imported");
    }

    /**
     * Paths the app can read for these files, one a line: the files themselves where
     * they lie in shared storage and can be read there (then they are used where they
     * are, like the music folders), copies of the others. With `keep`, the copies of
     * music are kept (see importedFolder); otherwise they are in the cache. The app is
     * told the names of those that could not be read, which the listener would
     * otherwise miss without a word.
     */
    private String pathsOf(List<Uri> from, boolean keep) {
        StringBuilder paths = new StringBuilder();
        List<Uri> elsewhere = new ArrayList<>();
        for (Uri uri : from) {
            String path = filePath(uri);
            // (A file whose own name has a line break in it cannot be told in a list
            // of lines: it is copied, under a name without one.)
            if (path != null && path.indexOf('\n') < 0 && path.indexOf('\r') < 0) {
                paths.append(path).append('\n');
            } else {
                elsewhere.add(uri);
            }
        }
        List<String> leftOut = new ArrayList<>();
        if (!elsewhere.isEmpty()) {
            paths.append(copyIn(elsewhere, keep, leftOut));
        }
        if (!leftOut.isEmpty()) {
            Native.onLeftOut(from.size() - leftOut.size(), String.join("\n", leftOut));
        }
        return paths.toString();
    }

    /**
     * The path of the file behind an address of the system's, if it is a file of
     * shared storage that the app can read (with "all files access"); null otherwise.
     */
    private String filePath(Uri uri) {
        try {
            String path = null;
            String authority = uri.getAuthority();
            // (An address may name the user it is for in front of the provider:
            // "0@media".)
            if (authority != null && authority.indexOf('@') >= 0) {
                authority = authority.substring(authority.lastIndexOf('@') + 1);
            }
            if (DocumentsContract.isDocumentUri(this, uri)) {
                String id = DocumentsContract.getDocumentId(uri);
                int colon = id.indexOf(':');
                String kind = colon < 0 ? "" : id.substring(0, colon);
                String rest = colon < 0 ? id : id.substring(colon + 1);
                if ("com.android.externalstorage.documents".equals(authority) && colon >= 0) {
                    File root = "primary".equalsIgnoreCase(kind)
                            ? Environment.getExternalStorageDirectory()
                            : new File("/storage", kind);
                    path = new File(root, rest).getAbsolutePath();
                } else if ("com.android.providers.downloads.documents".equals(authority)
                        && "raw".equals(kind)) {
                    path = rest;
                } else if ("com.android.providers.media.documents".equals(authority)
                        || ("com.android.providers.downloads.documents".equals(authority)
                                && "msf".equals(kind))) {
                    // The number the media store knows the file by.
                    path = dataOf(ContentUris.withAppendedId(
                            MediaStore.Files.getContentUri(MediaStore.VOLUME_EXTERNAL),
                            Long.parseLong(rest)));
                }
            } else if (MediaStore.AUTHORITY.equals(authority)) {
                path = dataOf(uri);
            }
            // (A file: an address that names a folder is not a song to be read where
            // it lies, and the app would take the folder for a music folder.)
            if (path != null && new File(path).isFile() && new File(path).canRead()) {
                return path;
            }
        } catch (RuntimeException error) {
            Log.w(TAG, "no path for a chosen file", error);
        }
        return pathBehind(uri);
    }

    /**
     * The file an address leads to that tells nothing by its form (a file manager's
     * own address for a song in the Music folder): what the opened file turns out to
     * be, where that is a file of shared storage the app can read. Read through its
     * address instead, such a song would be copied into the app, and be in the
     * library a second time. Null for everything else, which is then copied as before.
     */
    private String pathBehind(Uri uri) {
        if (!"content".equals(uri.getScheme())) {
            return null;
        }
        try (android.os.ParcelFileDescriptor file =
                getContentResolver().openFileDescriptor(uri, "r")) {
            if (file == null) {
                return null;
            }
            String path = android.system.Os.readlink("/proc/self/fd/" + file.getFd());
            boolean shared = path.startsWith("/storage/") && path.indexOf('\n') < 0
                    && path.indexOf('\r') < 0;
            return shared && new File(path).isFile() && new File(path).canRead() ? path : null;
        } catch (java.io.IOException | android.system.ErrnoException | RuntimeException error) {
            return null;
        }
    }

    /** Where the media store says a file is. */
    private String dataOf(Uri uri) {
        try (Cursor cursor = getContentResolver().query(
                uri, new String[] {MediaStore.MediaColumns.DATA}, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) {
                return cursor.getString(0);
            }
        }
        return null;
    }

    /**
     * Shows a folder of shared storage in the system's file manager. False if the
     * folder is not one it can show, or there is no file manager that takes it.
     */
    public boolean showFolder(String path) {
        String primary = Environment.getExternalStorageDirectory().getAbsolutePath();
        String document;
        if (path.equals(primary) || path.startsWith(primary + "/")) {
            document = "primary:" + path.substring(Math.min(path.length(), primary.length() + 1));
        } else if (path.startsWith("/storage/")) {
            String below = path.substring("/storage/".length());
            int slash = below.indexOf('/');
            document = slash < 0
                    ? below + ":"
                    : below.substring(0, slash) + ":" + below.substring(slash + 1);
        } else {
            return false;
        }
        Uri folder = DocumentsContract.buildDocumentUri(
                "com.android.externalstorage.documents", document);
        try {
            startActivity(new Intent(Intent.ACTION_VIEW)
                    .setDataAndType(folder, DocumentsContract.Document.MIME_TYPE_DIR)
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION));
            return true;
        } catch (RuntimeException error) {
            Log.w(TAG, "no file manager shows " + document, error);
            return false;
        }
    }

    /**
     * Copies files into the app's own storage and returns the paths of the copies, one
     * a line. Every file gets a name of its own (two files called the same do not
     * become one), and a copy that is there already, name and content, is used again.
     * The names of the files that could not be copied (one of a cloud drive without a
     * network, one the app was given no right to) are added to `leftOut`.
     */
    private String copyIn(List<Uri> from, boolean keep, List<String> leftOut) {
        StringBuilder paths = new StringBuilder();
        File once = new File(getCacheDir(), "picked/" + System.nanoTime());
        ContentResolver resolver = getContentResolver();
        for (Uri uri : from) {
            String name = nameOf(uri);
            // A playlist is read and done with, also among music.
            String lower = name.toLowerCase(Locale.ROOT);
            boolean music = !lower.endsWith(".m3u8") && !lower.endsWith(".m3u");
            File into = keep && music ? importedFolder() : once;
            if (!into.isDirectory() && !into.mkdirs()) {
                Log.w(TAG, "cannot make " + into);
            }
            File part = null;
            try {
                part = File.createTempFile("copy", ".part", into);
                try (InputStream in = resolver.openInputStream(uri);
                        OutputStream out = new FileOutputStream(part)) {
                    if (in == null) {
                        throw new IOException("nothing to read it from");
                    }
                    copy(in, out);
                }
                File kept = settle(part, into, name);
                part = null;
                paths.append(kept.getAbsolutePath()).append('\n');
            } catch (IOException | RuntimeException error) {
                Log.w(TAG, "cannot copy a chosen file", error);
                leftOut.add(name);
            } finally {
                if (part != null && part.exists() && !part.delete()) {
                    Log.w(TAG, "cannot remove " + part);
                }
            }
        }
        return paths.toString();
    }

    /**
     * Gives the copy `part` its place in `folder`: the name the file had, or that name
     * with a number where another file has it. A file of that name with the same
     * content is used instead, and the copy dropped. No file is ever written over.
     */
    private static synchronized File settle(File part, File folder, String name)
            throws IOException {
        int dot = name.lastIndexOf('.');
        String stem = dot > 0 ? name.substring(0, dot) : name;
        String ending = dot > 0 ? name.substring(dot) : "";
        for (int number = 1; number < 100000; number++) {
            File at = new File(folder, number == 1 ? name : stem + " (" + number + ")" + ending);
            // Made only if there is none of that name: the name is this copy's then.
            if (at.createNewFile()) {
                if (part.renameTo(at)) {
                    return at;
                }
                if (!at.delete()) {
                    Log.w(TAG, "cannot remove " + at);
                }
                throw new IOException("cannot move the copy to " + at);
            }
            if (sameContent(at, part)) {
                if (!part.delete()) {
                    Log.w(TAG, "cannot remove " + part);
                }
                return at;
            }
        }
        throw new IOException("no free name for " + name);
    }

    private static boolean sameContent(File one, File other) throws IOException {
        if (one.length() != other.length()) {
            return false;
        }
        try (InputStream a = new FileInputStream(one); InputStream b = new FileInputStream(other)) {
            byte[] left = new byte[1 << 16];
            byte[] right = new byte[1 << 16];
            while (true) {
                int read = fill(a, left);
                if (read != fill(b, right)) {
                    return false;
                }
                if (read == 0) {
                    return true;
                }
                for (int i = 0; i < read; i++) {
                    if (left[i] != right[i]) {
                        return false;
                    }
                }
            }
        }
    }

    /** Reads until `buffer` is full or the stream is at its end; how much was read. */
    private static int fill(InputStream in, byte[] buffer) throws IOException {
        int have = 0;
        while (have < buffer.length) {
            int read = in.read(buffer, have, buffer.length - have);
            if (read < 0) {
                break;
            }
            have += read;
        }
        return have;
    }

    /**
     * Copies {@code from} to the place the user chose; true once all of it is there
     * (the place has taken it whole, which closing the stream says). What was made of a
     * copy that failed is taken away again, where the place lets it be.
     */
    private boolean copyOut(File from, Uri to) {
        try (InputStream in = new FileInputStream(from); OutputStream out = openEmptied(to)) {
            if (out == null) {
                throw new IOException("the place gives no way to write to it");
            }
            copy(in, out);
            // Where the place took the file without emptying it (see openEmptied):
            // what the file there held beyond this one is cut off. Only a real file
            // can be cut; what is written to as a stream holds nothing of before.
            if (out instanceof FileOutputStream) {
                try {
                    java.nio.channels.FileChannel file = ((FileOutputStream) out).getChannel();
                    file.truncate(file.position());
                } catch (IOException | RuntimeException notCut) {
                    // (A pipe has no length to cut. A file that cannot be cut was
                    // emptied when it was opened, where the place knows how: the
                    // file that was written is not given up for this.)
                }
            }
        } catch (IOException | RuntimeException error) {
            Log.w(TAG, "cannot write the file where it was to be kept", error);
            try {
                DocumentsContract.deleteDocument(getContentResolver(), to);
            } catch (IOException | RuntimeException ignored) {
                // (Nothing more can be done: the user is told it was not written.)
            }
            return false;
        }
        return true;
    }

    /**
     * Opens the place the user chose to write a whole file to it. The user may have
     * chosen a file that is there already, and since Android 10 a file opened to be
     * written ("w") is not emptied first: a shorter file written over a longer one
     * kept the longer one's end. So it is opened to be emptied ("wt"); a place that
     * does not know that word is opened the old way.
     */
    private OutputStream openEmptied(Uri to) throws IOException {
        ContentResolver resolver = getContentResolver();
        try {
            return resolver.openOutputStream(to, "wt");
        } catch (java.io.FileNotFoundException | IllegalArgumentException
                | UnsupportedOperationException refused) {
            Log.w(TAG, "the place does not open to be emptied; opening it to be written", refused);
            return resolver.openOutputStream(to, "w");
        }
    }

    private static void copy(InputStream in, OutputStream out) throws IOException {
        byte[] buffer = new byte[1 << 16];
        int read;
        while ((read = in.read(buffer)) > 0) {
            out.write(buffer, 0, read);
        }
    }

    /** The name a file is shown under, without anything a path would make of it. */
    private String nameOf(Uri uri) {
        String name = null;
        if ("content".equals(uri.getScheme())) {
            try (Cursor cursor = getContentResolver().query(
                    uri, new String[] {OpenableColumns.DISPLAY_NAME}, null, null, null)) {
                if (cursor != null && cursor.moveToFirst()) {
                    name = cursor.getString(0);
                }
            } catch (RuntimeException error) {
                Log.w(TAG, "no name for a chosen file", error);
            }
        }
        if (name == null) {
            name = uri.getLastPathSegment();
        }
        if (name == null || name.isEmpty()) {
            name = "file";
        }
        // What a path would make of it, and what the list of paths would: the paths go
        // to the app one a line, so a line break in a name would make two of one (and
        // the second could name any place).
        name = name.replaceAll("[\\p{Cntrl}/\\\\]", "_").trim();
        // Short enough for a file name with a number added (255 bytes; a letter can be
        // three or four): cut, with its ending kept.
        if (name.length() > 70) {
            int dot = name.lastIndexOf('.');
            String ending = dot > 0 && name.length() - dot <= 10 ? name.substring(dot) : "";
            name = name.substring(0, cutBefore(name, 70 - ending.length())) + ending;
        }
        return name.isEmpty() || name.equals(".") || name.equals("..") ? "file" : name;
    }

    /**
     * Where to cut `text` so that at most `length` of it stays: at `length`, or one
     * before it where that would cut a letter in two (an emoji, a rare Chinese
     * character: two units in Java's strings, which make no letter apart).
     */
    static int cutBefore(CharSequence text, int length) {
        boolean inside = length > 0 && length < text.length()
                && Character.isHighSurrogate(text.charAt(length - 1))
                && Character.isLowSurrogate(text.charAt(length));
        return inside ? length - 1 : length;
    }

    /** A music file another app asked to have opened ("Open with"). */
    private void open(Intent intent) {
        if (intent == null || !Intent.ACTION_VIEW.equals(intent.getAction())
                || intent.getData() == null) {
            return;
        }
        Uri uri = intent.getData();
        if ("file".equals(uri.getScheme()) && uri.getPath() != null) {
            String path = uri.getPath();
            // Another app says what the path is. A folder is not opened with a music
            // player: the app would take it for a music folder the listener added.
            if (new File(path).isDirectory()) {
                Log.w(TAG, "asked to open a folder: not done");
                return;
            }
            if (path.indexOf('\n') < 0 && path.indexOf('\r') < 0) {
                Native.onOpen(path);
                return;
            }
            // (A path with a line break in it cannot be told in a list of lines, where
            // it would be several paths: the file is copied under a name without one,
            // like any file that is not told by a path.)
        }
        List<Uri> one = new ArrayList<>();
        one.add(uri);
        new Thread(() -> Native.onOpen(pathsOf(one, true)), "oneum-open").start();
    }
}
