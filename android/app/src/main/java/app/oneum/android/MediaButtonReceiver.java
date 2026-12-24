package app.oneum.android;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.view.KeyEvent;

/**
 * Takes the media keys (the button of headphones, a car's) while the app has no media
 * session. The session goes with the playback service, which the system stops a while
 * after a pause; the keys of the app that played last then come here, and without
 * this they went nowhere: the listener had to open the app to play on.
 */
public final class MediaButtonReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context context, Intent intent) {
        if (!Intent.ACTION_MEDIA_BUTTON.equals(intent.getAction())) {
            return;
        }
        KeyEvent event = intent.getParcelableExtra(Intent.EXTRA_KEY_EVENT);
        if (event != null) {
            PlaybackService.keyWithoutSession(context, event);
        }
    }
}
