package app.echoconnect.photos

import android.content.*
import android.graphics.Bitmap
import android.os.Bundle
import android.provider.MediaStore
import android.util.Size
import androidx.work.*
import app.echoconnect.*
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.util.concurrent.TimeUnit

object Photos : Plugin {
    fun fullAccess(ctx: Context): Boolean = if (android.os.Build.VERSION.SDK_INT >= 33)
        Work.allowed(ctx, android.Manifest.permission.READ_MEDIA_IMAGES) && Work.allowed(ctx, android.Manifest.permission.READ_MEDIA_VIDEO)
        else Work.allowed(ctx, android.Manifest.permission.READ_EXTERNAL_STORAGE)
    fun hasAccess(ctx: Context): Boolean = fullAccess(ctx) ||
        (android.os.Build.VERSION.SDK_INT >= 33 && (Work.allowed(ctx, android.Manifest.permission.READ_MEDIA_IMAGES) || Work.allowed(ctx, android.Manifest.permission.READ_MEDIA_VIDEO))) ||
        (android.os.Build.VERSION.SDK_INT >= 34 && Work.allowed(ctx, android.Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED))
    override val handles = setOf("echofiles.photos.request", "echofiles.photos.thumb.request", "echofiles.photos.read", "echofiles.backup.ack")
    private val pendingAck = java.util.concurrent.ConcurrentHashMap<String, CompletableDeferred<Boolean>>()
    fun expectAck(id: String): CompletableDeferred<Boolean> {
        val d = CompletableDeferred<Boolean>()
        pendingAck[id] = d
        return d
    }
    fun forgetAck(id: String) { pendingAck.remove(id)?.cancel() }

