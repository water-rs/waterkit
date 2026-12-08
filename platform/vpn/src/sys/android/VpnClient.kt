package waterkit.vpn

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.net.VpnService
import android.os.IBinder
import waterkit.build.NativeChannel

/**
 * The app's side of [WaterkitVpnService]: binds to it while the client
 * lives, so the service's status reaches `channel` as JSON, and starts or
 * stops the tunnel through intents.
 */
class VpnClient(private val context: Context, private val channel: NativeChannel) {
    private var local: WaterkitVpnService.Local? = null

    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            val service = binder as WaterkitVpnService.Local
            local = service
            service.listen(channel)
        }

        override fun onServiceDisconnected(name: ComponentName) {
            local = null
        }
    }

    init {
        context.bindService(
            Intent(context, WaterkitVpnService::class.java),
            connection,
            Context.BIND_AUTO_CREATE,
        )
    }

    /** The consent intent the app must launch first, or null once granted. */
    fun prepare(): Intent? = VpnService.prepare(context)

    fun start(profile: String, config: String, options: String, title: String?, body: String?) {
        context.startForegroundService(
            Intent(context, WaterkitVpnService::class.java)
                .setAction(WaterkitVpnService.ACTION_START)
                .putExtra(WaterkitVpnService.KEY_PROFILE, profile)
                .putExtra(WaterkitVpnService.KEY_CONFIG, config)
                .putExtra(WaterkitVpnService.KEY_OPTIONS, options)
                .putExtra(WaterkitVpnService.KEY_NOTICE_TITLE, title)
                .putExtra(WaterkitVpnService.KEY_NOTICE_BODY, body),
        )
    }

    fun stop() {
        context.startService(
            Intent(context, WaterkitVpnService::class.java)
                .setAction(WaterkitVpnService.ACTION_STOP),
        )
    }

    /** The traffic so far as JSON; zero before the service is bound. */
    fun traffic(): String = local?.traffic() ?: "{\"rx\":0,\"tx\":0}"

    fun close() {
        local?.unlisten(channel)
        context.unbindService(connection)
        channel.close()
    }
}
