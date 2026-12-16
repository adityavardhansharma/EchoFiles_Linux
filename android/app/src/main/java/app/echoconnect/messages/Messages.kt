package app.echoconnect.messages

import android.Manifest
import android.content.*
import android.database.ContentObserver
import android.net.Uri
import android.os.Bundle
import android.provider.Telephony
import android.telephony.SmsManager
import app.echoconnect.*
import org.json.JSONArray
import org.json.JSONObject

object Messages : Plugin {
    override val handles = setOf("kdeconnect.sms.request", "kdeconnect.sms.request_conversations", "kdeconnect.sms.request_conversation", "kdeconnect.sms.request_attachment")
    private var observer: ContentObserver? = null
    private var debounceSync: Runnable? = null

    override fun start(ctx: Context) {
        val appCtx = ctx.applicationContext
        Work.main.post {
            synchronized(this) {
                if (!Connect.running || !Prefs.on(appCtx, "sms") || !Work.allowed(appCtx, Manifest.permission.READ_SMS)) {
                    debounceSync?.let { Work.main.removeCallbacks(it) }
                    debounceSync = null
                    observer?.let { runCatching { appCtx.contentResolver.unregisterContentObserver(it) } }
                    observer = null
                    return@post
                }
                if (observer != null) return@post
                val obs = object : ContentObserver(Work.main) {
                    override fun onChange(self: Boolean) {
                        debounceSync?.let { Work.main.removeCallbacks(it) }
                        val r = Runnable { Connect.laptopId?.let { onReady(appCtx, it) } }
                        debounceSync = r
                        Work.main.postDelayed(r, 400)
                    }
                }
                if (runCatching { appCtx.contentResolver.registerContentObserver(Uri.parse("content://mms-sms"), true, obs) }.isSuccess) {
                    observer = obs
                }
            }
        }
    }
    override fun stop(ctx: Context) {
        val appCtx = ctx.applicationContext
        Work.main.post {
            synchronized(this) {
                debounceSync?.let { Work.main.removeCallbacks(it) }
                debounceSync = null
                observer?.let { runCatching { appCtx.contentResolver.unregisterContentObserver(it) } }
                observer = null
            }
        }
    }
    override fun onReady(ctx: Context, laptop: String) { if (Prefs.on(ctx, "sms") && Work.allowed(ctx, Manifest.permission.READ_SMS)) Work.run { list(ctx, laptop, null, 100) } }
    override fun onPacket(ctx: Context, laptop: String, type: String, body: JSONObject) {
        if (!Prefs.on(ctx, "sms")) return
        Work.run {
            when (type) {
                "kdeconnect.sms.request_conversations" -> if (Work.allowed(ctx, Manifest.permission.READ_SMS)) list(ctx, laptop, null, 100)
                "kdeconnect.sms.request_conversation" -> if (Work.allowed(ctx, Manifest.permission.READ_SMS)) list(ctx, laptop, body.optLong("threadID"), body.optInt("numberOfRequest", body.optInt("numberToRequest", 100)).coerceIn(1, 500))
                "kdeconnect.sms.request" -> if (Work.allowed(ctx, Manifest.permission.SEND_SMS)) {
                    val recipients = body.optJSONArray("addresses") ?: JSONArray().put(JSONObject().put("address", body.optString("phoneNumber")))
                    val text = body.optString("messageBody").take(10000)
                    if (text.isNotEmpty()) for (i in 0 until recipients.length().coerceAtMost(20)) {
                        val number = recipients.getJSONObject(i).optString("address")
                        if (number.isNotBlank()) {
                            val manager = ctx.getSystemService(SmsManager::class.java)
                            manager.sendMultipartTextMessage(number, null, manager.divideMessage(text), null, null)
                        }
                    }
                }
                "kdeconnect.sms.request_attachment" -> if (Work.allowed(ctx, Manifest.permission.READ_SMS)) {
                    val id = body.optString("partID", body.optString("uniqueIdentifier"))
                    require(id.matches(Regex("[0-9]+")))
                    Connect.sendUri(Uri.parse("content://mms/part/$id"), "kdeconnect.sms.attachment_file", body)
                }
            }
        }
    }
    private fun queryArgs(selection: String?, selArgs: Array<String>?, sort: String, limit: Int): Bundle = Bundle().apply {
        if (selection != null) putString(ContentResolver.QUERY_ARG_SQL_SELECTION, selection)
        if (selArgs != null) putStringArray(ContentResolver.QUERY_ARG_SQL_SELECTION_ARGS, selArgs)
        putString(ContentResolver.QUERY_ARG_SQL_SORT_ORDER, sort)
        putInt(ContentResolver.QUERY_ARG_LIMIT, limit)
    }

