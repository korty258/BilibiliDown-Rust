package com.bilibilidown.rust

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class MediaStoreSecurityTest {
    @Test
    fun mediaStoreUriPartsAcceptsOnlyContentMediaAuthority() {
        // MediaStore.AUTHORITY is "media"; verify using constant in unit test when available.
        assertTrue(MediaStoreExporter.isAllowedMediaStoreUriParts("content", android.provider.MediaStore.AUTHORITY))
        assertTrue(MediaStoreExporter.isAllowedMediaStoreUriParts("CONTENT", android.provider.MediaStore.AUTHORITY))
        assertFalse(MediaStoreExporter.isAllowedMediaStoreUriParts("file", android.provider.MediaStore.AUTHORITY))
        assertFalse(MediaStoreExporter.isAllowedMediaStoreUriParts("content", "com.bilibilidown.rust.fileprovider"))
        assertFalse(MediaStoreExporter.isAllowedMediaStoreUriParts("content", "media@evil.example"))
        assertFalse(MediaStoreExporter.isAllowedMediaStoreUriParts(null, android.provider.MediaStore.AUTHORITY))
        assertFalse(MediaStoreExporter.isAllowedMediaStoreUriParts("content", null))
    }

    @Test
    fun openMimeAllowlistAcceptsMediaAndSubtitlesOnly() {
        assertTrue(MediaStoreExporter.isAllowedOpenMimeType("video/mp4"))
        assertTrue(MediaStoreExporter.isAllowedOpenMimeType("audio/mp4"))
        assertTrue(MediaStoreExporter.isAllowedOpenMimeType("audio/flac"))
        assertTrue(MediaStoreExporter.isAllowedOpenMimeType("image/jpeg"))
        assertTrue(MediaStoreExporter.isAllowedOpenMimeType("text/plain; charset=utf-8"))
        assertTrue(MediaStoreExporter.isAllowedOpenMimeType("text/vtt"))
        assertTrue(MediaStoreExporter.isAllowedOpenMimeType("application/x-subrip"))

        assertFalse(MediaStoreExporter.isAllowedOpenMimeType(null))
        assertFalse(MediaStoreExporter.isAllowedOpenMimeType(""))
        assertFalse(MediaStoreExporter.isAllowedOpenMimeType("text/html"))
        assertFalse(MediaStoreExporter.isAllowedOpenMimeType("application/vnd.android.package-archive"))
        assertFalse(MediaStoreExporter.isAllowedOpenMimeType("application/octet-stream"))
        assertFalse(MediaStoreExporter.isAllowedOpenMimeType("video/mp4\r\nX-Inject: 1"))
    }

    @Test
    fun resolveOpenMimeTypeRejectsDisallowedResolverMimeWithoutFallback() {
        assertNull(
            MediaStoreExporter.resolveOpenMimeType(
                resolverMime = "application/vnd.android.package-archive",
                callerMime = "video/mp4",
                fallbackExt = "mp4"
            )
        )
        assertNull(
            MediaStoreExporter.resolveOpenMimeType(
                resolverMime = "text/html",
                callerMime = "text/plain",
                fallbackExt = "srt"
            )
        )
        assertEquals(
            "text/plain",
            MediaStoreExporter.resolveOpenMimeType(
                resolverMime = "application/octet-stream",
                callerMime = null,
                fallbackExt = "srt"
            )
        )
        assertEquals(
            "video/mp4",
            MediaStoreExporter.resolveOpenMimeType(
                resolverMime = "application/octet-stream",
                callerMime = "video/mp4",
                fallbackExt = "mp4"
            )
        )
        assertEquals(
            "audio/flac",
            MediaStoreExporter.resolveOpenMimeType(
                resolverMime = "audio/flac",
                callerMime = "video/mp4",
                fallbackExt = "mp4"
            )
        )
    }
}
