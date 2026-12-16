package app.echoconnect.share

import android.app.PendingIntent
import android.content.*
import android.net.Uri
import android.os.Environment
import android.provider.MediaStore
import app.echoconnect.*
import org.json.JSONObject
import java.io.File

object Share : Plugin {
    private const val COPY_BUFFER_BYTES = 256 * 1024
    private val pending = java.util.concurrent.ConcurrentHashMap<Long, String>()
    private val directUris = java.util.concurrent.ConcurrentHashMap<Long, Pair<Uri, String>>()
    private val inFlight = java.util.concurrent.ConcurrentHashMap.newKeySet<Long>()

    override fun stop(ctx: Context) {
        pending.clear()
        inFlight.clear()
        val leftover = directUris.values.map { it.first }
        directUris.clear()
        if (leftover.isNotEmpty()) {
            val appCtx = ctx.applicationContext
            Work.run {
                for (uri in leftover) {
                    runCatching { appCtx.contentResolver.delete(uri, null, null) }
                }
            }
        }
    }

    override fun onIncoming(ctx: Context, laptop: String, transfer: Long, name: String, size: Long, type: String, body: JSONObject): Boolean {
        if (type != "kdeconnect.share.request") return false
        if (!Prefs.on(ctx, "files")) { Connect.rejectFile(transfer); return true }
        if (!Prefs.autoAccept(ctx)) {
            pending[transfer] = name
            Notify.info(ctx, transfer.toInt(), "Receive $name?", "Open EchoConnect to accept or decline this file.")
            Connect.noteTransfer(Transfer(transfer, name, size, false, error = "Waiting for your approval"))
        } else receive(ctx, transfer, name)
        return true
    }
    fun waiting() = pending.toMap()
    fun receive(ctx: Context, id: Long, knownName: String? = null) {
        if (!inFlight.add(id)) return
        val name = pending.remove(id) ?: knownName ?: "received-$id"
        // Zero-copy receive: open an IS_PENDING=1 MediaStore Downloads descriptor directly
        // so Rust streams bytes straight into Downloads without a cacheDir double-copy.
        val direct = runCatching {
            val values = ContentValues().apply {
                put(MediaStore.Downloads.DISPLAY_NAME, name)
                put(MediaStore.Downloads.RELATIVE_PATH, "Download/EchoConnect")
                put(MediaStore.Downloads.IS_PENDING, 1)
            }
            val uri = ctx.contentResolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values) ?: return@runCatching null
            val pfd = ctx.contentResolver.openFileDescriptor(uri, "w")
            if (pfd == null) {
                ctx.contentResolver.delete(uri, null, null)
                return@runCatching null
            }
            Triple(uri, pfd, name)
        }.getOrNull()
        if (direct != null) {
            val (uri, pfd, displayName) = direct
            directUris[id] = uri to displayName
            if (!Connect.acceptFileFd(id, pfd, displayName, this)) {
                inFlight.remove(id)
                directUris.remove(id)
                runCatching { pfd.close() }
                runCatching { ctx.contentResolver.delete(uri, null, null) }
                Connect.finishTransfer(id, "EchoConnect is not running")
            }
            return
        }
        if (!Connect.acceptFile(id, File(ctx.cacheDir, "received"), this)) {
            inFlight.remove(id)
            Connect.finishTransfer(id, "EchoConnect is not running")
        }
    }
    fun decline(id: Long) { pending.remove(id); inFlight.remove(id); Connect.rejectFile(id); Connect.finishTransfer(id, "Declined") }
    override fun onTransferDone(ctx: Context, transfer: Long, path: String?, error: String?) {
        inFlight.remove(transfer)
        val direct = directUris.remove(transfer)
        if (direct != null) {
            val (uri, name) = direct
            Work.run {
                if (error != null) {
                    runCatching { ctx.contentResolver.delete(uri, null, null) }
                    return@run
                }
                try {
                    ctx.contentResolver.update(uri, ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }, null, null)
                    Connect.finishTransfer(transfer, uri = uri.toString())
                    val open = PendingIntent.getActivity(ctx, transfer.toInt(), Intent(Intent.ACTION_VIEW).setDataAndType(uri, ctx.contentResolver.getType(uri) ?: "*/*").addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION), PendingIntent.FLAG_IMMUTABLE)
                    Notify.info(ctx, transfer.toInt(), "Received $name", "Saved to Downloads → EchoConnect", open)
                } catch (e: Exception) {
                    runCatching { ctx.contentResolver.delete(uri, null, null) }
                    Connect.finishTransfer(transfer, e.message ?: "Could not publish file")
                }
            }
            return
        }
        if (path == null || error != null) {
            if (path != null) Work.run { runCatching { File(path).delete() } }
            return
        }
        Connect.publishingTransfer(transfer)
        Work.run {
            val file = File(path)
            val values = ContentValues().apply {
                put(MediaStore.Downloads.DISPLAY_NAME, file.name)
                put(MediaStore.Downloads.RELATIVE_PATH, "Download/EchoConnect")
                put(MediaStore.Downloads.IS_PENDING, 1)
            }
            var uri: Uri? = null
            try {
                uri = ctx.contentResolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values) ?: error("Couldn't create Downloads entry")
                ctx.contentResolver.openOutputStream(uri)!!.use { out -> file.inputStream().use { it.copyTo(out, COPY_BUFFER_BYTES) } }
                ctx.contentResolver.update(uri, ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }, null, null)
                Connect.finishTransfer(transfer, uri = uri.toString())
                val open = PendingIntent.getActivity(ctx, transfer.toInt(), Intent(Intent.ACTION_VIEW).setDataAndType(uri, ctx.contentResolver.getType(uri) ?: "*/*").addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION), PendingIntent.FLAG_IMMUTABLE)
                Notify.info(ctx, transfer.toInt(), "Received ${file.name}", "Saved to Downloads → EchoConnect", open)
            } catch (e: Exception) {
                uri?.let { runCatching { ctx.contentResolver.delete(it, null, null) } }
                Connect.finishTransfer(transfer, e.message ?: "Could not save file")
            } finally {
                runCatching { file.delete() }
            }
        }
    }
    fun textFromLaptop(ctx: Context, text: String) = app.echoconnect.clipboard.ClipboardSync.fromLaptop(ctx, text, false)
    fun urlFromLaptop(ctx: Context, url: String) {
        val uri = Uri.parse(url)
        if (uri.scheme !in listOf("https", "http")) return
        val tap = PendingIntent.getActivity(ctx, 44, Intent(Intent.ACTION_VIEW, uri), PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        Notify.info(ctx, Notify.ID_TEXT, "Open link from laptop", url, tap)
    }
}