    private fun list(ctx: Context, laptop: String, thread: Long?, limit: Int) {
        val messages = JSONArray(); val seen = HashSet<Long>()
        val cols = arrayOf("_id", "thread_id", "address", "body", "date", "type", "read")
        val smsLimit = if (thread == null) (limit * 6).coerceAtMost(1200) else limit
        val smsArgs = queryArgs(if (thread != null) "thread_id=?" else null, thread?.let { arrayOf(it.toString()) }, "date DESC", smsLimit)
        ctx.contentResolver.query(Telephony.Sms.CONTENT_URI, cols, smsArgs, null)?.use { c ->
            while (c.moveToNext() && messages.length() < limit) {
                val tid = c.getLong(1)
                if (thread == null && !seen.add(tid)) continue
                messages.put(JSONObject().put("_id", c.getLong(0)).put("thread_id", tid).put("addresses", JSONArray().put(JSONObject().put("address", c.getString(2)))).put("body", c.getString(3)).put("date", c.getLong(4)).put("type", c.getInt(5)).put("read", c.getInt(6)).put("event", 1))
            }
        }
        // MMS uses seconds for dates and keeps media in the part provider.
        // Fetch headers first, then batch all parts in a single `mid IN (...)` query instead of N+1 queries.
        data class MmsRow(val id: Long, val tid: Long, val date: Long, val box: Int, val read: Int)
        val mmsRows = ArrayList<MmsRow>(limit.coerceAtMost(64))
        val mmsArgs = queryArgs(if (thread != null) "thread_id=?" else null, thread?.let { arrayOf(it.toString()) }, "date DESC", limit)
        ctx.contentResolver.query(Uri.parse("content://mms"), arrayOf("_id", "thread_id", "date", "msg_box", "read"), mmsArgs, null)?.use { c ->
            while (c.moveToNext() && mmsRows.size < limit) {
                mmsRows.add(MmsRow(c.getLong(0), c.getLong(1), c.getLong(2), c.getInt(3), c.getInt(4)))
            }
        }
        if (mmsRows.isNotEmpty()) {
            val partsByMid = HashMap<Long, Pair<StringBuilder, JSONArray>>(mmsRows.size)
            val idList = mmsRows.joinToString(",") { it.id.toString() }
            ctx.contentResolver.query(Uri.parse("content://mms/part"), arrayOf("mid", "_id", "ct", "text", "name"), "mid IN ($idList)", null, null)?.use { p ->
                while (p.moveToNext()) {
                    val mid = p.getLong(0)
                    val entry = partsByMid.getOrPut(mid) { StringBuilder() to JSONArray() }
                    val mime = p.getString(2).orEmpty()
                    if (mime == "text/plain") entry.first.append(p.getString(3).orEmpty())
                    else if (mime != "application/smil") entry.second.put(JSONObject().put("partID", p.getString(1)).put("uniqueIdentifier", p.getString(1)).put("mimeType", mime).put("filename", p.getString(4) ?: "attachment-${p.getLong(1)}"))
                }
            }
            for (row in mmsRows) {
                val addresses = JSONArray()
                ctx.contentResolver.query(Uri.parse("content://mms/${row.id}/addr"), arrayOf("address", "type"), null, null, null)?.use { a ->
                    while (a.moveToNext()) {
                        val address = a.getString(0)
                        if (address != "insert-address-token") addresses.put(JSONObject().put("address", address))
                    }
                }
                val (text, parts) = partsByMid[row.id] ?: (StringBuilder() to JSONArray())
                messages.put(JSONObject().put("_id", -row.id).put("thread_id", row.tid).put("addresses", addresses).put("body", text.toString()).put("date", row.date * 1000).put("type", if (row.box == 2) 2 else 1).put("read", row.read).put("event", 1).put("attachments", parts))
            }
        }
        Connect.send("kdeconnect.sms.messages", JSONObject().put("version", 2).put("messages", messages), laptop)
    }
}
class SmsReceiver : BroadcastReceiver() {
    override fun onReceive(ctx: Context, intent: Intent) {
        if (intent.action != android.provider.Telephony.Sms.Intents.SMS_RECEIVED_ACTION) return
        Connect.laptopId?.let { Messages.onReady(ctx, it) }
    }
}
