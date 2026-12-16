package app.echoconnect.bluetooth

import android.Manifest
import android.bluetooth.*
import android.content.Context
import android.os.Build
import android.os.ParcelFileDescriptor
import app.echoconnect.*
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import kotlin.concurrent.thread

/** RFCOMM bytes are bridged to an owned socket descriptor; Rust authenticates with TLS. */
object BluetoothLink {
    val UUID_SERVICE: UUID = UUID.fromString("d5f58a22-99f5-4c68-9e21-e1b168395832")
    private const val STREAM_BUFFER_BYTES = 64 * 1024
    @Volatile private var running = false
    @Volatile private var generation = 0L
    private var server: BluetoothServerSocket? = null
    private val sockets = ConcurrentHashMap.newKeySet<BluetoothSocket>()
    private val wakeSignal = Object()

    private fun permitted(ctx: Context) = Build.VERSION.SDK_INT < 31 || Work.allowed(ctx, Manifest.permission.BLUETOOTH_CONNECT)

    /** Wake the reconnect loop immediately when LAN drops or Bluetooth toggles on. */
    fun nudge() {
        synchronized(wakeSignal) { wakeSignal.notifyAll() }
    }

    private fun lanConnected(): Boolean =
        Connect.state.value.laptops.any { it.paired && it.connected && it.lan }

    @android.annotation.SuppressLint("MissingPermission") // permitted() checks BLUETOOTH_CONNECT before any adapter access.
    @Synchronized fun start(ctx: Context) {
        val appCtx = ctx.applicationContext
        if (running || !permitted(appCtx)) return
        val adapter = appCtx.getSystemService(BluetoothManager::class.java)?.adapter ?: return
        if (!adapter.isEnabled) return
        running = true
        val token = ++generation
        thread(name = "connect-bt-listen", isDaemon = true) {
            var listener: BluetoothServerSocket? = null
            try {
                listener = adapter.listenUsingRfcommWithServiceRecord("EchoConnect", UUID_SERVICE)
                synchronized(this) { if (generation != token) { listener.close(); return@thread }; server = listener }
                while (running && generation == token) listener.accept()?.let { bridge(it, false) }
            } catch (_: Exception) { } finally { runCatching { listener?.close() }; synchronized(this) { if (generation == token) running = false } }
        }
        thread(name = "connect-bt-reconnect", isDaemon = true) {
            var backoffMs = 15_000L
            while (running && generation == token) {
                val mac = Prefs.laptopBluetooth(appCtx)
                if (mac != null && sockets.isEmpty() && !lanConnected()) {
                    var ok = false
                    runCatching {
                        val socket = adapter.getRemoteDevice(mac).createRfcommSocketToServiceRecord(UUID_SERVICE)
                        sockets.add(socket)
                        try {
                            socket.connect()
                            ok = true
                            backoffMs = 15_000L
                            bridge(socket, true)
                        } catch (_: Exception) {
                            sockets.remove(socket)
                            runCatching { socket.close() }
                        }
                    }
                    if (!ok) {
                        backoffMs = (backoffMs * 2).coerceAtMost(300_000L)
                    }
                } else if (lanConnected()) {
                    backoffMs = 15_000L
                }
                val waitMs = if (lanConnected() || mac == null || sockets.isNotEmpty()) 0L else backoffMs
                synchronized(wakeSignal) {
                    if (running && generation == token) {
                        runCatching {
                            if (waitMs == 0L) wakeSignal.wait() else wakeSignal.wait(waitMs)
                        }
                    }
                }
            }
        }
    }
    private fun bridge(socket: BluetoothSocket, initiator: Boolean) {
        sockets.add(socket)
        val pair = try {
            ParcelFileDescriptor.createSocketPair()
        } catch (_: Exception) {
            sockets.remove(socket)
            runCatching { socket.close() }
            nudge()
            return
        }
        val dupFd = try {
            ParcelFileDescriptor.dup(pair[1].fileDescriptor)
        } catch (_: Exception) {
            sockets.remove(socket)
            runCatching { pair[0].close() }
            runCatching { pair[1].close() }
            runCatching { socket.close() }
            nudge()
            return
        }
        if (!Connect.adoptBluetooth(pair[0], initiator)) {
            sockets.remove(socket)
            runCatching { pair[0].close() }
            runCatching { pair[1].close() }
            runCatching { dupFd.close() }
            runCatching { socket.close() }
            nudge()
            return
        }
        val input = ParcelFileDescriptor.AutoCloseInputStream(pair[1])
        val output = ParcelFileDescriptor.AutoCloseOutputStream(dupFd)
        fun close() {
            sockets.remove(socket)
            runCatching { socket.close() }
            runCatching { input.close() }
            runCatching { output.close() }
            nudge()
        }
        thread(isDaemon = true) { try { socket.inputStream.copyTo(output, STREAM_BUFFER_BYTES) } catch (_: Exception) {} finally { close() } }
        thread(isDaemon = true) { try { input.copyTo(socket.outputStream, STREAM_BUFFER_BYTES) } catch (_: Exception) {} finally { close() } }
    }
    @Synchronized fun stop() {
        generation++
        running = false
        nudge()
        runCatching { server?.close() }
        sockets.forEach { runCatching { it.close() } }
        sockets.clear()
    }
}
