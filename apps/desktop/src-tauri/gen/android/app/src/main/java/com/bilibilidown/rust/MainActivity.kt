package com.bilibilidown.rust

import android.content.Intent
import android.os.Bundle
import androidx.activity.enableEdgeToEdge

class MainActivity : TauriActivity() {
  private var shareIntentConsumed = false

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    shareIntentConsumed = savedInstanceState?.getBoolean(STATE_SHARE_CONSUMED, false) ?: false
    if (!shareIntentConsumed) {
      shareIntentConsumed = ShareIntentBridge.captureIntent(intent)
    }
  }

  override fun onResume() {
    super.onResume()
    DownloadForegroundService.resetTimeout()
  }

  override fun onSaveInstanceState(outState: Bundle) {
    outState.putBoolean(STATE_SHARE_CONSUMED, shareIntentConsumed)
    super.onSaveInstanceState(outState)
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    setIntent(intent)
    val captured = ShareIntentBridge.captureIntent(intent)
    if (captured) {
      shareIntentConsumed = true
      MediaPlugin.notifyPendingShareUpdated()
    }
  }

  private companion object {
    const val STATE_SHARE_CONSUMED = "com.bilibilidown.rust.STATE_SHARE_CONSUMED"
  }
}
