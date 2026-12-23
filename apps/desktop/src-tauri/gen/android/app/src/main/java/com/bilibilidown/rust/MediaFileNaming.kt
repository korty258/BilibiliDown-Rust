package com.bilibilidown.rust

import java.io.File
import java.util.Locale

/**
 * Error carrying a stable machine-readable code for the Rust MediaPlugin bridge.
 */
class MediaBridgeException(
    val code: String,
    override val message: String,
    cause: Throwable? = null
) : Exception(message, cause)

/**
 * Pure Kotlin helpers shared by the native muxer, the MediaStore exporter and JVM tests.
 */
object MediaFileNaming {
    private const val MAX_STEM_LENGTH = 120
    private const val DEFAULT_STEM = "video"
    private val ILLEGAL_NAME_CHARS = charArrayOf('/', '\\', ':', '*', '?', '"', '<', '>', '|')
    private val MULTIPLE_SPACES = Regex(" {2,}")

    fun sanitizeStem(raw: String, fallback: String = DEFAULT_STEM): String {
        val builder = StringBuilder(raw.length)
        for (ch in raw) {
            if (ch.isISOControl() || ch in ILLEGAL_NAME_CHARS) {
                builder.append('_')
            } else {
                builder.append(ch)
            }
        }
        val collapsed = builder.toString().replace(MULTIPLE_SPACES, " ")
        var cleaned = collapsed.trim { it.isWhitespace() || it == '.' }
        cleaned = truncateChars(cleaned, MAX_STEM_LENGTH)
        cleaned = cleaned.trim { it.isWhitespace() || it == '.' }
        return if (cleaned.isEmpty()) fallback else cleaned
    }

    fun normalizeExtension(raw: String): String {
        val trimmed = raw.trim().trimStart('.').lowercase(Locale.ROOT)
        return if (trimmed.isEmpty()) "" else ".$trimmed"
    }

    fun candidateDisplayName(
        stem: String,
        ext: String,
        attempt: Int,
        nowMs: Long,
        uniqueSuffix: String
    ): String = when (attempt) {
        0 -> "$stem$ext"
        in 1..99 -> String.format(Locale.US, "%s(%02d)%s", stem, attempt, ext)
        100 -> "${stem}_${nowMs}${ext}"
        else -> "${stem}_${uniqueSuffix}${ext}"
    }

    /**
     * Canonical-path containment check. Resolves ".." and symlinks so a path can never escape the
     * app-private roots supplied by the plugin.
     */
    fun isPathWithinAllowedRoots(target: File, allowedRoots: List<File>): Boolean {
        val targetCanonical = runCatching { target.canonicalFile }.getOrNull() ?: return false
        val targetPath = targetCanonical.path
        for (root in allowedRoots) {
            val rootCanonical = runCatching { root.canonicalFile }.getOrNull() ?: continue
            val rootPath = rootCanonical.path
            if (targetPath == rootPath) return true
            val prefix = if (rootPath.endsWith(File.separator)) {
                rootPath
            } else {
                rootPath + File.separator
            }
            if (targetPath.startsWith(prefix)) return true
        }
        return false
    }

    fun inferMimeType(extension: String): String = when (normalizeExtension(extension)) {
        ".mp4" -> "video/mp4"
        ".m4a" -> "audio/mp4"
        ".flac" -> "audio/flac"
        ".mp3" -> "audio/mpeg"
        ".jpg", ".jpeg" -> "image/jpeg"
        ".png" -> "image/png"
        ".webp" -> "image/webp"
        ".srt", ".ass" -> "text/plain"
        else -> "application/octet-stream"
    }

    private fun truncateChars(value: String, maxChars: Int): String {
        if (value.length <= maxChars) return value
        var end = maxChars
        if (end > 0 && Character.isHighSurrogate(value[end - 1])) {
            end -= 1
        }
        return value.substring(0, end)
    }
}
