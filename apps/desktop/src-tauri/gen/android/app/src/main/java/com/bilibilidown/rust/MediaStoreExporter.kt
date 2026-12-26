package com.bilibilidown.rust

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.MediaStore
import java.io.File
import java.io.FileNotFoundException
import java.io.FileInputStream
import java.io.OutputStream
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean

const val TARGET_SUBDIR = "Download/BilibiliDown"

data class ExportResult(
    val contentUri: String,
    val displayName: String,
    val visiblePath: String,
    val sizeBytes: Long
)

/**
 * Android 12+ MediaStore.Downloads export and content:// verification helper.
 */
class MediaStoreExporter(context: Context) {
    private val context: Context = context.applicationContext ?: context

    companion object {
        const val TARGET_SUBDIR = "Download/BilibiliDown"
        private const val TARGET_SUBDIR_WITH_SLASH = "Download/BilibiliDown/"
        private const val COPY_BUFFER_SIZE = 128 * 1024
        private const val MAX_ATTEMPT = 104
        private val insertLock = Any()

        internal fun isAllowedMediaStoreUriParts(scheme: String?, authority: String?): Boolean =
            scheme != null &&
                scheme.equals("content", ignoreCase = true) &&
                authority == MediaStore.AUTHORITY

        internal fun isAllowedOpenMimeType(mime: String?): Boolean {
            if (mime.isNullOrBlank()) return false
            val base = mime.substringBefore(';').trim().lowercase()
            if (base.isEmpty() || base.any { it.isISOControl() || it.isWhitespace() }) {
                return false
            }
            if (base in ALLOWED_SUBTITLE_MIMES) return true
            val slash = base.indexOf('/')
            if (slash <= 0 || slash == base.lastIndex) return false
            val top = base.substring(0, slash)
            val sub = base.substring(slash + 1)
            if (top !in ALLOWED_MEDIA_MIME_PREFIXES) return false
            return sub.all { it.isLetterOrDigit() || it == '.' || it == '+' || it == '-' }
        }

        internal fun resolveOpenMimeType(
            resolverMime: String?,
            callerMime: String?,
            fallbackExt: String
        ): String? {
            val normalizedResolver = resolverMime?.trim()?.takeIf { it.isNotEmpty() }
            if (normalizedResolver != null) {
                if (isAllowedOpenMimeType(normalizedResolver)) {
                    return normalizedResolver
                }
                if (!normalizedResolver.equals("application/octet-stream", ignoreCase = true)) {
                    return null
                }
                if (fallbackExt.lowercase() in setOf("srt", "ass", "vtt")) {
                    return "text/plain"
                }
            }
            if (callerMime != null && isAllowedOpenMimeType(callerMime)) {
                return callerMime.trim()
            }
            val inferred = MediaFileNaming.inferMimeType(fallbackExt)
            return if (isAllowedOpenMimeType(inferred)) inferred else null
        }

        private val ALLOWED_MEDIA_MIME_PREFIXES = setOf("video", "audio", "image")
        private val ALLOWED_SUBTITLE_MIMES = setOf(
            "text/plain",
            "text/vtt",
            "text/x-ssa",
            "text/x-ass",
            "application/x-subrip"
        )
    }

    private fun parseAllowedMediaStoreUri(contentUri: String): Uri? {
        val trimmed = contentUri.trim()
        if (trimmed.isEmpty()) return null
        val uri = runCatching { Uri.parse(trimmed) }.getOrNull() ?: return null
        if (!isAllowedMediaStoreUriParts(uri.scheme, uri.authority)) return null
        return uri
    }

