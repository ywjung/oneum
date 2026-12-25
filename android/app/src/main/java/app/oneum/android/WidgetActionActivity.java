package app.oneum.android;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;

/**
 * What a button of the home screen widget starts, and a button of a notification that
 * is not the playback service's own (see PlaybackService.action): an activity that
 * shows nothing. If the app is there, it is told (previous, play or pause, next) as
 * a media key tells it (the service that lets it play comes first, where it has ended
 * in a long pause: see PlaybackService.tell); if it is not, there is nothing
 * that could play, and the app is opened. (An activity, not a broadcast or a service:
 * only an activity may open another from behind the screen.)
 */
public final class WidgetActionActivity extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        String action = getIntent() == null ? null : getIntent().getAction();
        if (MainActivity.up) {
            if (PlaybackService.ACTION_PREVIOUS.equals(action)) {
                PlaybackService.tell(this, 5);
            } else if (PlaybackService.ACTION_TOGGLE.equals(action)) {
                PlaybackService.tell(this, 2);
            } else if (PlaybackService.ACTION_NEXT.equals(action)) {
                PlaybackService.tell(this, 4);
            }
        } else {
            startActivity(new Intent(this, MainActivity.class)
                    .setAction(Intent.ACTION_MAIN)
                    .addCategory(Intent.CATEGORY_LAUNCHER)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        }
        finish();
    }
}
