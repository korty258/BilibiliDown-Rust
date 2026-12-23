package com.bilibilidown.rust

import android.Manifest
import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.provider.Settings
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import java.security.MessageDigest
import java.util.Locale

data class ProgressNotificationState(
    val activeCount: Int,
    val title: String,
    val stageLabel: String,
    val progressPercent: Int,
    val indeterminate: Boolean,
    val speedBytesPerSec: Long
)

object DownloadNotificationHelper {
    const val CHANNEL_PROGRESS = "download_progress"
    const val CHANNEL_EVENTS = "download_events"
    const val PROGRESS_NOTIFICATION_ID = 1001
    const val TIMEOUT_NOTIFICATION_ID = 1002
    const val EVENT_NOTIFICATION_ID_MIN = 2000
    const val EVENT_NOTIFICATION_ID_RANGE = 10000

    private const val CHANNEL_PROGRESS_NAME = "下载进度"
    private const val CHANNEL_EVENTS_NAME = "下载结果提醒"
    private const val PROGRESS_TITLE_MAX_CHARS = 48
    private const val PROGRESS_CONTENT_TITLE_MAX_CHARS = 24
    private const val DEFAULT_PROGRESS_TITLE = "BilibiliDown 正在下载"

    private const val UNIT_BYTES = 1024.0
    private const val UNIT_KIB = UNIT_BYTES * 1024.0
    private const val UNIT_MIB = UNIT_KIB * 1024.0
    private const val UNIT_GIB = UNIT_MIB * 1024.0

    fun ensureChannels(context: Context) {
        val manager = context.getSystemService(NotificationManager::class.java) ?: return
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return

        val progressChannel = NotificationChannel(
            CHANNEL_PROGRESS,
            CHANNEL_PROGRESS_NAME,
            NotificationManager.IMPORTANCE_LOW
        ).apply {
            setShowBadge(false)
            enableVibration(false)
            setSound(null, null)
        }
        val eventsChannel = NotificationChannel(
            CHANNEL_EVENTS,
            CHANNEL_EVENTS_NAME,
            NotificationManager.IMPORTANCE_DEFAULT
        )
        manager.createNotificationChannel(progressChannel)
        manager.createNotificationChannel(eventsChannel)
    }

    fun hasNotificationPermission(context: Context): Boolean {
        val notificationsEnabled = runCatching {
            NotificationManagerCompat.from(context).areNotificationsEnabled()
        }.getOrDefault(false)
        if (!notificationsEnabled) return false
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            return ContextCompat.checkSelfPermission(
                context,
                Manifest.permission.POST_NOTIFICATIONS
            ) == PackageManager.PERMISSION_GRANTED
        }
        return true
    }

    fun launchMainPendingIntent(context: Context): PendingIntent {
        val intent = Intent(context, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        return PendingIntent.getActivity(
            context,
            0,
            intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )
    }

    fun formatSpeed(bytesPerSec: Long): String {
        if (bytesPerSec <= 0L) return ""
        val bytes = bytesPerSec.toDouble()
        return when {
            bytes < UNIT_BYTES -> "${bytesPerSec} B/s"
            bytes < UNIT_KIB -> String.format(Locale.US, "%.1f KB/s", bytes / UNIT_BYTES)
            bytes < UNIT_MIB -> String.format(Locale.US, "%.1f MB/s", bytes / UNIT_KIB)
            else -> String.format(Locale.US, "%.1f GB/s", bytes / UNIT_MIB)
        }
    }

    fun formatProgressTitle(state: ProgressNotificationState): String {
        if (state.activeCount > 1) {
            return "正在下载 ${state.activeCount} 个任务"
        }
        return state.title.ifBlank { DEFAULT_PROGRESS_TITLE }.take(PROGRESS_TITLE_MAX_CHARS)
    }

    fun formatProgressContent(state: ProgressNotificationState): String {
        val parts = ArrayList<String>(4)
        if (state.activeCount > 1) {
            val primaryTitle = state.title.trim()
            if (primaryTitle.isNotEmpty()) {
                parts.add(primaryTitle.take(PROGRESS_CONTENT_TITLE_MAX_CHARS))
            }
        }
        val stageLabel = state.stageLabel.trim()
        if (stageLabel.isNotEmpty()) {
            parts.add(stageLabel)
        }
        if (!state.indeterminate) {
            parts.add("${state.progressPercent.coerceIn(0, 100)}%")
        }
        val speed = formatSpeed(state.speedBytesPerSec)
        if (speed.isNotEmpty()) {
            parts.add(speed)
        }
        return parts.joinToString(" · ")
    }

    fun stableEventNotificationId(eventId: String): Int {
        val digest = runCatching {
            MessageDigest.getInstance("SHA-256").digest(eventId.toByteArray(Charsets.UTF_8))
        }.getOrNull()
        val unsigned: Long = if (digest != null && digest.size >= 4) {
            ((digest[0].toLong() and 0xFFL) shl 24) or
                ((digest[1].toLong() and 0xFFL) shl 16) or
                ((digest[2].toLong() and 0xFFL) shl 8) or
                (digest[3].toLong() and 0xFFL)
        } else {
            eventId.hashCode().toLong() and 0xFFFFFFFFL
        }
        val offset = (unsigned % EVENT_NOTIFICATION_ID_RANGE.toLong()).toInt()
        return EVENT_NOTIFICATION_ID_MIN + offset
    }

    fun buildProgressNotification(
        context: Context,
        state: ProgressNotificationState
    ): Notification {
        val percent = state.progressPercent.coerceIn(0, 100)
        return NotificationCompat.Builder(context, CHANNEL_PROGRESS)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setSilent(true)
            .setCategory(NotificationCompat.CATEGORY_PROGRESS)
            .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
            .setContentTitle(formatProgressTitle(state))
            .setContentText(formatProgressContent(state))
            .setProgress(100, percent, state.indeterminate)
            .setContentIntent(launchMainPendingIntent(context))
            .build()
    }

    fun postEventNotification(
        context: Context,
        eventId: String,
        title: String,
        text: String,
        isError: Boolean
    ): Boolean {
        runCatching { ensureChannels(context) }
        if (!hasNotificationPermission(context)) return false
        return runCatching {
            val notification = NotificationCompat.Builder(context, CHANNEL_EVENTS)
                .setSmallIcon(
                    if (isError) {
                        android.R.drawable.stat_notify_error
                    } else {
                        android.R.drawable.stat_sys_download_done
                    }
                )
                .setAutoCancel(true)
                .setContentTitle(title)
                .setContentText(text)
                .setStyle(NotificationCompat.BigTextStyle().bigText(text))
                .setContentIntent(launchMainPendingIntent(context))
                .build()
            NotificationManagerCompat.from(context)
                .notify(stableEventNotificationId(eventId), notification)
        }.isSuccess
    }

    fun openNotificationSettings(activity: Activity): Boolean {
        return runCatching {
            val intent = Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).apply {
                putExtra(Settings.EXTRA_APP_PACKAGE, activity.packageName)
            }
            activity.startActivity(intent)
        }.isSuccess
    }
}