    fun prepareExportToDownloads(
        source: File,
        rawStem: String,
        rawExt: String,
        mimeType: String,
        autoNumber: Boolean,
        cancel: AtomicBoolean
    ): ExportResult {
        if (cancel.get()) throw MediaBridgeException("CANCELLED", "已取消")
        if (!source.isFile || !source.exists()) {
            throw MediaBridgeException("INVALID_INPUT", "源文件不存在: ${source.path}")
        }
        if (source.length() <= 0L) {
            throw MediaBridgeException("INVALID_INPUT", "源文件为空: ${source.path}")
        }

        val stem = MediaFileNaming.sanitizeStem(rawStem)
        val ext = MediaFileNaming.normalizeExtension(rawExt)
        val resolvedMimeType = mimeType.trim().ifEmpty { MediaFileNaming.inferMimeType(ext) }

        val resolver = context.contentResolver
        var createdUri: Uri? = null
        var stream: OutputStream? = null
        try {
            val (displayName, inserted) = synchronized(insertLock) {
                val nowMs = System.currentTimeMillis()
                val fallbackSuffix = UUID.randomUUID().toString()
                val selectedName = if (!autoNumber) {
                    if (cancel.get()) throw MediaBridgeException("CANCELLED", "已取消")
                    val candidate =
                        MediaFileNaming.candidateDisplayName(stem, ext, 0, nowMs, fallbackSuffix)
                    if (existsDisplayName(candidate)) {
                        throw MediaBridgeException("TARGET_EXISTS", "目标文件已存在")
                    }
                    candidate
                } else {
                    var selected: String? = null
                    for (attempt in 0..MAX_ATTEMPT) {
                        if (cancel.get()) throw MediaBridgeException("CANCELLED", "已取消")
                        val suffix =
                            if (attempt >= 101) UUID.randomUUID().toString() else fallbackSuffix
                        val candidate = MediaFileNaming.candidateDisplayName(
                            stem,
                            ext,
                            attempt,
                            nowMs,
                            suffix
                        )
                        if (!existsDisplayName(candidate)) {
                            selected = candidate
                            break
                        }
                    }
                    selected ?: throw MediaBridgeException(
                        "TARGET_EXISTS",
                        "无法生成可用的目标文件名"
                    )
                }

                if (cancel.get()) throw MediaBridgeException("CANCELLED", "已取消")
                val values = ContentValues().apply {
                    put(MediaStore.MediaColumns.DISPLAY_NAME, selectedName)
                    put(MediaStore.MediaColumns.MIME_TYPE, resolvedMimeType)
                    put(MediaStore.MediaColumns.RELATIVE_PATH, TARGET_SUBDIR)
                    put(MediaStore.MediaColumns.IS_PENDING, 1)
                }
                val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                    ?: throw MediaBridgeException("EXPORT_FAILED", "无法在下载目录创建文件")

                if (!autoNumber) {
                    val actualInsertedName = queryDisplayName(uri)
                    if (actualInsertedName != null && actualInsertedName != selectedName) {
                        runCatching { resolver.delete(uri, null, null) }
                        throw MediaBridgeException("TARGET_EXISTS", "目标文件已存在")
                    }
                }
                selectedName to uri
            }
            createdUri = inserted

            if (cancel.get()) throw MediaBridgeException("CANCELLED", "已取消")
            val output = resolver.openOutputStream(inserted, "w")
                ?: throw MediaBridgeException("EXPORT_FAILED", "无法打开目标文件写入流")
            stream = output

            FileInputStream(source).use { input ->
                val buffer = ByteArray(COPY_BUFFER_SIZE)
                while (true) {
                    if (cancel.get()) throw MediaBridgeException("CANCELLED", "已取消")
                    val read = input.read(buffer)
                    if (read < 0) break
                    if (read > 0) {
                        if (cancel.get()) throw MediaBridgeException("CANCELLED", "已取消")
                        output.write(buffer, 0, read)
                    }
                }
            }
            output.flush()
            output.close()
            stream = null

            if (cancel.get()) throw MediaBridgeException("CANCELLED", "已取消")
            val (actualName, actualSize) = readBackExport(inserted, displayName, source.length())
            return ExportResult(
                contentUri = inserted.toString(),
                displayName = actualName,
                visiblePath = "$TARGET_SUBDIR/$actualName",
                sizeBytes = actualSize
            )
        } catch (e: Exception) {
            runCatching { stream?.close() }
            stream = null
            val pendingUri = createdUri
            if (pendingUri != null) {
                runCatching { resolver.delete(pendingUri, null, null) }
            }
            throw when (e) {
                is MediaBridgeException -> e
                else -> MediaBridgeException(
                    "EXPORT_FAILED",
                    "导出失败: ${e.message ?: e.javaClass.simpleName}",
                    e
                )
            }
        } finally {
            runCatching { stream?.close() }
        }
    }

