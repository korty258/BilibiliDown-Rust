package com.bilibilidown.rust

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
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
}
