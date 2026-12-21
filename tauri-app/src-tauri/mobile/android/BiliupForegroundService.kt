package com.biliup.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.util.Log
import androidx.core.app.NotificationCompat

/**
 * Keeps the single-device biliup server alive in the background so live
 * recording and video downloading continue when the screen is off or the user
 * switches to another app.
 */
class BiliupForegroundService : Service() {

    private var wakeLock: PowerManager.WakeLock? = null

    override fun onCreate() {
        super.onCreate()
        ensureNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            releaseWakeLock()
            runCatching { stopForeground(STOP_FOREGROUND_REMOVE) }
            stopSelf(startId)
            return START_NOT_STICKY
        }

        val notification = buildNotification()
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                startForeground(
                    NOTIFICATION_ID,
                    notification,
                    ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC,
                )
            } else {
                startForeground(NOTIFICATION_ID, notification)
            }
        } catch (err: RuntimeException) {
            Log.e(TAG, "Failed to enter foreground state; stopping service cleanly", err)
            releaseWakeLock()
            stopSelf(startId)
            return START_NOT_STICKY
        }

        // Avoid holding a long CPU wake lock while idle on cold launch; only acquire
        // a bounded wake lock when explicitly requested by active background work.
        if (intent?.getBooleanExtra(EXTRA_HOLD_WAKE_LOCK, false) == true) {
            acquireWakeLock()
        } else {
            releaseWakeLock()
        }
        return START_NOT_STICKY
    }

    /**
     * Android 15+ (API 35+) enforces a 6-hour/24h budget for `dataSync`
     * foreground services and throws `RemoteServiceException` unless the
     * service stops itself inside `onTimeout`.
     */
    override fun onTimeout(startId: Int, fgsType: Int) {
        Log.w(TAG, "Foreground service timeout reached (type=$fgsType); stopping cleanly")
        releaseWakeLock()
        runCatching { stopForeground(STOP_FOREGROUND_REMOVE) }
        stopSelf(startId)
    }

    override fun onDestroy() {
        releaseWakeLock()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun ensureNotificationChannel() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as? NotificationManager ?: return
        if (manager.getNotificationChannel(CHANNEL_ID) != null) return
        val channel = NotificationChannel(
            CHANNEL_ID,
            CHANNEL_NAME,
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = "保持 biliup 本地录制与下载服务在后台持续运行"
            setShowBadge(false)
        }
        manager.createNotificationChannel(channel)
    }

    private fun buildNotification(): Notification {
        val launchIntent = packageManager.getLaunchIntentForPackage(packageName)
            ?.apply { flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP }
        val pendingIntent = launchIntent?.let {
            PendingIntent.getActivity(
                this,
                REQUEST_LAUNCH,
                it,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
        }

        val stopIntent = Intent(this, BiliupForegroundService::class.java).apply {
            action = ACTION_STOP
        }
        val stopPendingIntent = PendingIntent.getService(
            this,
            REQUEST_STOP,
            stopIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val builder = NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("biliup 本地服务运行中")
            .setContentText("biliup 本地服务运行中 · 直播录制 / 视频下载")
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .setCategory(NotificationCompat.CATEGORY_SERVICE)
            .addAction(
                android.R.drawable.ic_menu_close_clear_cancel,
                "停止后台保活",
                stopPendingIntent,
            )
        if (pendingIntent != null) {
            builder.setContentIntent(pendingIntent)
        }
        return builder.build()
    }

    private fun acquireWakeLock() {
        val powerManager = getSystemService(Context.POWER_SERVICE) as? PowerManager ?: return
        val lock = wakeLock ?: powerManager.newWakeLock(
            PowerManager.PARTIAL_WAKE_LOCK,
            "biliup:foreground-service",
        ).apply {
            setReferenceCounted(false)
            wakeLock = this
        }
        lock.acquire(WAKE_LOCK_TIMEOUT_MS)
    }

    private fun releaseWakeLock() {
        try {
            if (wakeLock?.isHeld == true) {
                wakeLock?.release()
            }
        } catch (_: RuntimeException) {
            // WakeLock may already have been released by the system.
        } finally {
            wakeLock = null
        }
    }

    companion object {
        private const val TAG = "BiliupFgService"
        const val CHANNEL_ID = "biliup_local_service"
        const val CHANNEL_NAME = "biliup 本地服务"
        const val NOTIFICATION_ID = 19159
        const val ACTION_STOP = "com.biliup.app.action.STOP_SERVICE"
        const val EXTRA_HOLD_WAKE_LOCK = "com.biliup.app.extra.HOLD_WAKE_LOCK"
        private const val REQUEST_LAUNCH = 0
        private const val REQUEST_STOP = 1
        private const val WAKE_LOCK_TIMEOUT_MS = 15L * 60L * 1000L // 15 minutes when explicitly requested

        fun start(context: Context, holdWakeLock: Boolean = false) {
            val intent = Intent(context, BiliupForegroundService::class.java).apply {
                putExtra(EXTRA_HOLD_WAKE_LOCK, holdWakeLock)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }

        fun stop(context: Context) {
            val intent = Intent(context, BiliupForegroundService::class.java).apply {
                action = ACTION_STOP
            }
            context.startService(intent)
        }
    }
}
