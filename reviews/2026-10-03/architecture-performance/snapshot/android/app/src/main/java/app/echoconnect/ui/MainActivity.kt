package app.echoconnect.ui

import android.Manifest
import android.app.*
import android.content.*
import android.net.Uri
import android.os.*
import android.provider.Settings
import androidx.activity.enableEdgeToEdge
import androidx.activity.ComponentActivity
import androidx.activity.compose.*
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.*
import androidx.compose.foundation.layout.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.*
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import app.echoconnect.*
import app.echoconnect.clipboard.*
import app.echoconnect.share.Share
import app.echoconnect.ring.Ring
import app.echoconnect.bluetooth.BluetoothLink
import org.json.JSONObject

class MainActivity : ComponentActivity() {
    private val files = registerForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris -> Work.run { uris.forEach { Connect.sendUri(it, count = uris.size) } } }
    private val permissions = registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { BluetoothLink.start(this); app.echoconnect.calls.Calls.start(this); app.echoconnect.messages.Messages.start(this) }
    override fun onCreate(saved: Bundle?) {
        super.onCreate(saved)
        enableEdgeToEdge()
        ConnectService.start(this)
        setContent {
            val state by Connect.state.collectAsStateWithLifecycle()
            val dark = isSystemInDarkTheme()
            var revision by remember { mutableIntStateOf(0) }
            val prefs = getSharedPreferences("echoconnect", MODE_PRIVATE)
            DisposableEffect(Unit) {
                val listener = android.content.SharedPreferences.OnSharedPreferenceChangeListener { _, _ -> revision++ }
                prefs.registerOnSharedPreferenceChangeListener(listener)
                onDispose { prefs.unregisterOnSharedPreferenceChangeListener(listener) }
            }
            val theme = remember(revision, state.theme, dark) {
                val choice = Prefs.themeMode(this)
                when { choice == "laptop" && state.theme != null -> THEMES.getValue("echo") + state.theme!!; choice in THEMES -> THEMES.getValue(choice); else -> THEMES.getValue(if (dark) "echo" else "catppuccin-latte") }
            }
            EchoTheme(theme) { App(state, revision) }
        }
    }
    override fun onResume() { super.onResume(); Work.main.postDelayed({ ClipboardSync.send(this); ClipboardSync.resume(this) }, 250) }
    private fun settings(action: String, packageUri: Boolean = false) { runCatching { startActivity(Intent(action).apply { if (packageUri) data = Uri.parse("package:$packageName") }) } }

    @Composable private fun App(s: UiState, revision: Int) {
        var page by rememberSaveable { mutableStateOf(if (Prefs.pairedOnce(this)) "Home" else "Pair laptop") }
        var link by rememberSaveable { mutableStateOf("") }
        var forget by remember { mutableStateOf(false) }
        val tabs = listOf("Home", "Clipboard", "Transfers", "Settings")
        BackHandler(page !in tabs) { page = if (s.laptop != null) "Settings" else "Home" }
        Column(Modifier.fillMaxSize().background(token("bg")).safeDrawingPadding()) {
            Row(Modifier.fillMaxWidth().heightIn(min = 56.dp).padding(horizontal = 16.dp), verticalAlignment = Alignment.CenterVertically) {
                if (page !in tabs) Box(Modifier.size(48.dp).clickable { page = "Home" }, contentAlignment = Alignment.Center) { Glyph("arrow-left", "Back") }
                Txt(page, size = 20, bold = true)
            }
            Column(Modifier.weight(1f).verticalScroll(remember(page) { ScrollState(0) }).padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                s.error?.let { Group { Pill("Needs attention", "warning"); Txt(it); Action("Reconnect") { Connect.start(); Connect.announce() } } }
                when (page) {
                    "Home" -> {
                        LaptopDrawing()
                        Group {
                            Txt(s.laptop?.name ?: "Your laptop, on this phone", size = 20, bold = true)
                            Pill(if (s.laptop?.connected == true) "Connected" else if (s.laptop != null) "Not nearby" else "Not paired", if (s.laptop?.connected == true) "success" else "warning")
                            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) { if (s.laptop?.lan == true) Pill("Wi-Fi", "info"); if (s.laptop?.bluetooth == true) Pill("Bluetooth", "info") }
                            if (s.laptop == null) Action("Pair laptop", true) { page = "Pair laptop" }
                        }
                        s.call?.let { c -> Group { Txt(c.who.ifBlank { "Call in progress" }, bold = true); Txt(if (c.onLaptop) "On laptop" else "On this phone", true); Action("Use phone", icon = "call") { app.echoconnect.calls.Calls.usePhone(this@MainActivity) } } }
                        val connected = s.laptop?.connected == true
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            Box(Modifier.weight(1f)) { Action("Send files", enabled = s.laptop?.lan == true, icon = "upload") { files.launch(arrayOf("*/*")) } }
                            Box(Modifier.weight(1f)) { Action("Clipboard", enabled = connected, icon = "clipboard") { ClipboardSync.send(this@MainActivity) } }
                        }
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            Box(Modifier.weight(1f)) { Action("Open link", enabled = s.laptop?.lan == true, icon = "external") { link = ""; page = "Open on laptop" } }
                            Box(Modifier.weight(1f)) { Action("Lock laptop", enabled = s.laptop?.lan == true, icon = "lock") { Connect.send("echofiles.lock") } }
                        }
                        Label("Clipboard"); Clips(s.clips.take(2))
                        Label("Transfers"); Transfers(s.transfers.take(2))
                    }
                    "Open on laptop" -> {
                        Txt("Send a web address to your paired laptop.", true)
                        Field(link, "https://") { link = it }
                        Action("Open on laptop", true, s.laptop?.lan == true && Uri.parse(link).scheme in listOf("http", "https")) {
                            if (Connect.send("kdeconnect.share.request", JSONObject().put("url", link))) { link = ""; page = "Home" }
                        }
                    }
                    "Clipboard" -> {
                        Group {
                            val auto = Prefs.clipMode(this@MainActivity) == "auto"
                            val active = auto && ClipboardSync.automaticActive
                            Pill(if (!auto) "Tap to send" else if (active) "Automatic" else "Paused", if (active) "success" else "warning")
                            Txt(if (auto) "After a restart, allow Android's log-access request to resume. Automatic clipboard runs while connected and the screen is on." else "Send from here, the quick tile, a text selection or Share → EchoConnect.", true)
                            Action(if (auto) "Resume automatic" else "Make clipboard automatic", true) { page = "Automatic clipboard" }
                        }
                        Action("Send clipboard now", enabled = s.laptop?.connected == true) { ClipboardSync.send(this@MainActivity) }
                        Label("Last 24 hours"); Clips(s.clips.filter { System.currentTimeMillis() - it.at < 86_400_000 })
                        if (s.clips.isNotEmpty()) Action("Clear history") { Connect.clearClips() }
                    }
                    "Transfers" -> { Label("Files and photos"); Transfers(s.transfers) }
                    "Settings" -> {
                        Label("Laptop and links")
                        Group { Txt(s.laptop?.name ?: "No laptop paired", bold = true); Txt("Wi-Fi carries everything. Bluetooth carries calls and clipboard.", true); Action("Pair another laptop") { page = "Pair laptop" }; if (s.laptop != null) Action("Forget laptop") { forget = true } }
                        Label("Share with laptop")
                        Group {
                            listOf("clipboard" to "Clipboard", "notifications" to "Notifications", "sms" to "Text messages", "contacts" to "Contact names", "calls" to "Calls", "files" to "Files", "photos" to "Photos", "battery" to "Battery", "ring" to "Ring this phone", "capture" to "Camera and scanning", "media" to "Media controls", "signal" to "Mobile signal").forEach { (key, title) ->
                                Setting(title, if (Prefs.on(this@MainActivity, key)) "Shared when connected" else "Off", Prefs.on(this@MainActivity, key)) { on -> Prefs.set(this@MainActivity, key, on); Connect.send("echofiles.settings", JSONObject().put(key, on)); if (key == "clipboard" && !on) ClipboardSync.stopReader(); if (key == "files" && !on) Connect.stopSftp() }
                            }
                        }
                        Label("Receiving and extras")
                        Group {
                            Setting("Accept files automatically", "From your paired laptop", Prefs.autoAccept(this@MainActivity)) { Prefs.setAutoAccept(this@MainActivity, it) }
                            Setting("Camera-roll backup", "On unmetered Wi-Fi while charging", Prefs.on(this@MainActivity, "backup", false)) { Prefs.set(this@MainActivity, "backup", it); Connect.send("echofiles.settings", JSONObject().put("backup", it)) }
                            Setting("Do Not Disturb sync", "Match the laptop; needs Do Not Disturb access", Prefs.on(this@MainActivity, "dnd", false)) { Prefs.set(this@MainActivity, "dnd", it); Connect.send("echofiles.settings", JSONObject().put("dnd", it)); if (it) settings(Settings.ACTION_NOTIFICATION_POLICY_ACCESS_SETTINGS) }
                            Setting("Lock laptop when away", "Lock after this phone disconnects", Prefs.on(this@MainActivity, "autolock", false)) { Prefs.set(this@MainActivity, "autolock", it); Connect.send("echofiles.settings", JSONObject().put("autolock", it)) }
                        }
                        Label("Appearance")
                        Group { (mapOf("laptop" to "Match laptop", "phone" to "Follow phone") + THEME_NAMES).forEach { (key, title) -> Action((if (Prefs.themeMode(this@MainActivity) == key) "✓ " else "") + title) { Prefs.setThemeMode(this@MainActivity, key) } } }
                        Action("Notification apps") { page = "Notification apps" }
                        Action("Permissions and battery") { page = "Permissions" }
                        Label("About")
                        Txt("EchoConnect ${BuildConfig.VERSION_NAME}. Open source, GPL-3.0-or-later.", true)
                        Action("View source") { startActivity(Intent(Intent.ACTION_VIEW, Uri.parse("https://github.com/adityavardhansharma/EchoFiles_Linux"))) }
                    }
                    "Pair laptop" -> {
                        LaptopDrawing(); Txt("One look on two screens", size = 20, bold = true)
                        Txt("Open EchoFiles → Connect phone on your laptop. Keep both on the same Wi-Fi, then scan its code or choose its name below.", true)
                        Action("Scan laptop code", true, icon = "qr") { startActivity(Intent(this@MainActivity, ScanActivity::class.java)) }
                        Action("Search for laptop") { Connect.announce() }
                        s.laptops.filter { !it.paired }.forEach { laptop -> Group { Txt(laptop.name, bold = true); Action("Pair with ${laptop.name}") { Connect.pair(laptop.id) } } }
                        Field(link, "Laptop IP address") { link = it }
                        Action("Connect to address", enabled = link.isNotBlank()) { Connect.connect(link.trim()) }
                        if (s.laptop?.paired == true) Action("Choose permissions", true) { page = "Permissions" }
                    }
                    "Notification apps" -> {
                        Txt("Turn off apps whose notifications should stay on this phone.", true)
                        val apps = app.echoconnect.notifications.Notifications.listener?.activeNotifications.orEmpty().map { it.packageName }.distinct().filter { it != packageName }.sorted()
                        if (apps.isEmpty()) Txt("Apps appear here when they have a notification. Enable notification access first.", true)
                        apps.forEach { pkg ->
                            val name = runCatching { packageManager.getApplicationLabel(packageManager.getApplicationInfo(pkg, 0)).toString() }.getOrDefault(pkg)
                            Setting(name, pkg, pkg !in Prefs.mutedApps(this@MainActivity)) { on ->
                                val muted = Prefs.mutedApps(this@MainActivity).toMutableSet()
                                if (on) muted.remove(pkg) else muted.add(pkg)
                                Prefs.setMutedApps(this@MainActivity, muted)
                            }
                        }
                    }
                    "Permissions" -> {
                        Txt("Choose what crosses to your laptop. Android asks only when you enable a feature.", true)
                        Action("Allow notifications") { if (Build.VERSION.SDK_INT >= 33) permissions.launch(arrayOf(Manifest.permission.POST_NOTIFICATIONS)) }
                        Action("Share notifications and replies") { settings(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS) }
                        Action("Share text messages") { permissions.launch(arrayOf(Manifest.permission.READ_SMS, Manifest.permission.SEND_SMS, Manifest.permission.RECEIVE_SMS)) }
                        Action("Share contact names") { permissions.launch(arrayOf(Manifest.permission.READ_CONTACTS)) }
                        Action("Allow calls") { permissions.launch(arrayOf(Manifest.permission.READ_PHONE_STATE, Manifest.permission.READ_CALL_LOG, Manifest.permission.ANSWER_PHONE_CALLS)) }
                        Action("Allow nearby Bluetooth") { if (Build.VERSION.SDK_INT >= 31) permissions.launch(arrayOf(Manifest.permission.BLUETOOTH_CONNECT, Manifest.permission.BLUETOOTH_SCAN)) }
                        Action("Share files") { if (Build.VERSION.SDK_INT >= 30) settings(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, true) else permissions.launch(arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE)) }
                        Action("Share photos") { permissions.launch(if (Build.VERSION.SDK_INT >= 33) arrayOf(Manifest.permission.READ_MEDIA_IMAGES, Manifest.permission.READ_MEDIA_VIDEO) else arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE)) }
                        Action("Allow ring through Do Not Disturb") { settings(Settings.ACTION_NOTIFICATION_POLICY_ACCESS_SETTINGS) }
                        if (Build.VERSION.SDK_INT >= 34) Action("Show ring on lock screen") { settings(Settings.ACTION_MANAGE_APP_USE_FULL_SCREEN_INTENT, true) }
                        Action("Keep connected in background") { settings(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS) }
                        Group { Txt("On your Galaxy S24+", bold = true); Txt("Settings → Apps → EchoConnect → Battery → Unrestricted. Then Settings → Battery → Background usage limits → Never sleeping apps → add EchoConnect.", true) }
                        Action("Choose clipboard mode", true) { page = "Automatic clipboard" }
                    }
                    "Automatic clipboard" -> {
                        Txt("Make copies cross automatically", size = 20, bold = true)
                        Txt("EchoConnect reads only the line Android writes when its clipboard read is blocked. Other log lines are discarded. The code is open source.", true)
                        Group {
                            Txt("1. Turn on Developer options", bold = true); Txt("Settings → About phone → Software information → tap Build number 7 times.", true)
                            Txt("2. Pair wireless debugging", bold = true); Txt("In EchoFiles → Phone → Automatic clipboard, choose Set up with a QR code. On this phone: Developer options → Wireless debugging → Pair device with QR code. Scan the laptop’s code.", true)
                            Action("Open Developer options") { settings(Settings.ACTION_APPLICATION_DEVELOPMENT_SETTINGS) }
                            Txt("3. Allow Display over other apps", bold = true); Action("Allow display over other apps") { settings(Settings.ACTION_MANAGE_OVERLAY_PERMISSION, true) }
                            Txt("4. Turn Developer options off", bold = true); Txt("The granted permission stays. After each restart Android may ask you to allow log access again.", true)
                            val dev = Settings.Global.getInt(contentResolver, Settings.Global.DEVELOPMENT_SETTINGS_ENABLED, 0) != 0
                            Pill(if (!ClipboardSync.ready(this@MainActivity)) "Setup needed" else if (dev) "Turn Developer options off" else "Ready", if (ClipboardSync.ready(this@MainActivity) && !dev) "success" else "warning")
                            Action("Enable automatic clipboard", true, ClipboardSync.ready(this@MainActivity) && !dev) { Prefs.setClipMode(this@MainActivity, "auto"); ClipboardSync.resume(this@MainActivity); page = "Clipboard" }
                        }
                        Action("Use Tap to send instead") { Prefs.setClipMode(this@MainActivity, "manual"); ClipboardSync.stopReader(); page = "Home" }
                    }
                }
            }
            Row(Modifier.fillMaxWidth().background(token("bg-deep"))) {
                tabs.forEachIndexed { i, title -> Column(Modifier.weight(1f).heightIn(min = 64.dp).background(token(if (page == title) "bg" else "bg-deep")).clickable { page = title }, horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    Box(Modifier.fillMaxWidth().height(2.dp).background(if (page == title) token("accent") else token("bg-deep")))
                    Spacer(Modifier.height(4.dp)); Glyph(listOf("home", "clipboard", "download", "settings")[i], color = token(if (page == title) "accent-ink" else "ink-muted"), size = 22)
                    Txt(title, muted = page != title, size = 12)
                } }
            }
        }
        s.pair?.let { p -> androidx.compose.ui.window.Dialog(onDismissRequest = { Connect.rejectPair() }) {
            Column(Modifier.background(token("bg-raised")).border(2.dp, token("accent")).padding(20.dp), verticalArrangement = Arrangement.spacedBy(16.dp)) {
                Txt("Pair with ${p.name}", size = 17, bold = true); Txt("Check both screens show this code.", true); Txt(p.code.chunked(2).joinToString(" "), size = 28, bold = true)
                if (p.theyAsked) Action("Codes match — pair", true) { Connect.acceptPair(); page = "Permissions" } else Txt("Accept on your laptop.", true)
                Action("Cancel pairing") { Connect.rejectPair() }
            }
        } }
        if (forget) androidx.compose.ui.window.Dialog(onDismissRequest = { forget = false }) {
            Column(Modifier.background(token("bg-raised")).border(2.dp, token("danger")).padding(20.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Txt("Forget ${s.laptop?.name}?", bold = true); Txt("Pair again to reconnect.", true)
                Action("Forget laptop", true) { s.laptop?.id?.let(Connect::forget); forget = false }; Action("Keep laptop") { forget = false }
            }
        }
    }
    @Composable private fun Clips(clips: List<Clip>) {
        if (clips.isEmpty()) Txt("Your next copy will appear here.", true)
        clips.forEach { c -> Group { Txt(if (c.toLaptop) "To laptop" else "From laptop", true, 12); Txt(if (c.sensitive) "•••••• · Hidden" else if (c.image) "Image" else c.text); Txt(android.text.format.DateUtils.getRelativeTimeSpanString(c.at).toString(), true, 12) } }
    }
    @Composable private fun Transfers(transfers: List<Transfer>) {
        if (transfers.isEmpty()) Txt("Files you send and receive appear here.", true)
        var day = ""
        transfers.forEach { t ->
            val date = java.text.DateFormat.getDateInstance().format(java.util.Date(t.at))
            if (transfers.size > 2 && date != day) { Label(date); day = date }
            Group {
            Txt(t.name, bold = true); Txt("${if (t.upload) "To laptop" else "From laptop"} · ${android.text.format.Formatter.formatFileSize(this@MainActivity, t.size)}", true)
            if (Share.waiting().containsKey(t.id)) { Action("Receive file", true) { Share.receive(this@MainActivity, t.id) }; Action("Decline file") { Share.decline(t.id) } }
            else if (t.error != null) { Pill("Failed", "danger"); Txt(t.error, true) }
            else if (t.finished) { Pill("Complete"); t.uri?.let { uri -> Action("Open file") { runCatching { startActivity(Intent(Intent.ACTION_VIEW).setDataAndType(Uri.parse(uri), contentResolver.getType(Uri.parse(uri)) ?: "*/*").addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)) } } }
            else { androidx.compose.material3.LinearProgressIndicator(progress = { if (t.size > 0) (t.done.toFloat() / t.size).coerceIn(0f, 1f) else 0f }, modifier = Modifier.fillMaxWidth(), color = token("accent"), trackColor = token("line")); Txt("${android.text.format.Formatter.formatFileSize(this@MainActivity, t.done)} transferred", true) }
        } }
    }
}