    override fun start(ctx: Context) {
        val constraints = Constraints.Builder().setRequiredNetworkType(NetworkType.UNMETERED).setRequiresCharging(true).build()
        WorkManager.getInstance(ctx).enqueueUniquePeriodicWork("camera-backup", ExistingPeriodicWorkPolicy.KEEP,
            PeriodicWorkRequestBuilder<BackupWorker>(15, TimeUnit.MINUTES).setConstraints(constraints).build())
    }
    override fun stop(ctx: Context) {
        val entries = pendingAck.keys.toList()
        for (k in entries) {
            pendingAck.remove(k)?.cancel()
        }
    }
    override fun onPacket(ctx: Context, laptop: String, type: String, body: JSONObject) {
        if (type == "echofiles.backup.ack") {
            val request = body.optString("requestId")
            pendingAck.remove(request)?.complete(body.optBoolean("saved"))
            return
        }
        if (!Prefs.on(ctx, "photos")) {
            Connect.send("echofiles.photos.error", JSONObject().put("requestId", body.optString("requestId")).put("id", body.optLong("id", -1)).put("message", "Enable Photos on your phone"), laptop)
            return
        }
        Work.run {
            try { if (type == "echofiles.photos.request") {
                val before = body.optLong("before", Long.MAX_VALUE)
                val beforeId = body.optLong("beforeId", Long.MAX_VALUE)
                val pageSize = body.optInt("limit", 100).coerceIn(1, 250)
                val entries = JSONArray()
                val args = Bundle().apply {
                    putString(ContentResolver.QUERY_ARG_SQL_SELECTION, "media_type IN (1,3) AND (date_added < ? OR (date_added = ? AND _id < ?))")
                    putStringArray(ContentResolver.QUERY_ARG_SQL_SELECTION_ARGS, arrayOf(before.toString(), before.toString(), beforeId.toString()))
                    putString(ContentResolver.QUERY_ARG_SQL_SORT_ORDER, "date_added DESC, _id DESC")
                    putInt(ContentResolver.QUERY_ARG_LIMIT, pageSize)
                }
                ctx.contentResolver.query(MediaStore.Files.getContentUri("external"), arrayOf("_id", "_display_name", "date_added", "_size", "relative_path", "media_type"), args, null)?.use { c ->
                    while (c.moveToNext() && entries.length() < pageSize) entries.put(JSONObject().put("id", c.getLong(0)).put("name", c.getString(1)).put("date", c.getLong(2)).put("size", c.getLong(3)).put("folder", c.getString(4)).put("video", c.getInt(5) == 3))
                }
                Connect.send("echofiles.photos", JSONObject().put("requestId", body.optString("requestId")).put("photos", entries).put("more", entries.length() == pageSize), laptop)
            } else {
                val uri = ContentUris.withAppendedId(MediaStore.Files.getContentUri("external"), body.getLong("id"))
                if (type.endsWith("thumb.request")) {
                    val bitmap = ctx.contentResolver.loadThumbnail(uri, Size(256, 256), null)
                    val out = ByteArrayOutputStream(16 * 1024)
                    try {
                        bitmap.compress(Bitmap.CompressFormat.JPEG, 78, out)
                    } finally {
                        bitmap.recycle()
                    }
                    val sent = Connect.sendBytes("echofiles.photos.thumb", JSONObject().put("id", body.getLong("id")).put("filename", "${body.getLong("id")}.jpg"), out.toByteArray(), to = laptop)
                    if (sent == null) {
                        Connect.send("echofiles.photos.error", JSONObject().put("requestId", body.optString("requestId")).put("id", body.optLong("id", -1)).put("message", "Could not send thumbnail"), laptop)
                    }
                } else {
                    val sent = Connect.sendUri(uri, "echofiles.photos.file", body, to = laptop)
                    if (sent == null) {
                        Connect.send("echofiles.photos.error", JSONObject().put("requestId", body.optString("requestId")).put("id", body.optLong("id", -1)).put("message", "Could not send photo"), laptop)
                    }
                }
            } } catch (e: Exception) {
                Connect.send("echofiles.photos.error", JSONObject().put("requestId", body.optString("requestId")).put("id", body.optLong("id", -1)).put("message", e.message ?: "Allow photo access on the phone"), laptop)
            }
        }
    }
}
class BackupWorker(ctx: Context, params: WorkerParameters) : CoroutineWorker(ctx, params) {
    override suspend fun doWork(): Result = coroutineScope {
        if (!Prefs.on(applicationContext, "backup", false) || !Prefs.on(applicationContext, "photos")) return@coroutineScope Result.success()
        // A chronological backup cursor must never skip items hidden by partial access.
        if (!Photos.fullAccess(applicationContext)) return@coroutineScope Result.retry()
        val laptop = Connect.state.value.laptop?.takeIf { it.lan }?.id ?: return@coroutineScope Result.retry()
        val ctx = applicationContext
        val (dateCursor, idCursor) = Prefs.backupCursor(ctx, laptop)
        val batch = mutableListOf<Pair<Long, Long>>()
        try {
            val args = Bundle().apply {
                putString(ContentResolver.QUERY_ARG_SQL_SELECTION, "media_type IN (1,3) AND (date_added > ? OR (date_added = ? AND _id > ?)) AND relative_path LIKE ?")
                putStringArray(ContentResolver.QUERY_ARG_SQL_SELECTION_ARGS, arrayOf(dateCursor.toString(), dateCursor.toString(), idCursor.toString(), "DCIM/%"))
                putString(ContentResolver.QUERY_ARG_SQL_SORT_ORDER, "date_added ASC, _id ASC")
                putInt(ContentResolver.QUERY_ARG_LIMIT, 50)
            }
            ctx.contentResolver.query(MediaStore.Files.getContentUri("external"), arrayOf("_id", "date_added"), args, null)?.use { c ->
                while (c.moveToNext() && batch.size < 50) {
                    batch.add(c.getLong(0) to c.getLong(1))
                }
            } ?: return@coroutineScope Result.retry()
            // 4x concurrent uploads with incremental ordered cursor advance so partial failures
            // never re-upload already-acknowledged leading items.
            val sem = Semaphore(4)
            val done = BooleanArray(batch.size)
            val cursorLock = Any()
            var nextCommit = 0
            var commitFailed = false
            val results = batch.mapIndexed { index, (id, date) ->
                async(Dispatchers.IO) {
                    sem.withPermit {
                        if (isStopped || !Prefs.on(ctx, "backup", false) || Connect.laptopId != laptop) return@withPermit false
                        val uri = ContentUris.withAppendedId(MediaStore.Files.getContentUri("external"), id)
                        // Skip permanently missing/unreadable MediaStore rows so a single deleted
                        // item at batch[0] cannot wedge cursor advancement and re-upload 49 photos forever.
                        val readable = runCatching {
                            ctx.contentResolver.openFileDescriptor(uri, "r")?.use { it.statSize >= 0 } ?: false
                        }.getOrDefault(false)
                        val ok = if (!readable) {
                            true
                        } else {
                            val request = java.util.UUID.randomUUID().toString()
                            val ack = Photos.expectAck(request)
                            try {
                                val body = JSONObject().put("photoId", id).put("date", date).put("requestId", request)
                                Connect.sendUri(uri, "echofiles.backup", body, to = laptop) ?: return@withPermit false
                                withTimeoutOrNull(120_000L) { ack.await() } == true
                            } finally { Photos.forgetAck(request) }
                        }
                        if (ok) {
                            synchronized(cursorLock) {
                                done[index] = true
                                while (!commitFailed && nextCommit < batch.size && done[nextCommit]) {
                                    val (bid, bdate) = batch[nextCommit]
                                    if (!Prefs.setBackupCursor(ctx, laptop, bdate, bid)) {
                                        commitFailed = true
                                        break
                                    }
                                    nextCommit++
                                }
                            }
                        }
                        ok
                    }
                }
            }.awaitAll()
            if (commitFailed || results.any { !it }) return@coroutineScope Result.retry()
            Result.success()
        } catch (_: Exception) { Result.retry() }
    }
}