    fun finalizePreparedExport(contentUri: String): ExportResult? {
        val trimmedUri = contentUri.trim()
        val uri = parseAllowedMediaStoreUri(trimmedUri) ?: return null
        val resolver = context.contentResolver
        var rowFound = false
        var isPending = 0
        var fallbackName = ""
        var fallbackSize = 0L
        try {
            val projection = arrayOf(
                MediaStore.MediaColumns.DISPLAY_NAME,
                MediaStore.MediaColumns.IS_PENDING,
                MediaStore.MediaColumns.SIZE
            )
            resolver.query(uri, projection, null, null, null)?.use { cursor ->
                if (cursor.moveToFirst()) {
                    rowFound = true
                    val nameIndex = cursor.getColumnIndex(MediaStore.MediaColumns.DISPLAY_NAME)
                    if (nameIndex >= 0 && !cursor.isNull(nameIndex)) {
                        fallbackName = cursor.getString(nameIndex) ?: ""
                    }
                    val pendingIndex = cursor.getColumnIndex(MediaStore.MediaColumns.IS_PENDING)
                    if (pendingIndex >= 0 && !cursor.isNull(pendingIndex)) {
                        isPending = cursor.getInt(pendingIndex)
                    }
                    val sizeIndex = cursor.getColumnIndex(MediaStore.MediaColumns.SIZE)
                    if (sizeIndex >= 0 && !cursor.isNull(sizeIndex)) {
                        fallbackSize = cursor.getLong(sizeIndex)
                    }
                }
            }
        } catch (_: SecurityException) {
            return null
        } catch (_: IllegalArgumentException) {
            return null
        } catch (e: Exception) {
            throw MediaBridgeException(
                "EXPORT_VERIFY_FAILED",
                "查询待发布文件失败: ${e.message ?: e.javaClass.simpleName}",
                e
            )
        }
        if (!rowFound) return null
        var justPublished = false
        if (isPending != 0) {
            val publishValues = ContentValues().apply {
                put(MediaStore.MediaColumns.IS_PENDING, 0)
            }
            val updated = resolver.update(uri, publishValues, null, null)
            if (updated <= 0) {
                throw MediaBridgeException("EXPORT_FAILED", "发布导出文件失败")
            }
            justPublished = true
        }
        val verifiedSize = verifyPublishedReadable(uri)
        if (verifiedSize == null) {
            if (justPublished) {
                throw MediaBridgeException("EXPORT_VERIFY_FAILED", "文件已发布但回查暂时失败")
            }
            return null
        }
        val (actualName, actualSize) = readBackExport(
            uri,
            fallbackName,
            if (verifiedSize > 0L) verifiedSize else fallbackSize
        )
        return ExportResult(
            contentUri = trimmedUri,
            displayName = actualName,
            visiblePath = "$TARGET_SUBDIR/$actualName",
            sizeBytes = actualSize
        )
    }

    private fun verifyPublishedReadable(uri: Uri): Long? {
        val descriptor = try {
            context.contentResolver.openAssetFileDescriptor(uri, "r")
        } catch (_: FileNotFoundException) {
            return null
        } catch (e: Exception) {
            throw MediaBridgeException(
                "EXPORT_VERIFY_FAILED",
                "校验导出文件失败: ${e.message ?: e.javaClass.simpleName}",
                e
            )
        } ?: return null
        return try {
            descriptor.use { afd ->
                val length = afd.length
                val statSize = runCatching { afd.parcelFileDescriptor.statSize }.getOrDefault(-1L)
                when {
                    length > 0L -> length
                    statSize > 0L -> statSize
                    else -> null
                }
            }
        } catch (e: Exception) {
            throw MediaBridgeException(
                "EXPORT_VERIFY_FAILED",
                "校验导出文件失败: ${e.message ?: e.javaClass.simpleName}",
                e
            )
        }
    }

