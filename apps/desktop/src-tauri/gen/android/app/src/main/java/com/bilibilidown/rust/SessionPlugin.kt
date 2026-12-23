package com.bilibilidown.rust

import android.app.Activity
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors

@TauriPlugin
class SessionPlugin(activity: Activity) : Plugin(activity) {
    private val io: ExecutorService = Executors.newSingleThreadExecutor()
    private val vault = SessionVault(activity)

    override fun onDestroy(activity: androidx.appcompat.app.AppCompatActivity) { io.shutdown() }

    @Command
    fun readSession(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        io.execute {
            try {
                val result = JSObject().apply { put("value", vault.load() ?: "") }
                invoke.resolve(result)
            } catch (e: Exception) {
                invoke.reject("Failed to load session")
            }
        }
    }

    @Command
    fun saveSession(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        io.execute {
            try {
                val args = invoke.parseArgs(SaveArgs::class.java)
                vault.save(args.value)
                invoke.resolve()
            } catch (e: Exception) {
                invoke.reject("Failed to save session")
            }
        }
    }

    @Command
    fun clearSession(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        io.execute {
            try {
                vault.clear()
                invoke.resolve()
            } catch (e: Exception) {
                invoke.reject("Failed to clear session")
            }
        }
    }
}

@InvokeArg
class SaveArgs {
    lateinit var value: String
}
