package com.waterkit.system

import android.app.ActivityManager
import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import android.os.PowerManager

/**
 * System queries for `waterkit-system`.
 *
 * Every method lets a platform failure throw, so the Rust side reports it as an
 * error; a value the device does not offer is `null` instead.
 */
object SystemHelper {
    /**
     * The active network as `[transport, handle]`: the transport is 0 none,
     * 1 Wi-Fi, 2 cellular, 3 Ethernet, 4 Bluetooth, 5 VPN, 6 other, and the
     * handle is `Network.getNetworkHandle()`, which Android assigns afresh to
     * every connection; it is 0 with no network. Both come from one
     * `Network`, so they describe the same connection.
     */
    @JvmStatic
    fun getConnectivity(context: Context): LongArray {
        val cm = checkNotNull(context.getSystemService(ConnectivityManager::class.java)) {
            "ConnectivityManager service is unavailable"
        }
        val none = longArrayOf(0, 0)
        val network = cm.activeNetwork ?: return none
        // The network can disconnect between the two calls.
        val caps = cm.getNetworkCapabilities(network) ?: return none
        val transport = when {
            caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> 1L
            caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> 2L
            caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> 3L
            caps.hasTransport(NetworkCapabilities.TRANSPORT_BLUETOOTH) -> 4L
            caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) -> 5L
            else -> 6L
        }
        return longArrayOf(transport, network.networkHandle)
    }

    /**
     * `PowerManager.getCurrentThermalStatus()`, or `null` before API level 29,
     * which has no thermal status.
     */
    @JvmStatic
    fun getThermalState(context: Context): Int? {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return null
        val pm = checkNotNull(context.getSystemService(PowerManager::class.java)) {
            "PowerManager service is unavailable"
        }
        return pm.currentThermalStatus
    }

    /** Used and total physical memory, in bytes. */
    class MemoryLoad(
        @JvmField val used: Long,
        @JvmField val total: Long,
    )

    @JvmStatic
    fun getMemoryLoad(context: Context): MemoryLoad {
        val am = checkNotNull(context.getSystemService(ActivityManager::class.java)) {
            "ActivityManager service is unavailable"
        }
        val memInfo = ActivityManager.MemoryInfo()
        am.getMemoryInfo(memInfo)
        return MemoryLoad(memInfo.totalMem - memInfo.availMem, memInfo.totalMem)
    }
}
