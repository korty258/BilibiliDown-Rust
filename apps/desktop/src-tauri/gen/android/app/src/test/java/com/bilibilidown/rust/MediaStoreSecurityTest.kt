package com.bilibilidown.rust

import org.junit.Assert.assertFalse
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
}
