package app.echoconnect.clipboard

import android.app.Activity
import android.content.*
import android.os.*
import android.provider.Settings
import android.service.quicksettings.TileService
import androidx.core.content.FileProvider
import app.echoconnect.*
import java.io.File
import org.json.JSONObject

object ClipboardSync : Plugin {
    override val handles = setOf("echofiles.clipboard.image", "echofiles.clipboard.image.inline")
    private var last = ""
    private var lastImage: String? = null
    @Volatile private var reader: java.lang.Process? = null
    @Volatile var automaticActive = false
        private set
    private var watching = false
    fun ready(ctx: Context) = Work.allowed(ctx, "android.permission.READ_LOGS") && Settings.canDrawOverlays(ctx)
    fun fromLaptop(ctx: Context, text: String, sensitive: Boolean) {
        if (!Prefs.on(ctx, "clipboard")) return
        Work.main.post {
            last = text
            val clip = ClipData.newPlainText("From laptop", text)
            clip.description.extras = PersistableBundle().apply { putBoolean("android.content.extra.IS_SENSITIVE", sensitive) }
            ctx.getSystemService(ClipboardManager::class.java).setPrimaryClip(clip)
            Connect.addClip(Clip(text, false, System.currentTimeMillis(), sensitive, Connect.state.value.laptop?.lan == false))
        }
    }
    fun send(ctx: Context) {
        if (!Prefs.on(ctx, "clipboard")) return
        val clip = ctx.getSystemService(ClipboardManager::class.java).primaryClip ?: return
        if (clip.itemCount == 0) return
        val sensitive = clip.description.extras?.getBoolean("android.content.extra.IS_SENSITIVE", false) == true
        val item = clip.getItemAt(0)
        if (clip.description.hasMimeType("image/*") && item.uri != null) {
            if (item.uri.toString() == lastImage) return
            Work.run {
                val bytes = ctx.contentResolver.openInputStream(item.uri)?.use { val out = java.io.ByteArrayOutputStream(); val buffer = ByteArray(8192); while (out.size() <= 16*1024*1024) { val n = it.read(buffer); if (n < 0) break; out.write(buffer, 0, n) }; out.toByteArray() } ?: return@run
                if (bytes.size > 16*1024*1024) return@run
                val body = JSONObject().put("sensitive", sensitive).put("mime", ctx.contentResolver.getType(item.uri)).put("filename", "clipboard-image")
                if (bytes.size <= 48*1024) Connect.send("echofiles.clipboard.image.inline", body.put("data", android.util.Base64.encodeToString(bytes, android.util.Base64.NO_WRAP)))
                else Connect.sendBytes("echofiles.clipboard.image", body, bytes)
            }
        } else {
            val text = item.coerceToText(ctx)?.toString() ?: return
            if (text.isNotBlank() && text != last && Connect.sendClipboard(text, sensitive)) last = text
        }
    }
    fun startWatching(ctx: Context) {
        if (watching) return
        watching = true
        ctx.getSystemService(ClipboardManager::class.java).addPrimaryClipChangedListener { send(ctx) }
        ctx.registerReceiver(object : BroadcastReceiver() {
            override fun onReceive(c: Context, i: Intent) {
                if (i.action == Intent.ACTION_SCREEN_OFF) stopReader() else resume(c)
            }
        }, IntentFilter().apply { addAction(Intent.ACTION_SCREEN_OFF); addAction(Intent.ACTION_SCREEN_ON) })
        resume(ctx)
    }
    fun resume(ctx: Context) {
        if (reader != null || Prefs.clipMode(ctx) != "auto" || !ready(ctx) || Connect.laptopId == null || !Prefs.on(ctx, "clipboard")) return
        if (!ctx.getSystemService(PowerManager::class.java).isInteractive) return
        Work.run {
            val p = ProcessBuilder("logcat", "-T", "1", "-v", "brief", "ClipboardService:I", "*:S").start()
            reader = p
            try {
                p.inputStream.bufferedReader().useLines { lines -> lines.forEach { line ->
                    if (line.contains(ctx.packageName) && line.contains("clipboard", true) && (line.contains("denying", true) || line.contains("denied", true))) {
                        automaticActive = true
                        Work.main.post { if (Connect.laptopId != null && Prefs.clipMode(ctx) == "auto") readWindow(ctx) }
                    }
                } }
            } finally { automaticActive = false; if (reader === p) reader = null; p.destroy() }
        }
    }
    fun stopReader() { reader?.destroy(); reader = null; automaticActive = false }
    fun readWindow(ctx: Context) { ctx.startActivity(Intent(ctx, ClipboardReadActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) }
    override fun onPacket(ctx: Context, laptop: String, type: String, body: JSONObject) {
        if (!Prefs.on(ctx, "clipboard") || type != "echofiles.clipboard.image.inline") return
        val data = body.optString("data")
        if (data.length > 65536) return
        val bytes = android.util.Base64.decode(data, android.util.Base64.DEFAULT)
        val file = File(File(ctx.cacheDir, "clipboard").apply { mkdirs() }, "image-${System.currentTimeMillis()}.png")
        file.writeBytes(bytes)
        onTransferDone(ctx, 0, file.path, null)
    }
    override fun onReady(ctx: Context, laptop: String) { Work.main.post { resume(ctx) } }
    override fun onIncoming(ctx: Context, laptop: String, transfer: Long, name: String, size: Long, type: String, body: JSONObject): Boolean {
        if (type != "echofiles.clipboard.image") return false
        if (!Prefs.on(ctx, "clipboard") || size !in 1..16_777_216) { Connect.rejectFile(transfer); return true }
        Connect.acceptFile(transfer, File(ctx.cacheDir, "clipboard"), this)
        return true
    }
    override fun onTransferDone(ctx: Context, transfer: Long, path: String?, error: String?) {
        if (path == null || error != null) return
        Work.main.post {
            val uri = FileProvider.getUriForFile(ctx, "${ctx.packageName}.files", File(path))
            lastImage = uri.toString()
            ctx.getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newUri(ctx.contentResolver, "Image from laptop", uri))
        }
    }
}

class ClipboardReadActivity : Activity() {
    override fun onCreate(state: Bundle?) { super.onCreate(state); window.setBackgroundDrawableResource(android.R.color.transparent) }
    override fun onWindowFocusChanged(focus: Boolean) {
        super.onWindowFocusChanged(focus)
        if (focus) Work.main.postDelayed({ ClipboardSync.send(this); finish() }, 150)
    }
}
class ClipboardTile : TileService() {
    @android.annotation.SuppressLint("StartActivityAndCollapseDeprecated") // PendingIntent overload exists only from API 34; older phones need Intent.
    override fun onClick() {
        super.onClick()
        val intent = Intent(this, ClipboardReadActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        if (Build.VERSION.SDK_INT >= 34) startActivityAndCollapse(android.app.PendingIntent.getActivity(this, 40, intent, android.app.PendingIntent.FLAG_IMMUTABLE))
        else @Suppress("DEPRECATION") startActivityAndCollapse(intent)
    }
}
