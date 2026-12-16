package app.echoconnect.contacts

import android.Manifest
import android.content.Context
import android.net.Uri
import android.provider.ContactsContract
import android.util.LruCache
import app.echoconnect.*
import org.json.JSONObject

object Contacts : Plugin {
    override val handles = setOf("kdeconnect.contacts.request_all_uids_timestamps", "kdeconnect.contacts.request_vcards_by_uid")
    private val nameCache = LruCache<String, String>(512)
    private val lastSentTimestamps = java.util.concurrent.ConcurrentHashMap<String, Map<String, Long>>()

    override fun onReady(ctx: Context, laptop: String) {
        lastSentTimestamps.remove(laptop)
    }

    override fun onPacket(ctx: Context, laptop: String, type: String, body: JSONObject) {
        if (!Prefs.on(ctx, "contacts") || !Work.allowed(ctx, Manifest.permission.READ_CONTACTS)) return
        Work.run {
            val out = JSONObject()
            if (type.endsWith("all_uids_timestamps")) {
                val prev = lastSentTimestamps[laptop]
                val current = HashMap<String, Long>()
                ctx.contentResolver.query(
                    ContactsContract.Contacts.CONTENT_URI,
                    arrayOf(ContactsContract.Contacts.LOOKUP_KEY, ContactsContract.Contacts.CONTACT_LAST_UPDATED_TIMESTAMP),
                    "${ContactsContract.Contacts.HAS_PHONE_NUMBER}=1",
                    null,
                    null,
                )?.use { c ->
                    while (c.moveToNext()) {
                        val key = c.getString(0) ?: continue
                        val ts = c.getLong(1)
                        current[key] = ts
                        if (prev == null || prev[key] != ts) {
                            out.put(key, ts)
                        }
                    }
                }
                if (Connect.send("kdeconnect.contacts.response_uids_timestamps", out, laptop)) {
                    lastSentTimestamps[laptop] = current
                }
            } else {
                val ids = body.optJSONArray("uids") ?: return@run
                val wanted = HashSet<String>(ids.length().coerceAtMost(200))
                for (i in 0 until ids.length().coerceAtMost(200)) {
                    wanted.add(ids.getString(i))
                }
                if (wanted.isEmpty()) return@run
                // Single batched Phone query replaces up to 200 sequential vCard ContentProvider IPC opens.
                val byLookup = HashMap<String, Pair<String, MutableList<String>>>(wanted.size)
                val placeholders = wanted.joinToString(",") { "?" }
                val args = wanted.toTypedArray()
                ctx.contentResolver.query(
                    ContactsContract.CommonDataKinds.Phone.CONTENT_URI,
                    arrayOf(
                        ContactsContract.CommonDataKinds.Phone.LOOKUP_KEY,
                        ContactsContract.CommonDataKinds.Phone.DISPLAY_NAME,
                        ContactsContract.CommonDataKinds.Phone.NUMBER,
                    ),
                    "${ContactsContract.CommonDataKinds.Phone.LOOKUP_KEY} IN ($placeholders)",
                    args,
                    null,
                )?.use { c ->
                    while (c.moveToNext()) {
                        val key = c.getString(0) ?: continue
                        val display = c.getString(1).orEmpty().replace("\r", "").replace("\n", " ")
                        val number = c.getString(2).orEmpty().trim()
                        if (number.isEmpty()) continue
                        val entry = byLookup.getOrPut(key) { display to ArrayList(2) }
                        entry.second.add(number)
                    }
                }
                for ((key, pair) in byLookup) {
                    val (display, numbers) = pair
                    val sb = StringBuilder(96)
                    sb.append("BEGIN:VCARD\nVERSION:2.1\nFN:").append(display).append('\n')
                    for (n in numbers) {
                        sb.append("TEL:").append(n).append('\n')
                    }
                    sb.append("END:VCARD\n")
                    out.put(key, sb.toString())
                }
                Connect.send("kdeconnect.contacts.response_vcards", out, laptop)
            }
        }
    }

    fun name(ctx: Context, number: String): String {
        nameCache.get(number)?.let { return it }
        return runCatching {
            if (!Prefs.on(ctx, "contacts") || !Work.allowed(ctx, Manifest.permission.READ_CONTACTS)) return number
            val found = ctx.contentResolver.query(
                Uri.withAppendedPath(ContactsContract.PhoneLookup.CONTENT_FILTER_URI, Uri.encode(number)),
                arrayOf("display_name"),
                null,
                null,
                null,
            )?.use { if (it.moveToFirst()) it.getString(0) else null } ?: number
            nameCache.put(number, found)
            found
        }.getOrDefault(number)
    }
}
