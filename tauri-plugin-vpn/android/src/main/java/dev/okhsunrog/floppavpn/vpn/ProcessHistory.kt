package dev.okhsunrog.floppavpn.vpn

import android.app.ActivityManager
import android.content.Context
import android.os.Build
import kotlin.concurrent.thread

/** Only OS exit codes are recorded. Descriptions, dumps and process names stay out of reports. */
internal object ProcessHistory {
    private external fun nativeExit(at: Long, vpn: Boolean, reason: Int, status: Int)

    external fun nativeServiceEvent(kind: Int)

    fun collect(context: Context) {
        if (Build.VERSION.SDK_INT < 30) return
        val app = context.applicationContext
        thread(name = "process-history", isDaemon = true) {
            runCatching {
                val prefs = app.getSharedPreferences("process-history", Context.MODE_PRIVATE)
                val manager = app.getSystemService(ActivityManager::class.java)
                val seen = prefs.getLong("last", 0L)
                var last = seen
                for (exit in manager.getHistoricalProcessExitReasons(app.packageName, 0, 32)) {
                    if (exit.timestamp <= seen) continue
                    val vpn =
                        when (exit.processName) {
                            app.packageName -> false
                            app.packageName + ":vpn" -> true
                            else -> continue
                        }
                    nativeExit(exit.timestamp, vpn, exit.reason, exit.status)
                    last = maxOf(last, exit.timestamp)
                }
                if (last > seen) prefs.edit().putLong("last", last).apply()
            }
        }
    }
}
