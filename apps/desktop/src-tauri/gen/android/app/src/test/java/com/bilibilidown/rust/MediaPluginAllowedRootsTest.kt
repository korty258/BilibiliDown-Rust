package com.bilibilidown.rust

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.nio.file.Files

class MediaPluginAllowedRootsTest {
    @Test
    fun allowedRootsIncludeDataDownloadsFilesDownloadsAndCacheOnly() {
        val dataDir = Files.createTempDirectory("media-plugin-data-dir").toFile()
        try {
            val filesDir = File(dataDir, "files").apply { mkdirs() }
            val cacheDir = File(dataDir, "cache").apply { mkdirs() }
            val dataDownloads = File(dataDir, "downloads").apply { mkdirs() }
            val filesDownloads = File(filesDir, "downloads").apply { mkdirs() }
            val vaultFile = File(File(dataDir, "no_backup").apply { mkdirs() }, "session.vault")
            val prefsFile = File(File(dataDir, "shared_prefs").apply { mkdirs() }, "prefs.xml")

            val allowedRoots = MediaPlugin.buildAllowedRoots(
                dataDir = dataDir,
                filesDir = filesDir,
                cacheDir = cacheDir
            )

            assertTrue(
                MediaFileNaming.isPathWithinAllowedRoots(
                    File(dataDownloads, "video.mp4"),
                    allowedRoots
                )
            )
            assertTrue(
                MediaFileNaming.isPathWithinAllowedRoots(
                    File(dataDownloads, ".bili-work/seg.part"),
                    allowedRoots
                )
            )
            assertTrue(
                MediaFileNaming.isPathWithinAllowedRoots(
                    File(filesDownloads, "legacy.mp4"),
                    allowedRoots
                )
            )
            assertTrue(
                MediaFileNaming.isPathWithinAllowedRoots(
                    File(cacheDir, "tmp.mp4"),
                    allowedRoots
                )
            )

            // dataDir root and sensitive siblings must remain isolated.
            assertFalse(MediaFileNaming.isPathWithinAllowedRoots(dataDir, allowedRoots))
            assertFalse(MediaFileNaming.isPathWithinAllowedRoots(vaultFile, allowedRoots))
            assertFalse(MediaFileNaming.isPathWithinAllowedRoots(prefsFile, allowedRoots))
            assertFalse(
                MediaFileNaming.isPathWithinAllowedRoots(
                    File(dataDir, "downloads2/escape.mp4"),
                    allowedRoots
                )
            )
            assertFalse(
                MediaFileNaming.isPathWithinAllowedRoots(
                    File(dataDownloads, "../no_backup/session.vault"),
                    allowedRoots
                )
            )
        } finally {
            dataDir.deleteRecursively()
        }
    }
}