    fun discardPendingExport(contentUri: String): Boolean {
        val uri = parseAllowedMediaStoreUri(contentUri) ?: return false
        val resolver = context.contentResolver
        var rowFound = false
        var isPending = 0
        try {
            val projection = arrayOf(MediaStore.MediaColumns.IS_PENDING)
            resolver.query(uri, projection, null, null, null)?.use { cursor ->
                if (cursor.moveToFirst()) {
                    rowFound = true
                    val pendingIndex = cursor.getColumnIndex(MediaStore.MediaColumns.IS_PENDING)
                    if (pendingIndex >= 0 && !cursor.isNull(pendingIndex)) {
                        isPending = cursor.getInt(pendingIndex)
                    }
                }
            }
        } catch (_: Exception) {
            return false
        }
        if (!rowFound || isPending == 0) return false
        return runCatching { resolver.delete(uri, null, null) > 0 }.getOrDefault(false)
    }

    fun exportToDownloads(
        source: File,
        rawStem: String,
        rawExt: String,
        mimeType: String,
        autoNumber: Boolean,
        cancel: AtomicBoolean
    ): ExportResult {
        val prepared = prepareExportToDownloads(
            source = source,
            rawStem = rawStem,
            rawExt = rawExt,
            mimeType = mimeType,
            autoNumber = autoNumber,
            cancel = cancel
        )
        var finalized = false
        try {
            if (cancel.get()) throw MediaBridgeException("CANCELLED", "已取消")
            val result = finalizePreparedExport(prepared.contentUri)
                ?: throw MediaBridgeException("EXPORT_FAILED", "发布导出文件失败")
            finalized = true
            return result
        } catch (e: Exception) {
            if (!finalized) {
                runCatching { discardPendingExport(prepared.contentUri) }
            }
            throw when (e) {
                is MediaBridgeException -> e
                else -> MediaBridgeException(
                    "EXPORT_FAILED",
                    "导出失败: ${e.message ?: e.javaClass.simpleName}",
                    e
                )
            }
        }
    }

    /**
     * Returns (exists, sizeBytes). Rejects pending/invisible rows and verifies the underlying
     * file is actually readable so externally deleted ghost entries are reported as missing.
     */
    fun mediaExists(contentUri: String): Pair<Boolean, Long> {
        val uri = parseAllowedMediaStoreUri(contentUri) ?: return false to 0L
        val resolver = context.contentResolver
        return try {
            val projection = arrayOf(
                MediaStore.MediaColumns.IS_PENDING,
                MediaStore.MediaColumns.SIZE
            )
            var rowFound = false
            var isPending = false
            var queriedSize = -1L
            resolver.query(uri, projection, null, null, null)?.use { cursor ->
                if (cursor.moveToFirst()) {
                    rowFound = true
                    val pendingIndex = cursor.getColumnIndex(MediaStore.MediaColumns.IS_PENDING)
                    if (pendingIndex >= 0 && !cursor.isNull(pendingIndex)) {
                        isPending = cursor.getInt(pendingIndex) != 0
                    }
                    val sizeIndex = cursor.getColumnIndex(MediaStore.MediaColumns.SIZE)
                    if (sizeIndex >= 0 && !cursor.isNull(sizeIndex)) {
                        queriedSize = cursor.getLong(sizeIndex)
                    }
                }
            }
            if (!rowFound || isPending) {
                false to 0L
            } else {
                val descriptor = runCatching { resolver.openAssetFileDescriptor(uri, "r") }.getOrNull()
                    ?: return false to 0L
                var realSize = -1L
                descriptor.use { afd ->
                    val length = afd.length
                    val statSize = runCatching { afd.parcelFileDescriptor.statSize }.getOrDefault(-1L)
                    realSize = when {
                        length > 0L -> length
                        statSize > 0L -> statSize
                        else -> -1L
                    }
                }
                val effectiveSize = if (realSize > 0L) realSize else queriedSize
                if (effectiveSize > 0L) true to effectiveSize else false to 0L
            }
        } catch (e: Exception) {
            false to 0L
        }
    }

