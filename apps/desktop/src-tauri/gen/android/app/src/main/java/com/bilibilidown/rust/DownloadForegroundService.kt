package com.bilibilidown.rust

import android.app.ForegroundServiceStartNotAllowedException
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.IBinder
import androidx.core.app.NotificationManagerCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import java.util.concurrent.atomic.AtomicBoolean

data class FgsSyncResult(
    val ok: Boolean,
    val foregroundActive: Boolean,
    val notificationEnabled: Boolean,
    val code: String = "",
    val message: String = ""
)

class DownloadForegroundService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        startPending.set(false)
        val shouldStopImmediately =
            intent == null || intent.action == ACTION_STOP || stopRequested.get()
        val state = if (intent != null) {
            readState(intent)
        } else {
            ProgressNotificationState(
                activeCount = 0,
                title = "BilibiliDown",
                stageLabel = "正在停止后台任务",
                progressPercent = 0,
                indeterminate = true,
                speedBytesPerSec = 0L
            )
        }

        // Always fulfill the startForegroundService() contract before stopping so rapid
        // start->cancel/complete sequences never trigger ForegroundServiceDidNotStartInTimeException.
        val started = runCatching {
            val notification =
                DownloadNotificationHelper.buildProgressNotification(this, state)
            ServiceCompat.startForeground(
                this,
                DownloadNotificationHelper.PROGRESS_NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC
            )
        }.isSuccess

        if (!started || shouldStopImmediately) {
            running.set(false)
            stopForegroundCompat()
            stopSelf(startId)
            return START_NOT_STICKY
        }

        running.set(true)
        return START_NOT_STICKY
    }

    override fun onTimeout(startId: Int, fgsType: Int) {
        running.set(false)
        stopForegroundCompat()
        DownloadNotificationHelper.postEventNotification(
            this,
            "fgs-timeout",
            "后台下载保活已暂停",
            "已达到系统单次后台同步时长限制，请打开应用继续查看下载进度。",
            isError = true
        )
        stopSelf(startId)
    }

    override fun onDestroy() {
        startPending.set(false)
        running.set(false)
        runCatching {
            NotificationManagerCompat.from(this)
                .cancel(DownloadNotificationHelper.PROGRESS_NOTIFICATION_ID)
        }
        super.onDestroy()
    }

    private fun stopForegroundCompat() {
        runCatching {
            ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        }
    }

    companion object {
        const val ACTION_UPDATE =
            "com.bilibilidown.rust.action.DOWNLOAD_FOREGROUND_UPDATE"
        const val ACTION_STOP =
            "com.bilibilidown.rust.action.DOWNLOAD_FOREGROUND_STOP"

        const val EXTRA_ACTIVE_COUNT = "activeCount"
        const val EXTRA_TITLE = "title"
        const val EXTRA_STAGE_LABEL = "stageLabel"
        const val EXTRA_PROGRESS_PERCENT = "progressPercent"
        const val EXTRA_INDETERMINATE = "indeterminate"
        const val EXTRA_SPEED_BYTES_PER_SEC = "speedBytesPerSec"

        val running = AtomicBoolean(false)
        private val startPending = AtomicBoolean(false)
        private val stopRequested = AtomicBoolean(false)

        fun startOrUpdate(
            context: Context,
            state: ProgressNotificationState
        ): FgsSyncResult {
            DownloadNotificationHelper.ensureChannels(context)
            val notificationEnabled =
                DownloadNotificationHelper.hasNotificationPermission(context)

            if (state.activeCount <= 0) {
                stop(context)
                return FgsSyncResult(
                    ok = true,
                    foregroundActive = false,
                    notificationEnabled = notificationEnabled
                )
            }

            stopRequested.set(false)
            if (running.get()) {
                runCatching {
                    NotificationManagerCompat.from(context).notify(
                        DownloadNotificationHelper.PROGRESS_NOTIFICATION_ID,
                        DownloadNotificationHelper.buildProgressNotification(context, state)
                    )
                }
                return FgsSyncResult(
                    ok = true,
                    foregroundActive = true,
                    notificationEnabled = notificationEnabled
                )
            }

            val intent = Intent(context, DownloadForegroundService::class.java).apply {
                action = ACTION_UPDATE
                putState(this, state)
            }
            startPending.set(true)
            return try {
                ContextCompat.startForegroundService(context, intent)
                FgsSyncResult(
                    ok = true,
                    foregroundActive = true,
                    notificationEnabled = notificationEnabled
                )
            } catch (e: ForegroundServiceStartNotAllowedException) {
                startPending.set(false)
                backgroundStartRestricted(context, state, notificationEnabled, e)
            } catch (e: SecurityException) {
                startPending.set(false)
                backgroundStartRestricted(context, state, notificationEnabled, e)
            } catch (e: IllegalStateException) {
                startPending.set(false)
                backgroundStartRestricted(context, state, notificationEnabled, e)
            }
        }

        fun stop(context: Context) {
            stopRequested.set(true)
            val wasRunning = running.getAndSet(false)
            val wasPendingStart = startPending.getAndSet(false)
            if (wasRunning) {
                runCatching {
                    context.stopService(
                        Intent(context, DownloadForegroundService::class.java)
                    )
                }
            } else if (!wasPendingStart) {
                // Not running and no pending start; cancel any degraded fallback notification.
            }
            runCatching {
                NotificationManagerCompat.from(context)
                    .cancel(DownloadNotificationHelper.PROGRESS_NOTIFICATION_ID)
            }
        }

        private fun backgroundStartRestricted(
            context: Context,
            state: ProgressNotificationState,
            notificationEnabled: Boolean,
            error: Exception
        ): FgsSyncResult {
            if (notificationEnabled) {
                runCatching {
                    NotificationManagerCompat.from(context).notify(
                        DownloadNotificationHelper.PROGRESS_NOTIFICATION_ID,
                        DownloadNotificationHelper.buildProgressNotification(context, state)
                    )
                }
            }
            return FgsSyncResult(
                ok = true,
                foregroundActive = false,
                notificationEnabled = notificationEnabled,
                code = "BACKGROUND_START_RESTRICTED",
                message = error.message ?: "系统限制后台启动前台服务"
            )
        }

        private fun putState(intent: Intent, state: ProgressNotificationState) {
            intent.putExtra(EXTRA_ACTIVE_COUNT, state.activeCount)
            intent.putExtra(EXTRA_TITLE, state.title)
            intent.putExtra(EXTRA_STAGE_LABEL, state.stageLabel)
            intent.putExtra(EXTRA_PROGRESS_PERCENT, state.progressPercent)
            intent.putExtra(EXTRA_INDETERMINATE, state.indeterminate)
            intent.putExtra(EXTRA_SPEED_BYTES_PER_SEC, state.speedBytesPerSec)
        }

        private fun readState(intent: Intent): ProgressNotificationState {
            return ProgressNotificationState(
                activeCount = intent.getIntExtra(EXTRA_ACTIVE_COUNT, 0),
                title = intent.getStringExtra(EXTRA_TITLE) ?: "",
                stageLabel = intent.getStringExtra(EXTRA_STAGE_LABEL) ?: "",
                progressPercent = intent.getIntExtra(EXTRA_PROGRESS_PERCENT, 0),
                indeterminate = intent.getBooleanExtra(EXTRA_INDETERMINATE, false),
                speedBytesPerSec = intent.getLongExtra(EXTRA_SPEED_BYTES_PER_SEC, 0L)
            )
        }
    }
}
