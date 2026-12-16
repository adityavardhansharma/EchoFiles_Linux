package app.echoconnect.signal

import android.Manifest
import android.content.Context
import android.telephony.*
import app.echoconnect.*
import org.json.JSONObject

object Signal : Plugin {
    private var observer: PhoneStateListener? = null
    @Volatile private var strength = 0
    @Volatile private var lastSent: Triple<String, String, Int>? = null

    @Suppress("DEPRECATION")
    override fun start(ctx: Context) {
        val appCtx = ctx.applicationContext
        Work.main.post {
            synchronized(this) {
                val manager = appCtx.getSystemService(TelephonyManager::class.java) ?: return@post
                if (!Connect.running || !Prefs.on(appCtx, "signal") || !Work.allowed(appCtx, Manifest.permission.READ_PHONE_STATE)) {
                    observer?.let { runCatching { manager.listen(it, PhoneStateListener.LISTEN_NONE) } }
                    observer = null
                    return@post
                }
                if (observer != null) return@post
                val listener = object : PhoneStateListener() {
                    override fun onSignalStrengthsChanged(signal: SignalStrength) {
                        strength = signal.level
                        Connect.laptopId?.let { report(appCtx, it, force = false) }
                    }
                    override fun onServiceStateChanged(service: ServiceState) {
                        Connect.laptopId?.let { report(appCtx, it, force = false) }
                    }
                }
                if (runCatching { manager.listen(listener, PhoneStateListener.LISTEN_SIGNAL_STRENGTHS or PhoneStateListener.LISTEN_SERVICE_STATE) }.isSuccess) {
                    observer = listener
                }
            }
        }
    }
    @Suppress("DEPRECATION")
    override fun stop(ctx: Context) {
        val appCtx = ctx.applicationContext
        lastSent = null
        Work.main.post {
            synchronized(this) {
                val manager = appCtx.getSystemService(TelephonyManager::class.java) ?: return@post
                observer?.let { runCatching { manager.listen(it, PhoneStateListener.LISTEN_NONE) } }
                observer = null
            }
        }
    }
    override fun onReady(ctx: Context, laptop: String) {
        start(ctx)
        if (Prefs.on(ctx, "signal")) report(ctx, laptop, force = true)
    }
    private fun report(ctx: Context, laptop: String, force: Boolean) {
        if (!Prefs.on(ctx, "signal")) return
        val manager = ctx.getSystemService(TelephonyManager::class.java) ?: return
        val op = manager.networkOperatorName.ifBlank { "Mobile" }
        val current = Triple(laptop, op, strength)
        if (!force && lastSent == current) return
        if (Connect.send("kdeconnect.connectivity_report", JSONObject().put("signalStrengths", JSONObject().put("0", JSONObject().put("networkType", op).put("signalStrength", strength))), laptop)) {
            lastSent = current
        }
    }
}