    fun openMedia(activity: Activity, contentUri: String, mimeType: String?) {
        val trimmedUri = contentUri.trim()
        val uri = runCatching { Uri.parse(trimmedUri) }.getOrElse {
            throw MediaBridgeException("OPEN_FAILED", "无效的媒体地址", it)
        }
        if (!isAllowedMediaStoreUriParts(uri.scheme, uri.authority)) {
            throw MediaBridgeException("OPEN_FAILED", "拒绝打开非 MediaStore 来源的媒体地址")
        }
        // Prefer ContentResolver MIME type to prevent spoofing via caller-supplied mimeType.
        val resolverMime = runCatching { context.contentResolver.getType(uri) }
            .getOrNull()
            ?.trim()
            ?.takeIf { it.isNotEmpty() }
        val fallbackExt = queryDisplayName(uri)
            ?.substringAfterLast('.', "")
            ?.takeIf { it.isNotEmpty() }
            ?: trimmedUri.substringAfterLast('.', "")
        val resolvedMime = resolveOpenMimeType(resolverMime, mimeType, fallbackExt)
            ?: throw MediaBridgeException("OPEN_FAILED", "不支持打开该文件类型")
        val intent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, resolvedMime)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        try {
            activity.startActivity(intent)
        } catch (e: ActivityNotFoundException) {
            throw MediaBridgeException("OPEN_FAILED", "未找到可打开该文件的应用")
        } catch (e: Exception) {
            throw MediaBridgeException(
                "OPEN_FAILED",
                "打开媒体文件失败: ${e.message ?: e.javaClass.simpleName}",
                e
            )
        }
    }

    private fun queryDisplayName(uri: Uri): String? = runCatching {
        context.contentResolver.query(
            uri,
            arrayOf(MediaStore.MediaColumns.DISPLAY_NAME),
            null,
            null,
            null
        )?.use { cursor ->
            if (cursor.moveToFirst()) {
                val idx = cursor.getColumnIndex(MediaStore.MediaColumns.DISPLAY_NAME)
                if (idx >= 0 && !cursor.isNull(idx)) cursor.getString(idx) else null
            } else {
                null
            }
        }
    }.getOrNull()

    private fun existsDisplayName(displayName: String): Boolean {
        val selection = "${MediaStore.MediaColumns.DISPLAY_NAME} = ? AND (" +
            "${MediaStore.MediaColumns.RELATIVE_PATH} = ? OR " +
            "${MediaStore.MediaColumns.RELATIVE_PATH} = ?)"
        val selectionArgs = arrayOf(displayName, TARGET_SUBDIR_WITH_SLASH, TARGET_SUBDIR)
        // Include IS_PENDING=1 rows so concurrent two-phase exports never collide.
        val queryUri = MediaStore.setIncludePending(MediaStore.Downloads.EXTERNAL_CONTENT_URI)
        return context.contentResolver.query(
            queryUri,
            arrayOf(MediaStore.MediaColumns._ID),
            selection,
            selectionArgs,
            null
        )?.use { cursor -> cursor.moveToFirst() } ?: false
    }

    private fun readBackExport(
        uri: Uri,
        fallbackName: String,
        fallbackSize: Long
    ): Pair<String, Long> {
        var actualName = fallbackName
        var actualSize = -1L
        try {
            val projection = arrayOf(
                MediaStore.MediaColumns.DISPLAY_NAME,
                MediaStore.MediaColumns.RELATIVE_PATH,
                MediaStore.MediaColumns.SIZE
            )
            context.contentResolver.query(uri, projection, null, null, null)?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val nameIndex = cursor.getColumnIndex(MediaStore.MediaColumns.DISPLAY_NAME)
                    if (nameIndex >= 0 && !cursor.isNull(nameIndex)) {
                        val queriedName = cursor.getString(nameIndex)
                        if (!queriedName.isNullOrEmpty()) actualName = queriedName
                    }
                    val sizeIndex = cursor.getColumnIndex(MediaStore.MediaColumns.SIZE)
                    if (sizeIndex >= 0 && !cursor.isNull(sizeIndex)) {
                        val queriedSize = cursor.getLong(sizeIndex)
                        if (queriedSize > 0L) actualSize = queriedSize
                    }
                }
            }
        } catch (_: Exception) {
        }
        if (actualSize <= 0L) {
            val length = runCatching {
                context.contentResolver.openAssetFileDescriptor(uri, "r")?.use { it.length } ?: -1L
            }.getOrDefault(-1L)
            if (length > 0L) actualSize = length
        }
        if (actualSize <= 0L) {
            val statSize = runCatching {
                context.contentResolver.openFileDescriptor(uri, "r")?.use { it.statSize } ?: -1L
            }.getOrDefault(-1L)
            if (statSize > 0L) actualSize = statSize
        }
        if (actualSize <= 0L) actualSize = fallbackSize
        return actualName to actualSize
    }
}