class RingActivity : ComponentActivity() {
    override fun onCreate(saved: Bundle?) {
        super.onCreate(saved); setShowWhenLocked(true); setTurnScreenOn(true)
        setContent { EchoTheme(THEMES.getValue("echo")) { Column(Modifier.fillMaxSize().background(token("bg-deep")).safeDrawingPadding().padding(24.dp), verticalArrangement = Arrangement.Center, horizontalAlignment = Alignment.CenterHorizontally) {
            Glyph("phone-ring", "Ringing", token("accent"), 80); Spacer(Modifier.height(32.dp)); Txt("Here I am", size = 28, bold = true); Txt("Your laptop is ringing this phone", true); Spacer(Modifier.height(32.dp)); Action("Stop ringing", true) { Ring.stop(this@RingActivity); finish() }
        } } }
    }
}
class ProcessTextActivity : Activity() {
    override fun onCreate(saved: Bundle?) { super.onCreate(saved); val text = intent.getCharSequenceExtra(Intent.EXTRA_PROCESS_TEXT)?.toString(); if (!text.isNullOrBlank()) Connect.sendClipboard(text); finish() }
}
class ShareActivity : ComponentActivity() {
    override fun onCreate(saved: Bundle?) {
        super.onCreate(saved)
        setContent { val s by Connect.state.collectAsStateWithLifecycle(); EchoTheme(THEMES.getValue("echo")) { Column(Modifier.fillMaxSize().background(token("scrim")), verticalArrangement = Arrangement.Bottom) { Column(Modifier.fillMaxWidth().background(token("bg-raised")).border(2.dp, token("accent")).safeDrawingPadding().padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Txt("Send to ${s.laptop?.name ?: "laptop"}", size = 17, bold = true)
            Action("Send", true, s.laptop?.connected == true) { val text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString(); Work.run {
                if (!text.isNullOrBlank()) Connect.send("kdeconnect.share.request", JSONObject().put(if (text.startsWith("https://") || text.startsWith("http://")) "url" else "text", text))
                @Suppress("DEPRECATION") val uris: List<Uri> = if (intent.action == Intent.ACTION_SEND_MULTIPLE) intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM).orEmpty() else listOfNotNull(intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM))
                uris.forEach { Connect.sendUri(it, count = uris.size) }
            }; finish() }
            Action("Cancel") { finish() }
        } } } }
    }
}
