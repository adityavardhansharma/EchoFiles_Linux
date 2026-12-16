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
    private val sessionGen = java.util.concurrent.atomic.AtomicLong(0)
    private val resolveLock = Any()
    private var manager: NsdManager? = null
    private var regListener: NsdManager.RegistrationListener? = null
    private var discListener: NsdManager.DiscoveryListener? = null
    @Volatile private var registeredName: String? = null
    private val resolveQueue = ArrayDeque<NsdServiceInfo>()
    private var resolving = false
    private var onPeerCallback: ((host: String, port: Int) -> Unit)? = null

    private fun enqueueResolve(nsd: NsdManager, session: Long, service: NsdServiceInfo) {
        val next = synchronized(resolveLock) {
            if (sessionGen.get() != session || manager !== nsd) return
            if (resolveQueue.size < 32) {
                resolveQueue.addLast(service)
            }
            if (resolving) return
            resolving = true
            resolveQueue.removeFirstOrNull() ?: run { resolving = false; return }
        }
        runResolve(nsd, session, next)
    }

    private fun advanceResolve(nsd: NsdManager, session: Long) {
        val next = synchronized(resolveLock) {
            if (sessionGen.get() != session || manager !== nsd) {
                return
            }
            resolveQueue.removeFirstOrNull() ?: run {
                resolving = false
                return
            }
        }
        runResolve(nsd, session, next)
    }

    @Suppress("DEPRECATION")
    private fun runResolve(nsd: NsdManager, session: Long, service: NsdServiceInfo) {
        val started = runCatching {
            nsd.resolveService(service, object : NsdManager.ResolveListener {
                override fun onResolveFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {
                    advanceResolve(nsd, session)
                }
                override fun onServiceResolved(serviceInfo: NsdServiceInfo) {
                    try {
                        val cb = synchronized(resolveLock) {
                            if (sessionGen.get() == session) onPeerCallback else null
                        } ?: return
                        val host = if (android.os.Build.VERSION.SDK_INT >= 34) {
                            serviceInfo.hostAddresses.firstOrNull { it is java.net.Inet4Address }?.hostAddress
                                ?: serviceInfo.hostAddresses.firstOrNull()?.hostAddress
                                ?: serviceInfo.host?.hostAddress
                        } else {
                            serviceInfo.host?.hostAddress
                        }
                        if (host != null && serviceInfo.port > 0) {
                            cb.invoke(host, serviceInfo.port)
                        }
                    } finally {
                        advanceResolve(nsd, session)
                    }
                }
            })
        }.isSuccess
        if (!started) {
            advanceResolve(nsd, session)
        }
    }

    fun start(ctx: Context, deviceName: String, quicPort: Int, onPeer: (host: String, port: Int) -> Unit) {
        stop()
        val nsd = ctx.getSystemService(Context.NSD_SERVICE) as? NsdManager ?: return
        val expectedName = "EchoConnect-$deviceName"
        val session = sessionGen.incrementAndGet()

        val disc = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(regType: String) {}
            override fun onServiceFound(service: NsdServiceInfo) {
                if (sessionGen.get() != session) return
                if (!service.serviceType.contains("_echoconnect")) return
                val own = registeredName
                if (service.serviceName == own || service.serviceName == expectedName || service.serviceName.startsWith("$expectedName (")) return
                enqueueResolve(nsd, session, service)
            }
            override fun onServiceLost(service: NsdServiceInfo) {}
            override fun onDiscoveryStopped(serviceType: String) {}
            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
                if (sessionGen.get() == session) stop()
            }
            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {
                if (sessionGen.get() == session) stop()
            }
        }

        fun beginDiscovery() {
            val active = synchronized(resolveLock) {
                if (sessionGen.get() != session || discListener != null) false else {
                    discListener = disc
                    true
                }
            }
            if (active) {
                runCatching { nsd.discoverServices(SERVICE_TYPE, NsdManager.PROTOCOL_DNS_SD, disc) }
            }
        }

        val info = NsdServiceInfo().apply {
            serviceName = expectedName
            serviceType = SERVICE_TYPE
            port = quicPort
        }
        val reg = object : NsdManager.RegistrationListener {
            override fun onServiceRegistered(serviceInfo: NsdServiceInfo) {
                if (sessionGen.get() != session) return
                registeredName = serviceInfo.serviceName
                beginDiscovery()
            }
            override fun onRegistrationFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {
                if (sessionGen.get() != session) return
                beginDiscovery()
            }
            override fun onServiceUnregistered(serviceInfo: NsdServiceInfo) {}
            override fun onUnregistrationFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {}
        }
        synchronized(resolveLock) {
            manager = nsd
            onPeerCallback = onPeer
            registeredName = expectedName
            regListener = reg
        }
        if (runCatching { nsd.registerService(info, NsdManager.PROTOCOL_DNS_SD, reg) }.isFailure) {
            beginDiscovery()
        }
    }

    fun stop() {
        val triple = synchronized(resolveLock) {
            sessionGen.incrementAndGet()
            val m = manager
            val r = regListener
            val d = discListener
            manager = null
            regListener = null
            discListener = null
            onPeerCallback = null
            registeredName = null
            resolving = false
            resolveQueue.clear()
            if (m != null) Triple(m, r, d) else null
        } ?: return
        val (nsd, reg, disc) = triple
        reg?.let { runCatching { nsd.unregisterService(it) } }
        disc?.let { runCatching { nsd.stopServiceDiscovery(it) } }
    }
}
