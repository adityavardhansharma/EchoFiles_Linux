package app.echoconnect.files

import android.content.ContentUris
import android.content.Context
import android.graphics.Bitmap
import android.media.ThumbnailUtils
import android.os.Build
import android.provider.MediaStore
import android.util.Size
import android.os.Environment
import android.os.FileObserver
import app.echoconnect.*
import org.json.JSONObject
import org.json.JSONArray
import java.io.ByteArrayOutputStream
import java.io.File

object Files : Plugin {
    override val handles = setOf("kdeconnect.sftp.request", "echofiles.files.list", "echofiles.files.read", "echofiles.files.write", "echofiles.files.thumb")
    fun allowed() = Build.VERSION.SDK_INT < 30 || Environment.isExternalStorageManager()
    @Suppress("DEPRECATION") private fun root() = Environment.getExternalStorageDirectory().canonicalFile
    private fun resolve(path: String): File {
        val base = root(); val target = File(base, path.removePrefix("/")).canonicalFile
        require(target == base || target.path.startsWith(base.path + "/")) { "Outside shared storage" }
        return target
    }
    private class MediaRow(val name: String, val relPath: String, val directory: Boolean, val size: Long, val modified: Long)
    private class Snapshot(val dir: File, val stamp: Long, val made: Long, val rows: List<MediaRow>)
    @Volatile private var snapshot: Snapshot? = null
    private val observers = java.util.concurrent.CopyOnWriteArrayList<FileObserver>()

    private val mediaStoreFolders = setOf("DCIM", "Pictures", "Movies", "Download")
    private val watchRelativeDirs = listOf(
        "DCIM/Camera",
        "DCIM/Screenshots",
        "DCIM",
        "Pictures/Screenshots",
        "Pictures",
        "Download/EchoConnect",
        "Download",
        "Movies",
    )

    /** Push FileObserver cache invalidations to the connected laptop so desktop FUSE can
     *  safely cache directory listings & attributes for 10–30 s without stale reads. */
    @Synchronized override fun start(ctx: Context) {
        stop(ctx)
        if (!Prefs.on(ctx, "files") || !allowed()) return
        val base = root()
        val mask = FileObserver.CREATE or FileObserver.DELETE or FileObserver.MOVED_FROM or FileObserver.MOVED_TO or FileObserver.CLOSE_WRITE
        for (relPrefix in watchRelativeDirs) {
            val dir = File(base, relPrefix)
            if (!dir.isDirectory) continue
            val obs = object : FileObserver(dir, mask) {
                override fun onEvent(event: Int, path: String?) {
                    snapshot = null
                    val laptop = Connect.laptopId ?: return
                    val fullRel = if (path.isNullOrEmpty()) relPrefix else "$relPrefix/$path"
                    Connect.send(
                        "echofiles.fs.invalidate",
                        JSONObject().put("path", fullRel).put("paths", JSONArray().put(fullRel)).put("event", event),
                        laptop,
                    )
                }
            }
            if (runCatching { obs.startWatching() }.isSuccess) {
                observers.add(obs)
            }
        }
    }

    @Synchronized override fun stop(ctx: Context) {
        for (obs in observers) {
            runCatching { obs.stopWatching() }
        }
        observers.clear()
    }

    override fun onReady(ctx: Context, laptop: String) {
        start(ctx)
    }

