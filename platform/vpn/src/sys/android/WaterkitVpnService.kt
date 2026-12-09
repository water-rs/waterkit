package waterkit.vpn

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ProxyInfo
import android.net.VpnService
import android.os.Binder
import android.os.IBinder
import java.net.InetAddress
import waterkit.build.NativeChannel

/**
 * The tunnel host: Android starts it for the app (the START action) or by
 * itself for an always-on VPN (the `android.net.VpnService` action), and the
 * Rust host the app exports runs inside it through the native methods below.
 *
 * The last profile the app started is kept in the service's preferences so
 * a system start can run it again.
 */
class WaterkitVpnService : VpnService() {
    /** What the app binds to: status listeners and the traffic counters. */
    inner class Local : Binder() {
        fun listen(channel: NativeChannel) = synchronized(listeners) {
            listeners.add(channel)
            channel.send(status)
        }

        fun unlisten(channel: NativeChannel) = synchronized(listeners) {
            listeners.remove(channel)
        }

        fun traffic(): String = if (handle != 0L) nativeTraffic(handle) else "{\"rx\":0,\"tx\":0}"
    }

    private val local = Local()
    private val listeners = mutableListOf<NativeChannel>()
    private var status = "{\"Disconnected\":null}"
    private var handle = 0L

    override fun onBind(intent: Intent): IBinder? =
        if (intent.action == SERVICE_INTERFACE) super.onBind(intent) else local

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val preferences = getSharedPreferences(PREFERENCES, Context.MODE_PRIVATE)
        when (intent?.action) {
            ACTION_STOP -> {
                stopTunnel()
                return START_NOT_STICKY
            }
            ACTION_START -> preferences.edit()
                .putString(KEY_PROFILE, checkNotNull(intent.getStringExtra(KEY_PROFILE)))
                .putString(KEY_CONFIG, checkNotNull(intent.getStringExtra(KEY_CONFIG)))
                .putString(KEY_OPTIONS, checkNotNull(intent.getStringExtra(KEY_OPTIONS)))
                .putString(KEY_NOTICE_TITLE, intent.getStringExtra(KEY_NOTICE_TITLE))
                .putString(KEY_NOTICE_BODY, intent.getStringExtra(KEY_NOTICE_BODY))
                .apply()
        }
        val profile = preferences.getString(KEY_PROFILE, null)
        val config = preferences.getString(KEY_CONFIG, null)
        val options = preferences.getString(KEY_OPTIONS, null)
        if (profile == null || config == null || options == null) {
            // A system start before the app ever connected.
            stopSelf()
            return START_NOT_STICKY
        }
        startForeground(
            NOTIFICATION_ID,
            notice(
                preferences.getString(KEY_NOTICE_TITLE, null) ?: profile,
                preferences.getString(KEY_NOTICE_BODY, null),
            ),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_SYSTEM_EXEMPTED,
        )
        if (handle != 0L) nativeStop(handle)
        handle = nativeStart(profile, config, options)
        return START_STICKY
    }

    override fun onRevoke() {
        if (handle != 0L) nativeRevoke(handle)
    }

    override fun onDestroy() {
        stopTunnel()
        super.onDestroy()
    }

    private fun stopTunnel() {
        if (handle != 0L) {
            nativeStop(handle)
            handle = 0L
        }
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    private fun notice(title: String, body: String?): Notification {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL, title, NotificationManager.IMPORTANCE_LOW),
        )
        return Notification.Builder(this, CHANNEL)
            .setContentTitle(title)
            .setContentText(body)
            .setSmallIcon(applicationInfo.icon)
            .setOngoing(true)
            .build()
    }

    /** The Rust host's status, as JSON, forwarded to every listener. */
    fun publish(json: String) = synchronized(listeners) {
        status = json
        listeners.forEach { it.send(json) }
    }

    /**
     * Establishes the interface, returning its descriptor; the caller owns
     * it. Addresses and routes are `address/prefix` strings.
     */
    fun establish(
        session: String,
        addresses: Array<String>,
        routes: Array<String>,
        excluded: Array<String>,
        dns: Array<String>,
        search: Array<String>,
        mtu: Int,
        proxyHost: String?,
        proxyPort: Int,
        allowed: Array<String>,
        disallowed: Array<String>,
    ): Int {
        val builder = Builder().setSession(session)
        fun prefix(value: String, add: (InetAddress, Int) -> Unit) {
            val (address, length) = value.split('/')
            add(InetAddress.getByName(address), length.toInt())
        }
        addresses.forEach { prefix(it) { address, length -> builder.addAddress(address, length) } }
        routes.forEach { prefix(it) { address, length -> builder.addRoute(address, length) } }
        excluded.forEach {
            prefix(it) { address, length ->
                builder.excludeRoute(android.net.IpPrefix(address, length))
            }
        }
        dns.forEach { builder.addDnsServer(it) }
        search.forEach { builder.addSearchDomain(it) }
        if (mtu > 0) builder.setMtu(mtu)
        if (proxyHost != null) builder.setHttpProxy(ProxyInfo.buildDirectProxy(proxyHost, proxyPort))
        allowed.forEach { builder.addAllowedApplication(it) }
        disallowed.forEach { builder.addDisallowedApplication(it) }
        val descriptor = checkNotNull(builder.establish()) {
            "the app is no longer prepared as the VPN"
        }
        return descriptor.detachFd()
    }

    private external fun nativeStart(profile: String, config: String, options: String): Long
    private external fun nativeStop(handle: Long)
    private external fun nativeRevoke(handle: Long)
    private external fun nativeTraffic(handle: Long): String

    companion object {
        const val ACTION_START = "waterkit.vpn.START"
        const val ACTION_STOP = "waterkit.vpn.STOP"
        const val KEY_PROFILE = "profile"
        const val KEY_CONFIG = "config"
        const val KEY_OPTIONS = "options"
        const val KEY_NOTICE_TITLE = "notice-title"
        const val KEY_NOTICE_BODY = "notice-body"
        private const val PREFERENCES = "waterkit.vpn"
        private const val CHANNEL = "waterkit.vpn"
        /** Any id unique among the app's notifications; this one is the service's. */
        private const val NOTIFICATION_ID = 0x776b7670
    }
}
