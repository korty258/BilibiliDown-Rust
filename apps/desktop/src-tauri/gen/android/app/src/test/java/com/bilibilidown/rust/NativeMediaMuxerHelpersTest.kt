package com.bilibilidown.rust

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class NativeMediaMuxerHelpersTest {
    @Test
    fun computeSegmentNormalizeOffsetAlwaysZerosFirstPts() {
        assertEquals(0L, computeSegmentNormalizeOffsetUs(0L))
        assertEquals(-500_000L, computeSegmentNormalizeOffsetUs(500_000L))
        assertEquals(200_000L, computeSegmentNormalizeOffsetUs(-200_000L))
    }

    @Test
    fun areCsdBytesCompatibleChecksPresenceAndExactContent() {
        assertTrue(areCsdBytesCompatible(null, null))
        assertTrue(areCsdBytesCompatible(byteArrayOf(1, 2, 3), byteArrayOf(1, 2, 3)))
        assertFalse(areCsdBytesCompatible(null, byteArrayOf(1)))
        assertFalse(areCsdBytesCompatible(byteArrayOf(1), null))
        assertFalse(areCsdBytesCompatible(byteArrayOf(1, 2, 3), byteArrayOf(1, 2, 4)))
        assertFalse(areCsdBytesCompatible(byteArrayOf(1, 2), byteArrayOf(1, 2, 3)))
    }

    @Test
    fun findIncompatibleCsdKeyChecksCsd0Csd1AndCsd2() {
        val base = mapOf(
            "csd-0" to byteArrayOf(1),
            "csd-1" to byteArrayOf(2),
            "csd-2" to byteArrayOf(3)
        )
        val same = mapOf(
            "csd-0" to byteArrayOf(1),
            "csd-1" to byteArrayOf(2),
            "csd-2" to byteArrayOf(3)
        )
        assertNull(findIncompatibleCsdKey(base, same))

        val csd2Changed = mapOf(
            "csd-0" to byteArrayOf(1),
            "csd-1" to byteArrayOf(2),
            "csd-2" to byteArrayOf(9)
        )
        assertEquals("csd-2", findIncompatibleCsdKey(base, csd2Changed))

        val csd2Missing = mapOf(
            "csd-0" to byteArrayOf(1),
            "csd-1" to byteArrayOf(2)
        )
        assertEquals("csd-2", findIncompatibleCsdKey(base, csd2Missing))
    }

    @Test
    fun computeMinPtsFromSamplesHandlesBFrameReorderingAndLimit() {
        val reordered = listOf(66_666L, 0L, 33_333L, 133_333L, 99_999L)
        val minPts = computeMinPtsFromSamples(reordered)
        assertEquals(0L, minPts)
        val offset = computeSegmentNormalizeOffsetUs(minPts!!)
        val baseOffsetUs = 1_000_000L
        for (pts in reordered) {
            assertTrue(pts + offset + baseOffsetUs >= baseOffsetUs)
        }

        // Negative PTS appearing within first 16 samples is captured; beyond cap is ignored.
        val late = List(SEGMENT_PTS_PRESCAN_SAMPLES) { 50_000L } + listOf(-10_000L)
        assertEquals(50_000L, computeMinPtsFromSamples(late))

        val within = List(SEGMENT_PTS_PRESCAN_SAMPLES - 1) { 50_000L } + listOf(-10_000L)
        assertEquals(-10_000L, computeMinPtsFromSamples(within))
    }
}