    /** Fast MediaStore direct query for Android media roots (bypasses MediaProvider FUSE
     *  stat IPCs for 10x–50x faster directory listing on DCIM/Pictures/Movies/Download),
     *  scoped to primary external storage and merged with on-disk files so dotfiles,
     *  `.nomedia` folders, and newly-written unindexed files are never hidden. */
    private fun mediaStoreListing(ctx: Context, dir: File): List<MediaRow>? {
        val base = root()
        val rel = dir.relativeTo(base).path.trim('/')
        val top = rel.substringBefore('/')
        if (top !in mediaStoreFolders) return null
        val prefix = if (rel.isEmpty()) "" else "$rel/"
        val raw = dir.listFiles() ?: return null
        val rows = ArrayList<MediaRow>(raw.size)
        val diskFiles = HashMap<String, File>(raw.size)
        for (f in raw) {
            if (java.nio.file.Files.isSymbolicLink(f.toPath()) && !runCatching { resolve(f.relativeTo(base).path) == f.absoluteFile }.getOrDefault(false)) {
                continue
            }
            if (f.isDirectory) {
                rows.add(MediaRow(f.name, "$prefix${f.name}", true, 0L, f.lastModified()))
            } else {
                diskFiles[f.name] = f
            }
        }
        val projection = arrayOf("_display_name", "_size", "date_modified")
        val selection = if (Build.VERSION.SDK_INT >= 30) {
            "relative_path = ? AND is_pending = 0 AND is_trashed = 0"
        } else {
            "relative_path = ? AND is_pending = 0"
        }
        val queried = runCatching {
            ctx.contentResolver.query(
                MediaStore.Files.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY),
                projection,
                selection,
                arrayOf(prefix),
                null,
            )?.use { c ->
                while (c.moveToNext()) {
                    val name = c.getString(0) ?: continue
                    if (diskFiles.remove(name) == null) continue
                    val size = c.getLong(1)
                    val mtimeMs = c.getLong(2) * 1000L
                    rows.add(MediaRow(name, "$prefix$name", false, size, mtimeMs))
                }
                true
            } ?: false
        }.getOrDefault(false)
        if (!queried) return null
        for ((name, f) in diskFiles) {
            rows.add(MediaRow(name, "$prefix$name", false, f.length(), f.lastModified()))
        }
        rows.sortBy { it.name }
        return rows
    }

    /** The sorted entries of [dir]. Later pages reuse the first page's snapshot while the
     *  folder is unchanged, rather than listing, checking and sorting it again per page. */
    private fun listing(ctx: Context, dir: File, fresh: Boolean): List<MediaRow> {
        val stamp = dir.lastModified()
        if (!fresh) snapshot?.takeIf { it.dir == dir && it.stamp == stamp && System.currentTimeMillis() - it.made < 60_000 }?.let { return it.rows }
        val base = root()
        val rows = mediaStoreListing(ctx, dir) ?: dir.listFiles().orEmpty().filter { f ->
            !java.nio.file.Files.isSymbolicLink(f.toPath()) || runCatching { resolve(f.relativeTo(base).path) == f.absoluteFile }.getOrDefault(false)
        }.sortedBy { it.name }.map { f ->
            MediaRow(f.name, f.relativeTo(base).path, f.isDirectory, f.length(), f.lastModified())
        }
        snapshot = Snapshot(dir, stamp, System.currentTimeMillis(), rows)
        return rows
    }

    override fun onPacket(ctx: Context, laptop: String, type: String, body: JSONObject) {
        if (!Prefs.on(ctx, "files") || !allowed()) {
            fail(laptop, type, body, "Turn on Files in EchoConnect and allow All files access on the phone.")
            return
        }
        Work.run {
            try { when (type) {
                "kdeconnect.sftp.request" -> Connect.startSftp(laptop, listOf(root().path), listOf("Internal storage"))
                "echofiles.files.list" -> {
                    val offset = body.optInt("offset").coerceAtLeast(0)
                    val files = listing(ctx, resolve(body.optString("path")), offset == 0)
                    val entries = JSONArray()
                    files.drop(offset).take(500).forEach { entries.put(JSONObject().put("name", it.name).put("path", it.relPath).put("directory", it.directory).put("size", it.size).put("modified", it.modified)) }
                    Connect.send("echofiles.files.list", JSONObject().put("requestId", body.optString("requestId")).put("path", body.optString("path")).put("entries", entries).put("next", if (offset + 500 < files.size) offset + 500 else -1), laptop)
                }
                "echofiles.files.read" -> {
                    if (Connect.sendFile(resolve(body.getString("path")), "echofiles.files.read", body, to = laptop) == null) {
                        fail(laptop, type, body, "Could not start file transfer.")
                    }
                }
                "echofiles.files.thumb" -> {
                    val file = resolve(body.getString("path"))
                    val bitmap = thumbnail(ctx, file)
                    val out = ByteArrayOutputStream(); bitmap.compress(Bitmap.CompressFormat.JPEG, 80, out); bitmap.recycle()
                    if (Connect.sendBytes("echofiles.files.thumb", JSONObject().put("requestId", body.optString("requestId")).put("path", body.getString("path")).put("filename", "thumb.jpg"), out.toByteArray(), to = laptop) == null) {
                        fail(laptop, type, body, "Could not send thumbnail.")
                    }
                }
            } } catch (error: Exception) {
                fail(laptop, type, body, error.message ?: "Could not read shared storage")
            }
        }
    }

    private val videoExtensions = setOf("mp4", "mov", "3gp", "mkv", "webm")

    /** A small picture of [file] for EchoFiles' grid: Android's own cached thumbnail when
     *  the media library knows the file (no decoding at all), else one made from the file. */
    private fun thumbnail(ctx: Context, file: File): Bitmap {
        val size = Size(256, 256)
        val id = runCatching {
            ctx.contentResolver.query(MediaStore.Files.getContentUri("external"), arrayOf("_id"), "_data = ?", arrayOf(file.path), null)
                ?.use { c -> if (c.moveToFirst()) c.getLong(0) else null }
        }.getOrNull()
        if (id != null) {
            runCatching { ctx.contentResolver.loadThumbnail(ContentUris.withAppendedId(MediaStore.Files.getContentUri("external"), id), size, null) }
                .getOrNull()?.let { return it }
        }
        return if (file.extension.lowercase() in videoExtensions) ThumbnailUtils.createVideoThumbnail(file, size, null)
        else ThumbnailUtils.createImageThumbnail(file, size, null)
    }

    /** Say why a request failed, in the reply EchoFiles waits for: the file server's answer
     *  (`kdeconnect.sftp` with `errorMessage`), or the request's own type with `error`. */
    private fun fail(laptop: String, type: String, body: JSONObject, message: String) {
        if (type == "kdeconnect.sftp.request") {
            Connect.send("kdeconnect.sftp", JSONObject().put("errorMessage", message), laptop)
        } else {
            Connect.send(type, JSONObject().put("requestId", body.optString("requestId")).put("error", message), laptop)
        }
    }
    override fun onIncoming(ctx: Context, laptop: String, transfer: Long, name: String, size: Long, type: String, body: JSONObject): Boolean {
        if (type != "echofiles.files.write") return false
        if (!Prefs.on(ctx, "files") || !allowed()) Connect.rejectFile(transfer)
        else runCatching { Connect.acceptFile(transfer, resolve(body.optString("directory"))) }.onFailure { Connect.rejectFile(transfer) }
        return true
    }
}
