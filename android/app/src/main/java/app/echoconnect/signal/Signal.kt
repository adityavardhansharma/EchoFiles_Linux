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
    @Synchronized override fun start(ctx: Context) {
        val manager = ctx.getSystemService(TelephonyManager::class.java)
        if (!Prefs.on(ctx, "signal") || !Work.allowed(ctx, Manifest.permission.READ_PHONE_STATE)) {
            observer?.let { manager.listen(it, PhoneStateListener.LISTEN_NONE) }; observer = null; return
        }
        if (observer != null) return
        val appCtx = ctx.applicationContext
        observer = object : PhoneStateListener() {
            override fun onSignalStrengthsChanged(signal: SignalStrength) {
                strength = signal.level
                Connect.laptopId?.let { report(appCtx, it, force = false) }
            }
            override fun onServiceStateChanged(service: ServiceState) {
                Connect.laptopId?.let { report(appCtx, it, force = false) }
            }
        }.also { manager.listen(it, PhoneStateListener.LISTEN_SIGNAL_STRENGTHS or PhoneStateListener.LISTEN_SERVICE_STATE) }
    }
    override fun onReady(ctx: Context, laptop: String) { if (Prefs.on(ctx, "signal")) report(ctx, laptop, force = true) }
    private fun report(ctx: Context, laptop: String, force: Boolean) {
        if (!Prefs.on(ctx, "signal")) return
        val manager = ctx.getSystemService(TelephonyManager::class.java)
        val op = manager.networkOperatorName.ifBlank { "Mobile" }
        val current = Triple(laptop, op, strength)
        if (!force && lastSent == current) return
        lastSent = current
        Connect.send("kdeconnect.connectivity_report", JSONObject().put("signalStrengths", JSONObject().put("0", JSONObject().put("networkType", op).put("signalStrength", strength))), laptop)
    }
}
