package com.bilibilidown.rust

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import androidx.activity.enableEdgeToEdge
import java.lang.ref.WeakReference

class MainActivity : TauriActivity() {
  private var shareIntentConsumed = false

  override fun onCreate(savedInstanceState: Bundle?) {
    currentActivityRef = WeakReference(this)
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    shareIntentConsumed = savedInstanceState?.getBoolean(STATE_SHARE_CONSUMED, false) ?: false
    if (!shareIntentConsumed) {
      val captured = ShareIntentBridge.captureIntent(intent)
      if (captured) {
        shareIntentConsumed = true
        MediaPlugin.notifyPendingShareUpdated()
      }
    }
  }

  override fun onResume() {
    super.onResume()
    currentActivityRef = WeakReference(this)
    DownloadForegroundService.resetTimeout()
  }

  override fun onDestroy() {
    if (currentActivityRef?.get() === this) {
      currentActivityRef = null
    }
    super.onDestroy()
  }

  override fun onSaveInstanceState(outState: Bundle) {
    outState.putBoolean(STATE_SHARE_CONSUMED, shareIntentConsumed)
    super.onSaveInstanceState(outState)
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    currentActivityRef = WeakReference(this)
    setIntent(intent)
    val captured = ShareIntentBridge.captureIntent(intent)
    if (captured) {
      shareIntentConsumed = true
      MediaPlugin.notifyPendingShareUpdated()
    }
  }

  companion object {
    @Volatile
    private var currentActivityRef: WeakReference<Activity>? = null

    fun currentActivity(): Activity? {
      val activity = currentActivityRef?.get() ?: return null
      if (activity.isFinishing || activity.isDestroyed) return null
      return activity
    }

    private const val STATE_SHARE_CONSUMED = "com.bilibilidown.rust.STATE_SHARE_CONSUMED"
  }
}
