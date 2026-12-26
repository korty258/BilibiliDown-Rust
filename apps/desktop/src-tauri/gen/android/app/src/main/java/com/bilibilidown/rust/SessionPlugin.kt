package com.bilibilidown.rust

import android.app.Activity
import android.content.Context
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException

@TauriPlugin
class SessionPlugin(activity: Activity) : Plugin(activity) {
    private val appContext: Context = activity.applicationContext ?: activity
    private val vault = SessionVault(appContext)

    companion object {
        // Process-scoped executor: Tauri's PluginManager is a singleton, so Activity
        // recreation must not shut down the shared session I/O pool.
        private val io: ExecutorService = Executors.newSingleThreadExecutor()
    }

    @Command
    fun readSession(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        executeOrReject(invoke, "Session service unavailable") {
            try {
                val loaded = vault.loadWithStatus()
                val result = JSObject().apply {
                    put("value", loaded.value ?: "")
                    put("recovered", loaded.recovered)
                    if (!loaded.notice.isNullOrBlank()) {
                        put("notice", loaded.notice)
                    }
                }
                runCatching { invoke.resolve(result) }
            } catch (_: Exception) {
                runCatching { invoke.reject("Failed to load session") }
            }
        }
    }

    @Command
    fun saveSession(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        executeOrReject(invoke, "Session service unavailable") {
            try {
                val args = invoke.parseArgs(SaveArgs::class.java)
                vault.save(args.value)
                runCatching { invoke.resolve() }
            } catch (_: Exception) {
                runCatching { invoke.reject("Failed to save session") }
            }
        }
    }

    @Command
    fun clearSession(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        executeOrReject(invoke, "Session service unavailable") {
            try {
                vault.clear()
                runCatching { invoke.resolve() }
            } catch (_: Exception) {
                runCatching { invoke.reject("Failed to clear session") }
            }
        }
    }

    private fun executeOrReject(invoke: Invoke, rejectMessage: String, task: () -> Unit) {
        try {
            io.execute(task)
        } catch (_: RejectedExecutionException) {
            runCatching { invoke.reject(rejectMessage) }
        }
    }
}

@InvokeArg
class SaveArgs {
    lateinit var value: String
}
