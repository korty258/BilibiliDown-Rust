package com.bilibilidown.rust

import android.app.Notification
import android.app.NotificationManager
import android.content.Context
import android.os.SystemClock
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class DownloadNotificationTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val context: Context = instrumentation.targetContext

    private fun waitUntil(timeoutMs: Long, condition: () -> Boolean): Boolean {
        val deadline = SystemClock.uptimeMillis() + timeoutMs
        while (SystemClock.uptimeMillis() < deadline) {
            if (condition()) return true
            SystemClock.sleep(50L)
        }
        return condition()
    }

    @Test
    fun ensureChannelsRegistersProgressAndEventChannels() {
        DownloadNotificationHelper.ensureChannels(context)
        DownloadNotificationHelper.ensureChannels(context)

        val manager = context.getSystemService(NotificationManager::class.java)
        assertNotNull(manager)
        val progress = manager.getNotificationChannel(
            DownloadNotificationHelper.CHANNEL_PROGRESS
        )
        assertNotNull(progress)
        assertEquals(NotificationManager.IMPORTANCE_LOW, progress.importance)
        assertFalse(progress.canShowBadge())
        assertFalse(progress.shouldVibrate())

        val events = manager.getNotificationChannel(
            DownloadNotificationHelper.CHANNEL_EVENTS
        )
        assertNotNull(events)
        assertEquals(NotificationManager.IMPORTANCE_DEFAULT, events.importance)
    }

    @Test
    fun buildProgressNotificationProducesOngoingProgressNotification() {
        val state = ProgressNotificationState(
            activeCount = 1,
            title = "测试视频",
            stageLabel = "下载中",
            progressPercent = 48,
            indeterminate = false,
            speedBytesPerSec = 1024L * 1024L
        )
        val notification =
            DownloadNotificationHelper.buildProgressNotification(context, state)
        assertTrue(notification.flags and Notification.FLAG_ONGOING_EVENT != 0)
        assertEquals(
            DownloadNotificationHelper.CHANNEL_PROGRESS,
            notification.channelId
        )
        assertEquals("测试视频", notification.extras.getString(Notification.EXTRA_TITLE))
        assertEquals(
            "下载中 · 48% · 1.0 MB/s",
            notification.extras.getString(Notification.EXTRA_TEXT)
        )
    }

    @Test
    fun foregroundServiceStartsUpdatesAndStopsCleanly() {
        DownloadNotificationHelper.ensureChannels(context)
        val initial = ProgressNotificationState(
            activeCount = 1,
            title = "测试任务",
            stageLabel = "下载中",
            progressPercent = 10,
            indeterminate = false,
            speedBytesPerSec = 512L * 1024L
        )
        try {
            val started = DownloadForegroundService.startOrUpdate(context, initial)
            assertTrue(started.ok)
            if (started.code == "BACKGROUND_START_RESTRICTED") {
                assertFalse(started.foregroundActive)
            } else {
                assertTrue(started.foregroundActive)
                assertTrue(
                    "DownloadForegroundService should mark itself running",
                    waitUntil(5000L) { DownloadForegroundService.running.get() }
                )

                val updated = ProgressNotificationState(
                    activeCount = 2,
                    title = "任务A",
                    stageLabel = "正在合并音视频",
                    progressPercent = 75,
                    indeterminate = false,
                    speedBytesPerSec = 2L * 1024L * 1024L
                )
                val updateResult =
                    DownloadForegroundService.startOrUpdate(context, updated)
                assertTrue(updateResult.ok)
                assertTrue(updateResult.foregroundActive)
                assertTrue(DownloadForegroundService.running.get())
            }
        } finally {
            DownloadForegroundService.stop(context)
        }

        assertTrue(
            "DownloadForegroundService should mark itself stopped",
            waitUntil(2000L) { !DownloadForegroundService.running.get() }
        )
        val manager = context.getSystemService(NotificationManager::class.java)
        assertTrue(
            "Progress notification should be cleared after stop",
            waitUntil(2000L) {
                val active = runCatching { manager.activeNotifications }
                    .getOrNull()
                    .orEmpty()
                active.none {
                    it.id == DownloadNotificationHelper.PROGRESS_NOTIFICATION_ID
                }
            }
        )
    }

    @Test
    fun startOrUpdateWithZeroActiveCountStopsService() {
        val state = ProgressNotificationState(
            activeCount = 0,
            title = "",
            stageLabel = "",
            progressPercent = 0,
            indeterminate = false,
            speedBytesPerSec = 0L
        )
        try {
            val result = DownloadForegroundService.startOrUpdate(context, state)
            assertTrue(result.ok)
            assertFalse(result.foregroundActive)
            assertTrue(
                "DownloadForegroundService should stay stopped when activeCount=0",
                waitUntil(2000L) { !DownloadForegroundService.running.get() }
            )
        } finally {
            DownloadForegroundService.stop(context)
        }
    }
}
