package com.bilibilidown.rust

import android.content.Context
import android.net.Uri
import android.provider.MediaStore
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean

@RunWith(AndroidJUnit4::class)
class MediaBridgeTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val context: Context = instrumentation.targetContext
    private val resolver get() = context.contentResolver
    private val createdUris = mutableListOf<Uri>()
    private val createdFiles = mutableListOf<File>()

    private fun newSource(bytes: ByteArray): File {
        val file = File(context.cacheDir, "media-bridge-${UUID.randomUUID()}.bin")
        file.writeBytes(bytes)
        createdFiles.add(file)
        return file
    }

    private fun newOutputFile(prefix: String): File {
        val file = File(context.cacheDir, "$prefix-${UUID.randomUUID()}.mp4")
        createdFiles.add(file)
        return file
    }

    private fun cleanup() {
        for (uri in createdUris) {
            runCatching { resolver.delete(uri, null, null) }
        }
        createdUris.clear()
        for (file in createdFiles) {
            runCatching { file.delete() }
        }
        createdFiles.clear()
    }

    private fun cleanupStem(stem: String) {
        val selection = "${MediaStore.MediaColumns.DISPLAY_NAME} LIKE ? AND (" +
            "${MediaStore.MediaColumns.RELATIVE_PATH} = ? OR " +
            "${MediaStore.MediaColumns.RELATIVE_PATH} = ?)"
        val args = arrayOf("$stem%", "Download/BilibiliDown/", "Download/BilibiliDown")
        runCatching {
            resolver.delete(
                MediaStore.Downloads.EXTERNAL_CONTENT_URI,
                selection,
                args
            )
        }
    }

    private fun countForStem(stem: String): Int {
        val selection = "${MediaStore.MediaColumns.DISPLAY_NAME} LIKE ? AND (" +
            "${MediaStore.MediaColumns.RELATIVE_PATH} = ? OR " +
            "${MediaStore.MediaColumns.RELATIVE_PATH} = ?)"
        val args = arrayOf("$stem%", "Download/BilibiliDown/", "Download/BilibiliDown")
        return resolver.query(
            MediaStore.Downloads.EXTERNAL_CONTENT_URI,
            arrayOf(MediaStore.MediaColumns._ID),
            selection,
            args,
            null
        )?.use { cursor -> if (cursor.moveToFirst()) cursor.count else 0 } ?: 0
    }

    private fun expectBridgeException(block: () -> Unit): MediaBridgeException {
        try {
            block()
        } catch (e: MediaBridgeException) {
            return e
        }
        throw AssertionError("Expected MediaBridgeException")
    }

    @Test
    fun exportToDownloadsPublishesReadableFile() {
        val stem = "bridge-export-${UUID.randomUUID()}"
        val payload = ByteArray(300 * 1024 + 7) { index -> ((index * 31) % 251).toByte() }
        val source = newSource(payload)
        val exporter = MediaStoreExporter(context)
        try {
            val result = exporter.exportToDownloads(
                source = source,
                rawStem = stem,
                rawExt = "MP4",
                mimeType = "video/mp4",
                autoNumber = false,
                cancel = AtomicBoolean(false)
            )
            createdUris.add(Uri.parse(result.contentUri))
            assertEquals("$stem.mp4", result.displayName)
            assertEquals("Download/BilibiliDown/${result.displayName}", result.visiblePath)
            assertEquals(payload.size.toLong(), result.sizeBytes)

            val (exists, sizeBytes) = exporter.mediaExists(result.contentUri)
            assertTrue(exists)
            assertEquals(payload.size.toLong(), sizeBytes)

            val readBack = resolver.openInputStream(Uri.parse(result.contentUri))?.use {
                it.readBytes()
            }
            assertNotNull(readBack)
            assertArrayEquals(payload, readBack)
        } finally {
            cleanupStem(stem)
            cleanup()
        }
    }

    @Test
    fun duplicateExportAutoNumbersWithParenthesizedIndex() {
        val stem = "bridge-number-${UUID.randomUUID()}"
        val source = newSource("first payload".toByteArray())
        val exporter = MediaStoreExporter(context)
        try {
            val first = exporter.exportToDownloads(
                source, stem, ".mp4", "video/mp4", true, AtomicBoolean(false)
            )
            createdUris.add(Uri.parse(first.contentUri))
            assertEquals("$stem.mp4", first.displayName)

            val second = exporter.exportToDownloads(
                source, stem, ".mp4", "video/mp4", true, AtomicBoolean(false)
            )
            createdUris.add(Uri.parse(second.contentUri))
            assertEquals("$stem(01).mp4", second.displayName)
            assertEquals("Download/BilibiliDown/$stem(01).mp4", second.visiblePath)
            assertTrue(second.contentUri != first.contentUri)
        } finally {
            cleanupStem(stem)
            cleanup()
        }
    }

    @Test
    fun exportWithoutAutoNumberThrowsTargetExists() {
        val stem = "bridge-exists-${UUID.randomUUID()}"
        val source = newSource("existing payload".toByteArray())
        val exporter = MediaStoreExporter(context)
        try {
            val first = exporter.exportToDownloads(
                source, stem, ".mp4", "video/mp4", false, AtomicBoolean(false)
            )
            createdUris.add(Uri.parse(first.contentUri))

            val error = expectBridgeException {
                exporter.exportToDownloads(
                    source, stem, ".mp4", "video/mp4", false, AtomicBoolean(false)
                )
            }
            assertEquals("TARGET_EXISTS", error.code)
            assertEquals(1, countForStem(stem))
        } finally {
            cleanupStem(stem)
            cleanup()
        }
    }

    @Test
    fun cancelledExportLeavesNoPendingMediaStoreEntry() {
        val stem = "bridge-cancel-${UUID.randomUUID()}"
        val source = newSource(ByteArray(256 * 1024) { 7 })
        val exporter = MediaStoreExporter(context)
        try {
            val error = expectBridgeException {
                exporter.exportToDownloads(
                    source,
                    stem,
                    ".mp4",
                    "video/mp4",
                    true,
                    AtomicBoolean(true)
                )
            }
            assertEquals("CANCELLED", error.code)
            assertEquals(0, countForStem(stem))
        } finally {
            cleanupStem(stem)
            cleanup()
        }
    }

    @Test
    fun mediaExistsRejectsNonContentUriAndMissingEntry() {
        val exporter = MediaStoreExporter(context)
        assertEquals(false to 0L, exporter.mediaExists("file:///tmp/missing.mp4"))
        assertEquals(
            false to 0L,
            exporter.mediaExists("content://com.bilibilidown.rust.missing/${UUID.randomUUID()}")
        )
    }

    @Test
    fun muxRejectsMissingAndEmptyInputs() {
        val missing = File(context.cacheDir, "missing-${UUID.randomUUID()}.mp4")
        val empty = newSource(ByteArray(0))
        val output = newOutputFile("missing-out")
        try {
            val missingError = expectBridgeException {
                NativeMediaMuxer.remuxSingle(
                    missing,
                    output,
                    false,
                    AtomicBoolean(false)
                )
            }
            assertEquals("INVALID_INPUT", missingError.code)
            assertFalse(output.exists())

            val emptyError = expectBridgeException {
                NativeMediaMuxer.remuxSingle(
                    empty,
                    output,
                    false,
                    AtomicBoolean(false)
                )
            }
            assertEquals("INVALID_INPUT", emptyError.code)
            assertFalse(output.exists())

            val concatError = expectBridgeException {
                NativeMediaMuxer.concatSegments(
                    emptyList(),
                    output,
                    AtomicBoolean(false)
                )
            }
            assertEquals("INVALID_INPUT", concatError.code)
            assertFalse(output.exists())
        } finally {
            cleanup()
        }
    }

    @Test
    fun cancelledMuxCleansUpPendingOutputFile() {
        val inputVideo = newSource(byteArrayOf(1, 2, 3, 4))
        val inputAudio = newSource(byteArrayOf(5, 6, 7, 8))
        val outputs = listOf(
            newOutputFile("cancel-mux"),
            newOutputFile("cancel-remux"),
            newOutputFile("cancel-concat")
        )
        for (output in outputs) {
            output.writeBytes(byteArrayOf(9, 9, 9))
        }
        try {
            val muxError = expectBridgeException {
                NativeMediaMuxer.muxVideoAudio(
                    inputVideo,
                    inputAudio,
                    outputs[0],
                    AtomicBoolean(true)
                )
            }
            assertEquals("CANCELLED", muxError.code)
            assertFalse(outputs[0].exists())

            val remuxError = expectBridgeException {
                NativeMediaMuxer.remuxSingle(
                    inputVideo,
                    outputs[1],
                    false,
                    AtomicBoolean(true)
                )
            }
            assertEquals("CANCELLED", remuxError.code)
            assertFalse(outputs[1].exists())

            val concatError = expectBridgeException {
                NativeMediaMuxer.concatSegments(
                    listOf(inputVideo),
                    outputs[2],
                    AtomicBoolean(true)
                )
            }
            assertEquals("CANCELLED", concatError.code)
            assertFalse(outputs[2].exists())
        } finally {
            cleanup()
        }
    }

    @Test
    fun failedRemuxCleansUpOutputFile() {
        val garbage = newSource("not a real media file".toByteArray())
        val output = newOutputFile("failed-remux")
        output.writeBytes(byteArrayOf(1, 2, 3))
        try {
            val error = expectBridgeException {
                NativeMediaMuxer.remuxSingle(
                    garbage,
                    output,
                    false,
                    AtomicBoolean(false)
                )
            }
            assertEquals("UNSUPPORTED_FORMAT", error.code)
            assertFalse(output.exists())
        } finally {
            cleanup()
        }
    }

    @Test
    fun twoPhaseExportRemainsHiddenUntilFinalizedAndIsIdempotent() {
        val stem = "bridge-twophase-${UUID.randomUUID()}"
        val payload = ByteArray(64 * 1024 + 3) { index -> ((index * 17) % 251).toByte() }
        val source = newSource(payload)
        val exporter = MediaStoreExporter(context)
        try {
            val prepared = exporter.prepareExportToDownloads(
                source = source,
                rawStem = stem,
                rawExt = "mp4",
                mimeType = "video/mp4",
                autoNumber = false,
                cancel = AtomicBoolean(false)
            )
            createdUris.add(Uri.parse(prepared.contentUri))
            assertEquals("$stem.mp4", prepared.displayName)
            assertEquals("Download/BilibiliDown/${prepared.displayName}", prepared.visiblePath)
            assertEquals(false to 0L, exporter.mediaExists(prepared.contentUri))

            val finalized = exporter.finalizePreparedExport(prepared.contentUri)
            assertNotNull(finalized)
            val result = finalized!!
            assertEquals(prepared.contentUri, result.contentUri)
            assertEquals(payload.size.toLong(), result.sizeBytes)
            val (exists, sizeBytes) = exporter.mediaExists(result.contentUri)
            assertTrue(exists)
            assertEquals(payload.size.toLong(), sizeBytes)
            val readBack = resolver.openInputStream(Uri.parse(result.contentUri))?.use {
                it.readBytes()
            }
            assertNotNull(readBack)
            assertArrayEquals(payload, readBack)
            assertEquals(1, countForStem(stem))

            val finalizedAgain = exporter.finalizePreparedExport(prepared.contentUri)
            assertNotNull(finalizedAgain)
            assertEquals(result.contentUri, finalizedAgain!!.contentUri)
            assertEquals(result.displayName, finalizedAgain.displayName)
            assertEquals(1, countForStem(stem))
        } finally {
            cleanupStem(stem)
            cleanup()
        }
    }

    @Test
    fun discardPendingExportDeletesOnlyPendingRowsAndProtectsPublishedFiles() {
        val stem = "bridge-discard-${UUID.randomUUID()}"
        val payload = "discard payload".toByteArray()
        val source = newSource(payload)
        val exporter = MediaStoreExporter(context)
        try {
            val prepared = exporter.prepareExportToDownloads(
                source = source,
                rawStem = stem,
                rawExt = ".mp4",
                mimeType = "video/mp4",
                autoNumber = true,
                cancel = AtomicBoolean(false)
            )
            createdUris.add(Uri.parse(prepared.contentUri))
            assertTrue(exporter.discardPendingExport(prepared.contentUri))
            assertNull(exporter.finalizePreparedExport(prepared.contentUri))
            assertEquals(0, countForStem(stem))

            val published = exporter.exportToDownloads(
                source = source,
                rawStem = stem,
                rawExt = ".mp4",
                mimeType = "video/mp4",
                autoNumber = true,
                cancel = AtomicBoolean(false)
            )
            createdUris.add(Uri.parse(published.contentUri))
            assertFalse(exporter.discardPendingExport(published.contentUri))
            assertTrue(exporter.mediaExists(published.contentUri).first)
            val readBack = resolver.openInputStream(Uri.parse(published.contentUri))?.use {
                it.readBytes()
            }
            assertNotNull(readBack)
            assertArrayEquals(payload, readBack)
        } finally {
            cleanupStem(stem)
            cleanup()
        }
    }
}
