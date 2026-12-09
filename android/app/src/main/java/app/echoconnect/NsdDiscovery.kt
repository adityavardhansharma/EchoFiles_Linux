package app.echoconnect

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo

/**
 * Zero-battery-drain mDNS/DNS-SD discovery (`_echoconnect._udp.`) using Android's
 * native `NsdManager`, eliminating the need for a 24/7 `WifiManager.MulticastLock`.
 */
object NsdDiscovery {
    const val SERVICE_TYPE = "_echoconnect._udp."
    @Volatile private var manager: NsdManager? = null
    @Volatile private var regListener: NsdManager.RegistrationListener? = null
    @Volatile private var discListener: NsdManager.DiscoveryListener? = null

    fun start(ctx: Context, deviceName: String, quicPort: Int, onPeer: (host: String, port: Int) -> Unit) {
        stop()
        val nsd = ctx.getSystemService(Context.NSD_SERVICE) as? NsdManager ?: return
        manager = nsd

        val info = NsdServiceInfo().apply {
            serviceName = "EchoConnect-$deviceName"
            serviceType = SERVICE_TYPE
            port = quicPort
        }
        val reg = object : NsdManager.RegistrationListener {
            override fun onServiceRegistered(serviceInfo: NsdServiceInfo) {}
            override fun onRegistrationFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {}
            override fun onServiceUnregistered(serviceInfo: NsdServiceInfo) {}
            override fun onUnregistrationFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {}
        }
        regListener = reg
        runCatching { nsd.registerService(info, NsdManager.PROTOCOL_DNS_SD, reg) }

        val disc = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(regType: String) {}
            override fun onServiceFound(service: NsdServiceInfo) {
                if (service.serviceType.contains("_echoconnect")) {
                    @Suppress("DEPRECATION")
                    runCatching {
                        nsd.resolveService(service, object : NsdManager.ResolveListener {
                            override fun onResolveFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {}
                            override fun onServiceResolved(serviceInfo: NsdServiceInfo) {
                                @Suppress("DEPRECATION")
                                val host = serviceInfo.host?.hostAddress ?: return
                                if (serviceInfo.port > 0) onPeer(host, serviceInfo.port)
                            }
                        })
                    }
                }
            }
            override fun onServiceLost(service: NsdServiceInfo) {}
            override fun onDiscoveryStopped(serviceType: String) {}
            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) { stop() }
            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) { stop() }
        }
        discListener = disc
        runCatching { nsd.discoverServices(SERVICE_TYPE, NsdManager.PROTOCOL_DNS_SD, disc) }
    }

    fun stop() {
        val nsd = manager ?: return
        regListener?.let { runCatching { nsd.unregisterService(it) } }
        discListener?.let { runCatching { nsd.stopServiceDiscovery(it) } }
        regListener = null
        discListener = null
        manager = null
    }
}
