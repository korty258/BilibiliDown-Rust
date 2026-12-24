package com.bilibilidown.rust

import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Test

class ShareIntentBridgeTest {
    @After
    fun tearDown() {
        ShareIntentBridge.setPendingForTest(null)
    }

    @Test
    fun normalizeSharedTextRejectsNullAndBlank() {
        assertNull(ShareIntentBridge.normalizeSharedText(null))
        assertNull(ShareIntentBridge.normalizeSharedText(""))
        assertNull(ShareIntentBridge.normalizeSharedText("   \n\t  "))
    }

    @Test
    fun normalizeSharedTextTrimsBilibiliShareCopy() {
        val raw = "  【测试视频】 https://www.bilibili.com/video/BV1xx411c7mD  \n"
        assertEquals(
            "【测试视频】 https://www.bilibili.com/video/BV1xx411c7mD",
            ShareIntentBridge.normalizeSharedText(raw)
        )
    }

    @Test
    fun normalizeSharedTextTruncatesLongInputWithoutSplittingSurrogatePair() {
        val exact = "b".repeat(ShareIntentBridge.MAX_SHARE_LENGTH)
        assertEquals(exact, ShareIntentBridge.normalizeSharedText(exact))

        val ascii = "a".repeat(5000)
        val normalized = ShareIntentBridge.normalizeSharedText(ascii)
        assertEquals(ShareIntentBridge.MAX_SHARE_LENGTH, normalized!!.length)
        assertEquals(
            "a".repeat(ShareIntentBridge.MAX_SHARE_LENGTH),
            normalized
        )

        val boundary = "a".repeat(4095) + "😀" + "tail"
        val truncated = ShareIntentBridge.normalizeSharedText(boundary)!!
        assertEquals(4095, truncated.length)
        assertEquals("a".repeat(4095), truncated)
        assertFalse(Character.isHighSurrogate(truncated.last()))

        val pairInside = "a".repeat(4094) + "😀" + "tail"
        val kept = ShareIntentBridge.normalizeSharedText(pairInside)!!
        assertEquals(ShareIntentBridge.MAX_SHARE_LENGTH, kept.length)
        assertEquals("a".repeat(4094) + "😀", kept)
    }

    @Test
    fun takePendingConsumesOnlyOnce() {
        ShareIntentBridge.setPendingForTest("first share")
        assertEquals("first share", ShareIntentBridge.peekPendingForTest())
        assertEquals("first share", ShareIntentBridge.takePending())
        assertNull(ShareIntentBridge.peekPendingForTest())
        assertNull(ShareIntentBridge.takePending())
    }

    @Test
    fun newerPendingShareOverwritesPreviousAndLatestIsTaken() {
        ShareIntentBridge.setPendingForTest("old")
        ShareIntentBridge.setPendingForTest("  latest https://b23.tv/abc  ")
        assertEquals(
            "latest https://b23.tv/abc",
            ShareIntentBridge.peekPendingForTest()
        )
        assertEquals("latest https://b23.tv/abc", ShareIntentBridge.takePending())
        assertNull(ShareIntentBridge.takePending())
    }
}
