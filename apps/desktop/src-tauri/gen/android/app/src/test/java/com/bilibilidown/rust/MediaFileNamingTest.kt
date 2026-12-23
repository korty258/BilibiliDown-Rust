package com.bilibilidown.rust

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.nio.file.Files

class MediaFileNamingTest {
    @Test
    fun sanitizeStemReplacesIllegalAndControlCharacters() {
        assertEquals(
            "a_b_c_d_e_f_g_h_i_j",
            MediaFileNaming.sanitizeStem("a/b\\c:d*e?f\"g<h>i|j")
        )
        assertEquals("a_b_c", MediaFileNaming.sanitizeStem("a\u0000b\nc"))
    }

    @Test
    fun sanitizeStemTrimsDotsAndWhitespaceAndCollapsesSpaces() {
        assertEquals(
            "hello world",
            MediaFileNaming.sanitizeStem("  ...hello    world...  ")
        )
        assertEquals("name", MediaFileNaming.sanitizeStem("...name..."))
    }

    @Test
    fun sanitizeStemTruncatesLongNames() {
        val ascii = MediaFileNaming.sanitizeStem("a".repeat(300))
        assertEquals(120, ascii.length)
        assertEquals("a".repeat(120), ascii)

        val cjk = MediaFileNaming.sanitizeStem("测".repeat(300))
        assertEquals(120, cjk.length)

        val trailingDotAtCut = MediaFileNaming.sanitizeStem("a".repeat(119) + ".tail")
        assertEquals("a".repeat(119), trailingDotAtCut)
    }

    @Test
    fun sanitizeStemFallsBackWhenEmpty() {
        assertEquals("video", MediaFileNaming.sanitizeStem(""))
        assertEquals("video", MediaFileNaming.sanitizeStem(" ... "))
        assertEquals("audio", MediaFileNaming.sanitizeStem("", "audio"))
    }

    @Test
    fun normalizeExtensionAddsLeadingDotAndLowercases() {
        assertEquals(".mp4", MediaFileNaming.normalizeExtension("mp4"))
        assertEquals(".m4a", MediaFileNaming.normalizeExtension(".M4A"))
        assertEquals(".jpg", MediaFileNaming.normalizeExtension("  .JPG "))
        assertEquals(".flac", MediaFileNaming.normalizeExtension("FLAC"))
        assertEquals("", MediaFileNaming.normalizeExtension(""))
        assertEquals("", MediaFileNaming.normalizeExtension(" . "))
    }

    @Test
    fun candidateDisplayNameMatchesRustNamingRules() {
        assertEquals(
            "demo.mp4",
            MediaFileNaming.candidateDisplayName("demo", ".mp4", 0, 1_700_000_000_000L, "suffix")
        )
        assertEquals(
            "demo(01).mp4",
            MediaFileNaming.candidateDisplayName("demo", ".mp4", 1, 1_700_000_000_000L, "suffix")
        )
        assertEquals(
            "demo(05).mp4",
            MediaFileNaming.candidateDisplayName("demo", ".mp4", 5, 1_700_000_000_000L, "suffix")
        )
        assertEquals(
            "demo(99).mp4",
            MediaFileNaming.candidateDisplayName("demo", ".mp4", 99, 1_700_000_000_000L, "suffix")
        )
        assertEquals(
            "demo_1700000000000.mp4",
            MediaFileNaming.candidateDisplayName("demo", ".mp4", 100, 1_700_000_000_000L, "suffix")
        )
        assertEquals(
            "demo_suffix.mp4",
            MediaFileNaming.candidateDisplayName("demo", ".mp4", 101, 1_700_000_000_000L, "suffix")
        )
    }

    @Test
    fun isPathWithinAllowedRootsAllowsChildrenAndRejectsTraversal() {
        val root = Files.createTempDirectory("media-file-naming-test").toFile()
        try {
            val allowed = listOf(root)
            assertTrue(
                MediaFileNaming.isPathWithinAllowedRoots(
                    File(root, "nested/video.mp4"),
                    allowed
                )
            )
            assertTrue(MediaFileNaming.isPathWithinAllowedRoots(root, allowed))
            assertFalse(
                MediaFileNaming.isPathWithinAllowedRoots(
                    File(root, "../outside.mp4"),
                    allowed
                )
            )
            val sibling = File(root.parentFile, root.name + "-sibling/outside.mp4")
            assertFalse(MediaFileNaming.isPathWithinAllowedRoots(sibling, allowed))
            assertFalse(MediaFileNaming.isPathWithinAllowedRoots(root, emptyList()))
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun inferMimeTypeCoversSupportedExtensions() {
        assertEquals("video/mp4", MediaFileNaming.inferMimeType(".mp4"))
        assertEquals("video/mp4", MediaFileNaming.inferMimeType("MP4"))
        assertEquals("audio/mp4", MediaFileNaming.inferMimeType(".m4a"))
        assertEquals("audio/flac", MediaFileNaming.inferMimeType("flac"))
        assertEquals("audio/mpeg", MediaFileNaming.inferMimeType(".mp3"))
        assertEquals("image/jpeg", MediaFileNaming.inferMimeType(".jpg"))
        assertEquals("image/jpeg", MediaFileNaming.inferMimeType(".JPEG"))
        assertEquals("image/png", MediaFileNaming.inferMimeType(".png"))
        assertEquals("image/webp", MediaFileNaming.inferMimeType(".webp"))
        assertEquals("text/plain", MediaFileNaming.inferMimeType(".srt"))
        assertEquals("text/plain", MediaFileNaming.inferMimeType(".ass"))
        assertEquals("application/octet-stream", MediaFileNaming.inferMimeType(".xyz"))
    }
}
