package app.echoconnect

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/** Back after a restart or an update. */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(ctx: Context, intent: Intent) {
        if (Prefs.pairedOnce(ctx)) ConnectService.start(ctx)
    }
}
