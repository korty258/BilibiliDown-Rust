package com.bilibilidown.rust

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class DownloadNotificationHelperTest {
    private fun state(
        activeCount: Int = 1,
        title: String = "测试视频",
        stageLabel: String = "",
        progressPercent: Int = 0,
        indeterminate: Boolean = false,
        speedBytesPerSec: Long = 0L
    ) = ProgressNotificationState(
        activeCount = activeCount,
        title = title,
        stageLabel = stageLabel,
        progressPercent = progressPercent,
        indeterminate = indeterminate,
        speedBytesPerSec = speedBytesPerSec
    )

    @Test
    fun formatSpeedCoversZeroAndAllUnits() {
        assertEquals("", DownloadNotificationHelper.formatSpeed(0L))
        assertEquals("", DownloadNotificationHelper.formatSpeed(-1024L))
        assertEquals("512 B/s", DownloadNotificationHelper.formatSpeed(512L))
        assertEquals("1023 B/s", DownloadNotificationHelper.formatSpeed(1023L))
        assertEquals("1.0 KB/s", DownloadNotificationHelper.formatSpeed(1024L))
        assertEquals("1.5 KB/s", DownloadNotificationHelper.formatSpeed(1536L))
        assertEquals("1.0 MB/s", DownloadNotificationHelper.formatSpeed(1024L * 1024L))
        assertEquals(
            "2.5 MB/s",
            DownloadNotificationHelper.formatSpeed(5L * 1024L * 1024L / 2L)
        )
        assertEquals(
            "1.0 GB/s",
            DownloadNotificationHelper.formatSpeed(1024L * 1024L * 1024L)
        )
    }

    @Test
    fun formatProgressTitleHandlesSingleMultipleBlankAndLongTitles() {
        assertEquals(
            "测试视频",
            DownloadNotificationHelper.formatProgressTitle(
                state(activeCount = 1, title = "测试视频")
            )
        )
        assertEquals(
            "正在下载 3 个任务",
            DownloadNotificationHelper.formatProgressTitle(
                state(activeCount = 3, title = "测试视频")
            )
        )
        assertEquals(
            "BilibiliDown 正在下载",
            DownloadNotificationHelper.formatProgressTitle(
                state(activeCount = 1, title = "")
            )
        )
        assertEquals(
            "BilibiliDown 正在下载",
            DownloadNotificationHelper.formatProgressTitle(
                state(activeCount = 1, title = "   ")
            )
        )
        val longTitle = "a".repeat(80)
        val formatted = DownloadNotificationHelper.formatProgressTitle(
            state(activeCount = 1, title = longTitle)
        )
        assertEquals(48, formatted.length)
        assertEquals("a".repeat(48), formatted)
    }

    @Test
    fun formatProgressContentCombinesStagePercentageAndSpeed() {
        assertEquals(
            "下载中 · 42% · 1.0 MB/s",
            DownloadNotificationHelper.formatProgressContent(
                state(
                    activeCount = 1,
                    title = "测试视频",
                    stageLabel = "下载中",
                    progressPercent = 42,
                    indeterminate = false,
                    speedBytesPerSec = 1024L * 1024L
                )
            )
        )
    }

    @Test
    fun formatProgressContentOmitsPercentageAndSpeedWhenIndeterminate() {
        val content = DownloadNotificationHelper.formatProgressContent(
            state(
                activeCount = 1,
                title = "测试视频",
                stageLabel = "正在解析",
                progressPercent = 0,
                indeterminate = true,
                speedBytesPerSec = 0L
            )
        )
        assertEquals("正在解析", content)
        assertFalse(content.contains("%"))
        assertFalse(content.contains("B/s"))
    }

    @Test
    fun formatProgressContentPrefixesCurrentTitleForMultipleTasks() {
        assertEquals(
            "任务A · 下载中 · 50%",
            DownloadNotificationHelper.formatProgressContent(
                state(
                    activeCount = 2,
                    title = "任务A",
                    stageLabel = "下载中",
                    progressPercent = 50,
                    indeterminate = false,
                    speedBytesPerSec = 0L
                )
            )
        )
        val longTitle = "长".repeat(40)
        val content = DownloadNotificationHelper.formatProgressContent(
            state(
                activeCount = 2,
                title = longTitle,
                stageLabel = "正在合并音视频",
                progressPercent = 88,
                indeterminate = false,
                speedBytesPerSec = 512L * 1024L
            )
        )
        assertTrue(content.startsWith("长".repeat(24) + " · "))
        assertFalse(content.startsWith("长".repeat(25)))
        assertTrue(content.endsWith(" · 88% · 512.0 KB/s"))
    }

    @Test
    fun stableEventNotificationIdIsStableNonNegativeAndInRange() {
        val maxExclusive =
            DownloadNotificationHelper.EVENT_NOTIFICATION_ID_MIN +
                DownloadNotificationHelper.EVENT_NOTIFICATION_ID_RANGE
        val ids = (0 until 200).map { "event-$it" } +
            listOf("", "fgs-timeout", "task:中文", "x".repeat(500))
        val mapped = ids.map { DownloadNotificationHelper.stableEventNotificationId(it) }
        for (id in mapped) {
            assertTrue(id >= DownloadNotificationHelper.EVENT_NOTIFICATION_ID_MIN)
            assertTrue(id < maxExclusive)
        }
        assertEquals(
            mapped,
            ids.map { DownloadNotificationHelper.stableEventNotificationId(it) }
        )
        assertTrue(mapped.toSet().size >= ids.size - 10)

        val representativeIds = listOf(
            "completed:task-1",
            "completed:task-2",
            "failed:task-1",
            "fgs-timeout"
        )
        val representativeMapped =
            representativeIds.map { DownloadNotificationHelper.stableEventNotificationId(it) }
        assertEquals(representativeIds.size, representativeMapped.toSet().size)
    }
}
