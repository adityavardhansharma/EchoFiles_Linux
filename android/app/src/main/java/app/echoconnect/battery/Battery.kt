package app.echoconnect.battery

import android.content.*
import android.os.BatteryManager
import app.echoconnect.*
import org.json.JSONObject

object Battery : Plugin {
    override val handles = setOf("kdeconnect.battery.request")
    private var receiver: BroadcastReceiver? = null
    @Volatile private var lastSent: Triple<String, Int, Boolean>? = null

    @Synchronized override fun start(ctx: Context) {
        if (receiver != null) return
        val r = object : BroadcastReceiver() {
            override fun onReceive(c: Context, i: Intent) {
                Connect.laptopId?.let { report(c, it, i, force = false) }
            }
        }
        receiver = r
        ctx.applicationContext.registerReceiver(r, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
    }

    @Synchronized override fun stop(ctx: Context) {
        receiver?.let { runCatching { ctx.applicationContext.unregisterReceiver(it) } }
        receiver = null
        lastSent = null
    }

    override fun onReady(ctx: Context, laptop: String) = report(ctx, laptop, null, force = true)
    override fun onPacket(ctx: Context, laptop: String, type: String, body: JSONObject) = report(ctx, laptop, null, force = true)

    private fun report(ctx: Context, id: String, intent: Intent?, force: Boolean) {
        if (!Prefs.on(ctx, "battery")) return
        val i = intent ?: ctx.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED)) ?: return
        val level = i.getIntExtra(BatteryManager.EXTRA_LEVEL, 0) * 100 / i.getIntExtra(BatteryManager.EXTRA_SCALE, 100).coerceAtLeast(1)
        val charging = i.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) != 0
        val current = Triple(id, level, charging)
        if (!force && lastSent == current) return
        if (Connect.send("kdeconnect.battery", JSONObject().put("currentCharge", level).put("isCharging", charging).put("thresholdEvent", if (level <= 15) 1 else 0), id)) {
            lastSent = current
        }
    }
}
