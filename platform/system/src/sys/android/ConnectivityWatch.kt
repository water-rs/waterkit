package com.waterkit.system

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import waterkit.build.NativeChannel

/**
 * Signals `channel` whenever the default network appears, disappears or
 * changes its capabilities, until [close]. The Rust side re-reads the state
 * through [SystemHelper.getConnectivity] on each signal.
 */
class ConnectivityWatch(context: Context, private val channel: NativeChannel) {
    private val manager = checkNotNull(context.getSystemService(ConnectivityManager::class.java)) {
        "ConnectivityManager service is unavailable"
    }

    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = channel.send("")

        override fun onLost(network: Network) = channel.send("")

        override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) =
            channel.send("")
    }

    init {
        manager.registerDefaultNetworkCallback(callback)
    }

    fun close() {
        manager.unregisterNetworkCallback(callback)
        channel.close()
    }
}
