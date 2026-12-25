package com.bilibilidown.rust

import android.content.Context
import android.content.Intent
import java.util.concurrent.atomic.AtomicReference

object ShareIntentBridge {
    const val MAX_SHARE_LENGTH = 4096

    private const val EXTRA_CONSUMED = "com.bilibilidown.rust.EXTRA_SHARE_CONSUMED"

    private val pending = AtomicReference<String?>(null)

    fun normalizeSharedText(raw: CharSequence?): String? {
        if (raw == null) return null
        val trimmed = raw.toString().trim()
        if (trimmed.isEmpty()) return null
        if (trimmed.length <= MAX_SHARE_LENGTH) return trimmed
        var end = MAX_SHARE_LENGTH
        if (Character.isHighSurrogate(trimmed[end - 1])) {
            end -= 1
        }
        return trimmed.substring(0, end)
    }

    fun captureIntent(
        intent: Intent?,
        @Suppress("UNUSED_PARAMETER") context: Context? = null
    ): Boolean {
        if (intent == null) return false
        if (intent.action != Intent.ACTION_SEND) return false
        val mimeType = intent.type
        if (mimeType != null && !mimeType.startsWith("text/")) return false
        if (intent.getBooleanExtra(EXTRA_CONSUMED, false)) return false
        // Read only in-memory text fields; never call item.coerceToText(context)
        // which can synchronously open arbitrary content:// streams (ANR/OOM/FileProvider leak).
        val raw = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)
            ?: intent.getCharSequenceExtra(Intent.EXTRA_SUBJECT)
            ?: intent.clipData?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.text
        val normalized = normalizeSharedText(raw) ?: return false
        pending.set(normalized)
        intent.putExtra(EXTRA_CONSUMED, true)
        return true
    }

    fun takePending(): String? = pending.getAndSet(null)

    fun setPendingForTest(raw: CharSequence?) {
        pending.set(normalizeSharedText(raw))
    }

    fun peekPendingForTest(): String? = pending.get()
}
