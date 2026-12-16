package app.echoconnect

import android.app.Notification
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.bluetooth.BluetoothAdapter
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import app.echoconnect.bluetooth.BluetoothLink
import app.echoconnect.clipboard.ClipboardReadActivity
import app.echoconnect.clipboard.ClipboardSync

/**
 * Keeps EchoConnect connected while the screen is off: the core's threads live here, it
 * re-announces when the phone joins a network, holds the multicast lock UDP discovery needs,
 * and shows the one quiet notification Android requires.
 */
class ConnectService : Service() {
    private var multicast: WifiManager.MulticastLock? = null
    private val main = Handler(Looper.getMainLooper())
    @Volatile private var destroyed = false
    private val releaseMulticast = Runnable {
        runCatching { multicast?.takeIf { it.isHeld }?.release() }
    }
    private val net = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            if (!destroyed) main.postDelayed({ announceBurst() }, 1500)
        }
    }
    private val btStateReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action != BluetoothAdapter.ACTION_STATE_CHANGED) return
            when (intent.getIntExtra(BluetoothAdapter.EXTRA_STATE, BluetoothAdapter.ERROR)) {
                BluetoothAdapter.STATE_ON -> lifecycleExec.execute {
                    if (!destroyed && Connect.running) BluetoothLink.start(applicationContext)
                }
                BluetoothAdapter.STATE_TURNING_OFF, BluetoothAdapter.STATE_OFF -> lifecycleExec.execute {
                    BluetoothLink.stop()
                }
            }
        }
    }
    @Volatile private var btReceiverRegistered = false
    private var transferTicking = false
    private val transferTick = object : Runnable {
        override fun run() {
            if (!destroyed && Connect.state.value.transfers.any { !it.finished }) {
                Connect.tickTransfers()
                main.postDelayed(this, 250)
            } else {
                transferTicking = false
            }
        }
    }

    private fun announceBurst() {
        if (destroyed) return
        val lock = multicast
        if (lock != null && !lock.isHeld) {
            runCatching { lock.acquire() }
        }
        main.removeCallbacks(releaseMulticast)
        Work.run { Connect.announce() }
        // Hold MulticastLock only for a short 5 s discovery window so Wi-Fi hardware multicast filtering stays active at idle.
        main.postDelayed(releaseMulticast, 5000)
    }

    private fun ensureTransferTick() {
        main.post {
            if (!destroyed && !transferTicking) {
                transferTicking = true
                transferTick.run()
            }
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        activeInstance = this
        startForeground(Notify.ID_SERVICE, notification(this), ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
        multicast = (applicationContext.getSystemService(WIFI_SERVICE) as WifiManager).createMulticastLock("echoconnect").apply {
            setReferenceCounted(false)
        }
        val cm = getSystemService(ConnectivityManager::class.java)
        cm.registerNetworkCallback(NetworkRequest.Builder().addTransportType(NetworkCapabilities.TRANSPORT_WIFI).build(), net)
        runCatching {
            val filter = IntentFilter(BluetoothAdapter.ACTION_STATE_CHANGED)
            if (Build.VERSION.SDK_INT >= 33) {
                registerReceiver(btStateReceiver, filter, Context.RECEIVER_NOT_EXPORTED)
            } else {
                registerReceiver(btStateReceiver, filter)
            }
            btReceiverRegistered = true
        }
        val appCtx = applicationContext
        lifecycleExec.execute {
            if (destroyed) return@execute
            Connect.start()
            if (destroyed) {
                Connect.stop()
                return@execute
            }
            BluetoothLink.start(appCtx)
            NsdDiscovery.start(appCtx, android.os.Build.MODEL ?: "Phone", Connect.port().toInt()) { host, port ->
                Work.run { Connect.connect(host, port) }
            }
            main.post {
                if (destroyed) return@post
                ClipboardSync.startWatching(appCtx)
                announceBurst()
                refresh(appCtx)
            }
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        refresh(this)
        return START_STICKY
    }

    override fun onDestroy() {
        destroyed = true
        activeInstance = null
        if (btReceiverRegistered) {
            runCatching { unregisterReceiver(btStateReceiver) }
            btReceiverRegistered = false
        }
        runCatching { getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(net) }
        main.removeCallbacksAndMessages(null)
        transferTicking = false
        runCatching { multicast?.takeIf { it.isHeld }?.release() }
        ClipboardSync.stopReader()
        lifecycleExec.execute {
            NsdDiscovery.stop()
            BluetoothLink.stop()
            Connect.stop()
        }
        super.onDestroy()
    }

    companion object {
        @Volatile private var activeInstance: ConnectService? = null
        private val lifecycleExec = java.util.concurrent.Executors.newSingleThreadExecutor { task ->
            Thread(task, "connect-lifecycle").apply { isDaemon = true }
        }

        fun start(ctx: Context) {
            runCatching { ctx.startForegroundService(Intent(ctx, ConnectService::class.java)) }
        }

        fun notifyTransferActive() {
            activeInstance?.ensureTransferTick()
        }

        fun triggerDiscovery() {
            activeInstance?.let { svc -> svc.main.post { svc.announceBurst() } }
        }

        fun refresh(ctx: Context) {
            val nm = ctx.getSystemService(NotificationManager::class.java)
            nm.notify(Notify.ID_SERVICE, notification(ctx))
            LinkWidget.updateIfChanged(ctx)
        }

        private fun notification(ctx: Context): Notification {
            val s = Connect.state.value
            val l = s.laptop?.takeIf { it.connected }
            val title = when {
                l != null -> "Connected to ${l.name}"
                s.laptops.any { it.paired } -> "Waiting for ${s.laptops.first { it.paired }.name}"
                else -> "Not paired yet"
            }
            val how = buildList {
                if (l?.lan == true) add("Wi-Fi")
                if (l?.bluetooth == true) add("Bluetooth")
                add(if (Prefs.clipMode(ctx) == "auto") "clipboard automatic" else "Tap to send clipboard")
            }.joinToString(" · ")
            val sendClip = PendingIntent.getActivity(ctx, 10, Intent(ctx, ClipboardReadActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK).putExtra("send", true), PendingIntent.FLAG_IMMUTABLE)
            val b = Notification.Builder(ctx, Notify.SERVICE)
                .setSmallIcon(R.drawable.ic_laptop)
                .setContentTitle(title)
                .setContentText(if (l != null) how else "Open EchoConnect to pair with EchoFiles")
                .setContentIntent(Notify.openApp(ctx))
                .setOngoing(true)
                .setShowWhen(false)
            if (l != null) {
                b.addAction(Notification.Action.Builder(null, "Clipboard ↑", sendClip).build())
                if (l.lan) b.addAction(Notification.Action.Builder(null, "Files ↑", Notify.pickFiles(ctx, 12)).build())
                if (l.echofiles && l.lan) b.addAction(Notification.Action.Builder(null, "Lock", Notify.action(ctx, NotificationActions.LOCK, 11)).build())
            }
            return b.build()
        }
    }
}
