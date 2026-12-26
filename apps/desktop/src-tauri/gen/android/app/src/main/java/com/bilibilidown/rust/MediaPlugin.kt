package com.bilibilidown.rust

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.os.Looper
import androidx.appcompat.app.AppCompatActivity
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File
import java.lang.ref.WeakReference
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

private const val PRE_CANCEL_TTL_MS = 5 * 60 * 1000L
private const val NOTIFICATION_PERMISSION_ALIAS = "notifications"
private const val NOTIFICATION_PERMISSION_PREFS = "download_notification_permission"
private const val KEY_NOTIFICATION_PERMISSION_REQUESTED =
    "post_notifications_requested"

private data class MuxVideoAudioRequest(
    val jobId: String,
    val videoPath: String,
    val audioPath: String,
    val outputPath: String
)

private data class RemuxSingleRequest(
    val jobId: String,
    val inputPath: String,
    val outputPath: String,
    val audioOnly: Boolean
)

private data class ConcatSegmentsRequest(
    val jobId: String,
    val segmentPaths: Array<String>,
    val outputPath: String
)

private data class ExportToDownloadsRequest(
    val jobId: String,
    val sourcePath: String,
    val stem: String,
    val extension: String,
    val mimeType: String,
    val autoNumber: Boolean
)

private data class CancelJobRequest(val jobId: String)
private data class MediaExistsRequest(val contentUri: String)
private data class OpenMediaRequest(val contentUri: String, val mimeType: String?)

private fun requiredNonBlank(value: String?, name: String): String {
    if (value.isNullOrBlank()) throw IllegalArgumentException("missing $name")
    return value
}

private fun requiredString(value: String?, name: String): String {
    if (value == null) throw IllegalArgumentException("missing $name")
    return value
}

private fun muxSuccess(sizeBytes: Long): JSObject = JSObject().apply {
    put("ok", true)
    put("sizeBytes", sizeBytes)
    put("code", "")
    put("message", "")
}

private fun muxFailure(error: MediaBridgeException): JSObject = JSObject().apply {
    put("ok", false)
    put("sizeBytes", 0L)
    put("code", error.code)
    put("message", error.message)
}

private fun exportSuccess(result: ExportResult): JSObject = JSObject().apply {
    put("ok", true)
    put("contentUri", result.contentUri)
    put("displayName", result.displayName)
    put("visiblePath", result.visiblePath)
    put("sizeBytes", result.sizeBytes)
    put("code", "")
    put("message", "")
}

private fun exportFailure(error: MediaBridgeException): JSObject = JSObject().apply {
    put("ok", false)
    put("contentUri", "")
    put("displayName", "")
    put("visiblePath", "")
    put("sizeBytes", 0L)
    put("code", error.code)
    put("message", error.message)
}

private fun openMediaResult(ok: Boolean, code: String, message: String): JSObject =
    JSObject().apply {
        put("ok", ok)
        put("code", code)
        put("message", message)
    }

@TauriPlugin(
    permissions = [
        Permission(
            strings = [Manifest.permission.POST_NOTIFICATIONS],
            alias = NOTIFICATION_PERMISSION_ALIAS
        )
    ]
)
class MediaPlugin(activity: Activity) : Plugin(activity) {
    private val appContext: Context = activity.applicationContext ?: activity
    private val exporter = MediaStoreExporter(appContext)

    init {
        activeInstance = WeakReference(this)
    }

    override fun onDestroy(activity: AppCompatActivity) {
        // PluginManager and its executors are process-scoped singletons in Tauri 2 Android.
        // Do not shut down pools, cancel background download jobs, or terminate pending-share
        // waiters when an Activity instance is destroyed during rotation or recreation.
    }

    @Command
    fun takePendingShare(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val text = ShareIntentBridge.takePending()
        invoke.resolve(JSObject().apply {
            put("text", text ?: "")
        })
    }

    @Command
    fun waitPendingShare(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val sinceSeq = try {
            invoke.parseArgs(WaitPendingShareArgs::class.java).sinceSeq
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        synchronized(pendingShareLock) {
            val current = pendingShareSeq.get()
            if (current > sinceSeq) {
                runCatching {
                    invoke.resolve(JSObject().apply {
                        put("seq", current)
                        put("cancelled", false)
                    })
                }
            } else {
                pendingShareWaiters.add(invoke)
            }
        }
    }

    companion object {
        private val workPool: ExecutorService = Executors.newFixedThreadPool(4)
        private val lightPool: ExecutorService = Executors.newFixedThreadPool(2)
        private val jobs = ConcurrentHashMap<String, AtomicBoolean>()
        private val preCancelledJobs = HashMap<String, Long>()
        private val jobLock = Any()

        @Volatile
        private var activeInstance: WeakReference<MediaPlugin>? = null
        private val pendingShareSeq = AtomicLong(0L)
        private val pendingShareLock = Any()
        private val pendingShareWaiters = ArrayList<Invoke>()

        internal fun buildAllowedRoots(
            dataDir: File?,
            filesDir: File?,
            cacheDir: File?
        ): List<File> = listOfNotNull(
            dataDir?.let { File(it, "downloads") },
            filesDir?.let { File(it, "downloads") },
            cacheDir
        ).distinct()

        fun notifyPendingShareUpdated() {
            val nextSeq: Long
            val waiters: List<Invoke>
            synchronized(pendingShareLock) {
                nextSeq = pendingShareSeq.incrementAndGet()
                waiters = if (pendingShareWaiters.isEmpty()) {
                    emptyList()
                } else {
                    ArrayList(pendingShareWaiters).also { pendingShareWaiters.clear() }
                }
            }
            for (waiter in waiters) {
                runCatching {
                    waiter.resolve(JSObject().apply {
                        put("seq", nextSeq)
                        put("cancelled", false)
                    })
                }
            }
            runCatching {
                activeInstance?.get()?.trigger("pending-share-updated", JSObject())
            }
        }
    }

    @Command
    fun muxVideoAudio(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val request = try {
            val args = invoke.parseArgs(MuxVideoAudioArgs::class.java)
            MuxVideoAudioRequest(
                jobId = requiredNonBlank(args.jobId, "jobId"),
                videoPath = requiredNonBlank(args.videoPath, "videoPath"),
                audioPath = requiredNonBlank(args.audioPath, "audioPath"),
                outputPath = requiredNonBlank(args.outputPath, "outputPath")
            )
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        submitJob(invoke, request.jobId, ::muxFailure) { cancel ->
            val videoFile = validatePath(request.videoPath)
            val audioFile = validatePath(request.audioPath)
            val outputFile = validatePath(request.outputPath)
            muxSuccess(NativeMediaMuxer.muxVideoAudio(videoFile, audioFile, outputFile, cancel))
        }
    }

    @Command
    fun remuxSingle(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val request = try {
            val args = invoke.parseArgs(RemuxSingleArgs::class.java)
            RemuxSingleRequest(
                jobId = requiredNonBlank(args.jobId, "jobId"),
                inputPath = requiredNonBlank(args.inputPath, "inputPath"),
                outputPath = requiredNonBlank(args.outputPath, "outputPath"),
                audioOnly = args.audioOnly
            )
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        submitJob(invoke, request.jobId, ::muxFailure) { cancel ->
            val inputFile = validatePath(request.inputPath)
            val outputFile = validatePath(request.outputPath)
            muxSuccess(
                NativeMediaMuxer.remuxSingle(
                    inputFile,
                    outputFile,
                    request.audioOnly,
                    cancel
                )
            )
        }
    }

    @Command
    fun concatSegments(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val request = try {
            val args = invoke.parseArgs(ConcatSegmentsArgs::class.java)
            ConcatSegmentsRequest(
                jobId = requiredNonBlank(args.jobId, "jobId"),
                segmentPaths = args.segmentPaths
                    ?: throw IllegalArgumentException("missing segmentPaths"),
                outputPath = requiredNonBlank(args.outputPath, "outputPath")
            )
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        submitJob(invoke, request.jobId, ::muxFailure) { cancel ->
            if (request.segmentPaths.isEmpty()) {
                throw MediaBridgeException("INVALID_INPUT", "分段列表为空")
            }
            val segmentFiles = request.segmentPaths.map { validatePath(it) }
            val outputFile = validatePath(request.outputPath)
            muxSuccess(NativeMediaMuxer.concatSegments(segmentFiles, outputFile, cancel))
        }
    }

    @Command
    fun exportToDownloads(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val request = try {
            val args = invoke.parseArgs(ExportToDownloadsArgs::class.java)
            ExportToDownloadsRequest(
                jobId = requiredNonBlank(args.jobId, "jobId"),
                sourcePath = requiredNonBlank(args.sourcePath, "sourcePath"),
                stem = requiredString(args.stem, "stem"),
                extension = requiredString(args.extension, "extension"),
                mimeType = args.mimeType ?: "",
                autoNumber = args.autoNumber
            )
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        submitJob(invoke, request.jobId, ::exportFailure) { cancel ->
            val sourceFile = validatePath(request.sourcePath)
            val result = exporter.exportToDownloads(
                source = sourceFile,
                rawStem = request.stem,
                rawExt = request.extension,
                mimeType = request.mimeType,
                autoNumber = request.autoNumber,
                cancel = cancel
            )
            exportSuccess(result)
        }
    }

    @Command
    fun prepareExportToDownloads(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val request = try {
            val args = invoke.parseArgs(ExportToDownloadsArgs::class.java)
            ExportToDownloadsRequest(
                jobId = requiredNonBlank(args.jobId, "jobId"),
                sourcePath = requiredNonBlank(args.sourcePath, "sourcePath"),
                stem = requiredString(args.stem, "stem"),
                extension = requiredString(args.extension, "extension"),
                mimeType = args.mimeType ?: "",
                autoNumber = args.autoNumber
            )
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        submitJob(invoke, request.jobId, ::exportFailure) { cancel ->
            val sourceFile = validatePath(request.sourcePath)
            val result = exporter.prepareExportToDownloads(
                source = sourceFile,
                rawStem = request.stem,
                rawExt = request.extension,
                mimeType = request.mimeType,
                autoNumber = request.autoNumber,
                cancel = cancel
            )
            exportSuccess(result)
        }
    }

    @Command
    fun finalizePreparedExport(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val contentUri = try {
            val args = invoke.parseArgs(FinalizeExportArgs::class.java)
            requiredNonBlank(args.contentUri, "contentUri")
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        val respond: (JSObject) -> Unit = { result ->
            runCatching { invoke.resolve(result) }
        }
        try {
            lightPool.execute {
                val result = try {
                    val finalized = exporter.finalizePreparedExport(contentUri)
                    if (finalized != null) {
                        exportSuccess(finalized)
                    } else {
                        exportFailure(
                            MediaBridgeException("NOT_FOUND", "待发布文件不存在")
                        )
                    }
                } catch (e: MediaBridgeException) {
                    exportFailure(e)
                } catch (e: Exception) {
                    exportFailure(
                        MediaBridgeException(
                            "EXPORT_FAILED",
                            e.message ?: "发布导出文件失败",
                            e
                        )
                    )
                }
                respond(result)
            }
        } catch (e: RejectedExecutionException) {
            respond(
                exportFailure(
                    MediaBridgeException(
                        "EXPORT_FAILED",
                        e.message ?: "发布导出文件失败",
                        e
                    )
                )
            )
        }
    }

    @Command
    fun discardPendingExport(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val contentUri = try {
            val args = invoke.parseArgs(DiscardPendingExportArgs::class.java)
            requiredNonBlank(args.contentUri, "contentUri")
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        val respond: (JSObject) -> Unit = { result ->
            runCatching { invoke.resolve(result) }
        }
        try {
            lightPool.execute {
                val deleted = exporter.discardPendingExport(contentUri)
                respond(JSObject().apply {
                    put("ok", true)
                    put("deleted", deleted)
                })
            }
        } catch (_: RejectedExecutionException) {
            respond(JSObject().apply {
                put("ok", true)
                put("deleted", false)
            })
        }
    }

    @Command
    fun cancelJob(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val request = try {
            val args = invoke.parseArgs(CancelJobArgs::class.java)
            CancelJobRequest(requiredNonBlank(args.jobId, "jobId"))
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        markCancelled(request.jobId)
        invoke.resolve(JSObject().apply { put("ok", true) })
    }

    @Command
    fun mediaExists(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val request = try {
            val args = invoke.parseArgs(MediaExistsArgs::class.java)
            MediaExistsRequest(requiredNonBlank(args.contentUri, "contentUri"))
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        try {
            lightPool.execute {
                val (exists, sizeBytes) = try {
                    exporter.mediaExists(request.contentUri)
                } catch (_: Exception) {
                    false to 0L
                }
                runCatching {
                    invoke.resolve(JSObject().apply {
                        put("exists", exists)
                        put("sizeBytes", sizeBytes)
                    })
                }
            }
        } catch (e: RejectedExecutionException) {
            runCatching {
                invoke.resolve(JSObject().apply {
                    put("exists", false)
                    put("sizeBytes", 0L)
                })
            }
        }
    }

    @Command
    fun openMedia(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val request = try {
            val args = invoke.parseArgs(OpenMediaArgs::class.java)
            OpenMediaRequest(
                contentUri = requiredNonBlank(args.contentUri, "contentUri"),
                mimeType = args.mimeType
            )
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        val respond: (JSObject) -> Unit = { result ->
            runCatching { invoke.resolve(result) }
        }
        val liveActivity = MainActivity.currentActivity()
        if (liveActivity == null) {
            respond(openMediaResult(false, "OPEN_FAILED", "当前界面不可用"))
            return
        }
        try {
            liveActivity.runOnUiThread {
                val target = MainActivity.currentActivity()
                try {
                    if (target == null || target.isFinishing || target.isDestroyed) {
                        respond(openMediaResult(false, "OPEN_FAILED", "当前界面不可用"))
                    } else {
                        exporter.openMedia(target, request.contentUri, request.mimeType)
                        respond(openMediaResult(true, "", ""))
                    }
                } catch (e: MediaBridgeException) {
                    respond(openMediaResult(false, e.code, e.message))
                } catch (e: Exception) {
                    respond(
                        openMediaResult(
                            false,
                            "OPEN_FAILED",
                            "打开媒体文件失败: ${e.message ?: e.javaClass.simpleName}"
                        )
                    )
                }
            }
        } catch (e: Exception) {
            respond(
                openMediaResult(
                    false,
                    "OPEN_FAILED",
                    "无法打开媒体文件: ${e.message ?: e.javaClass.simpleName}"
                )
            )
        }
    }

    @Command
    fun syncDownloadNotification(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val (state, userInitiated) = try {
            val args = invoke.parseArgs(SyncDownloadNotificationArgs::class.java)
            ProgressNotificationState(
                activeCount = args.activeCount,
                title = args.title ?: "",
                stageLabel = args.stageLabel ?: "",
                progressPercent = args.progressPercent,
                indeterminate = args.indeterminate,
                speedBytesPerSec = args.speedBytesPerSec
            ) to args.userInitiated
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        val result = runCatching {
            DownloadForegroundService.startOrUpdate(appContext, state, userInitiated)
        }.getOrElse { e ->
            FgsSyncResult(
                ok = false,
                foregroundActive = DownloadForegroundService.running.get(),
                notificationEnabled = runCatching {
                    DownloadNotificationHelper.hasNotificationPermission(appContext)
                }.getOrDefault(false),
                code = "INTERNAL_ERROR",
                message = e.message ?: e.javaClass.simpleName
            )
        }
        invoke.resolve(JSObject().apply {
            put("ok", result.ok)
            put("foregroundActive", result.foregroundActive)
            put("notificationEnabled", result.notificationEnabled)
            put("code", result.code)
            put("message", result.message)
        })
    }

    @Command
    fun postDownloadEvent(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val args = try {
            val parsed = invoke.parseArgs(PostDownloadEventArgs::class.java)
            PostDownloadEventData(
                eventId = requiredNonBlank(parsed.eventId, "eventId"),
                title = requiredString(parsed.title, "title"),
                text = requiredString(parsed.text, "text"),
                isError = parsed.isError
            )
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        val result = runCatching {
            DownloadNotificationHelper.postEventNotification(
                appContext,
                args.eventId,
                args.title,
                args.text,
                args.isError
            )
        }
        invoke.resolve(JSObject().apply {
            put("ok", result.isSuccess)
            put("posted", result.getOrDefault(false))
        })
    }

    @Command
    fun getNotificationStatus(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val granted = runCatching {
            DownloadNotificationHelper.hasNotificationPermission(appContext)
        }.getOrDefault(false)
        invoke.resolve(JSObject().apply {
            put("granted", granted)
            put("foregroundRunning", DownloadForegroundService.running.get())
            put("sdkInt", Build.VERSION.SDK_INT)
            put(
                "requiresRuntimePermission",
                Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU
            )
        })
    }

    @Command
    fun requestNotificationPermission(invoke: Invoke) {
        if (invoke.isContextual) return invoke.reject("Native access only")
        val openSettingsIfDenied = try {
            invoke.parseArgs(RequestNotificationPermissionArgs::class.java)
                .openSettingsIfDenied
        } catch (e: Exception) {
            return invoke.reject("Invalid arguments: ${e.message ?: "parse failed"}")
        }
        if (runCatching {
                DownloadNotificationHelper.hasNotificationPermission(appContext)
            }.getOrDefault(false)
        ) {
            resolveNotificationPermission(
                invoke,
                granted = true,
                prompted = false,
                openedSettings = false
            )
            return
        }
        val liveActivity = MainActivity.currentActivity()
        if (liveActivity == null) {
            resolveNotificationPermission(
                invoke,
                granted = false,
                prompted = false,
                openedSettings = false
            )
            return
        }
        val launch = Runnable {
            handleRequestNotificationPermission(invoke, openSettingsIfDenied)
        }
        try {
            if (Looper.myLooper() == Looper.getMainLooper()) {
                launch.run()
            } else {
                liveActivity.runOnUiThread(launch)
            }
        } catch (_: Exception) {
            resolveNotificationPermission(
                invoke,
                granted = false,
                prompted = false,
                openedSettings = false
            )
        }
    }

    @PermissionCallback
    fun notificationPermissionCallback(invoke: Invoke) {
        val openSettingsIfDenied = runCatching {
            invoke.parseArgs(RequestNotificationPermissionArgs::class.java)
                .openSettingsIfDenied
        }.getOrDefault(false)
        val granted = runCatching {
            DownloadNotificationHelper.hasNotificationPermission(appContext)
        }.getOrDefault(false)
        if (granted) {
            notificationPrefs().edit()
                .putBoolean(KEY_NOTIFICATION_PERMISSION_REQUESTED, false)
                .apply()
            resolveNotificationPermission(
                invoke,
                granted = true,
                prompted = true,
                openedSettings = false
            )
            return
        }
        val permission = Manifest.permission.POST_NOTIFICATIONS
        val runtimeGranted =
            Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU ||
                ContextCompat.checkSelfPermission(appContext, permission) ==
                PackageManager.PERMISSION_GRANTED
        val liveActivity = MainActivity.currentActivity()
        val rationale =
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                liveActivity != null &&
                runCatching {
                    ActivityCompat.shouldShowRequestPermissionRationale(
                        liveActivity,
                        permission
                    )
                }.getOrDefault(false)
        val needsSettings = runtimeGranted || !rationale
        val openedSettings = if (openSettingsIfDenied && needsSettings) {
            openNotificationSettingsOnUiThread()
        } else {
            false
        }
        resolveNotificationPermission(
            invoke,
            granted = false,
            prompted = true,
            openedSettings = openedSettings
        )
    }

    private fun handleRequestNotificationPermission(
        invoke: Invoke,
        openSettingsIfDenied: Boolean
    ) {
        if (runCatching {
                DownloadNotificationHelper.hasNotificationPermission(appContext)
            }.getOrDefault(false)
        ) {
            resolveNotificationPermission(
                invoke,
                granted = true,
                prompted = false,
                openedSettings = false
            )
            return
        }
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
            val openedSettings = if (openSettingsIfDenied) {
                openNotificationSettingsOnUiThread()
            } else {
                false
            }
            resolveNotificationPermission(
                invoke,
                granted = false,
                prompted = false,
                openedSettings = openedSettings
            )
            return
        }
        val permission = Manifest.permission.POST_NOTIFICATIONS
        val runtimeGranted =
            ContextCompat.checkSelfPermission(appContext, permission) ==
                PackageManager.PERMISSION_GRANTED
        if (runtimeGranted) {
            val openedSettings = if (openSettingsIfDenied) {
                openNotificationSettingsOnUiThread()
            } else {
                false
            }
            resolveNotificationPermission(
                invoke,
                granted = false,
                prompted = false,
                openedSettings = openedSettings
            )
            return
        }
        val liveActivity = MainActivity.currentActivity()
        if (liveActivity == null || liveActivity.isFinishing || liveActivity.isDestroyed) {
            val openedSettings = if (openSettingsIfDenied) {
                openNotificationSettingsOnUiThread()
            } else {
                false
            }
            resolveNotificationPermission(
                invoke,
                granted = false,
                prompted = false,
                openedSettings = openedSettings
            )
            return
        }
        val prefs = notificationPrefs()
        val requestedBefore = prefs.getBoolean(
            KEY_NOTIFICATION_PERMISSION_REQUESTED,
            false
        )
        val rationale = runCatching {
            ActivityCompat.shouldShowRequestPermissionRationale(
                liveActivity,
                permission
            )
        }.getOrDefault(false)
        val canPrompt = !requestedBefore || rationale
        if (openSettingsIfDenied && !canPrompt) {
            val openedSettings = openNotificationSettingsOnUiThread()
            resolveNotificationPermission(
                invoke,
                granted = false,
                prompted = false,
                openedSettings = openedSettings
            )
            return
        }
        if (handle == null || !isPermissionDeclared(NOTIFICATION_PERMISSION_ALIAS)) {
            val openedSettings = if (openSettingsIfDenied) {
                openNotificationSettingsOnUiThread()
            } else {
                false
            }
            resolveNotificationPermission(
                invoke,
                granted = false,
                prompted = false,
                openedSettings = openedSettings
            )
            return
        }
        try {
            requestPermissionForAlias(
                NOTIFICATION_PERMISSION_ALIAS,
                invoke,
                "notificationPermissionCallback"
            )
            prefs.edit()
                .putBoolean(KEY_NOTIFICATION_PERMISSION_REQUESTED, true)
                .apply()
        } catch (_: Exception) {
            val openedSettings = if (openSettingsIfDenied) {
                openNotificationSettingsOnUiThread()
            } else {
                false
            }
            resolveNotificationPermission(
                invoke,
                granted = false,
                prompted = false,
                openedSettings = openedSettings
            )
        }
    }

    private fun resolveNotificationPermission(
        invoke: Invoke,
        granted: Boolean,
        prompted: Boolean,
        openedSettings: Boolean
    ) {
        runCatching {
            invoke.resolve(JSObject().apply {
                put("granted", granted)
                put("prompted", prompted)
                put("openedSettings", openedSettings)
            })
        }
    }

    private fun notificationPrefs() =
        appContext.getSharedPreferences(NOTIFICATION_PERMISSION_PREFS, Context.MODE_PRIVATE)

    private fun openNotificationSettingsOnUiThread(): Boolean {
        val liveActivity = MainActivity.currentActivity() ?: return false
        if (Looper.myLooper() == Looper.getMainLooper()) {
            return DownloadNotificationHelper.openNotificationSettings(liveActivity)
        }
        val result = AtomicBoolean(false)
        val latch = CountDownLatch(1)
        try {
            liveActivity.runOnUiThread {
                val target = MainActivity.currentActivity()
                try {
                    if (target != null) {
                        result.set(
                            DownloadNotificationHelper.openNotificationSettings(target)
                        )
                    }
                } finally {
                    latch.countDown()
                }
            }
            latch.await(1500L, TimeUnit.MILLISECONDS)
        } catch (_: Exception) {
        }
        return result.get()
    }

    private fun validatePath(rawPath: String): File {
        if (rawPath.isBlank()) {
            throw MediaBridgeException("INVALID_PATH", "路径为空")
        }
        val file = File(rawPath)
        if (!MediaFileNaming.isPathWithinAllowedRoots(file, allowedRoots())) {
            throw MediaBridgeException("INVALID_PATH", "路径不在允许的应用私有目录内: $rawPath")
        }
        return file
    }

    private fun allowedRoots(): List<File> = buildAllowedRoots(
        dataDir = appContext.dataDir,
        filesDir = appContext.filesDir,
        cacheDir = appContext.cacheDir
    )

    private fun prunePreCancelledLocked(nowMs: Long = System.currentTimeMillis()) {
        if (preCancelledJobs.isEmpty()) return
        val iterator = preCancelledJobs.entries.iterator()
        while (iterator.hasNext()) {
            val entry = iterator.next()
            if (nowMs - entry.value > PRE_CANCEL_TTL_MS) {
                iterator.remove()
            }
        }
    }

    private fun acquireJob(jobId: String): AtomicBoolean = synchronized(jobLock) {
        prunePreCancelledLocked()
        val flag = jobs.computeIfAbsent(jobId) { AtomicBoolean(false) }
        if (preCancelledJobs.remove(jobId) != null) {
            flag.set(true)
        }
        flag
    }

    private fun markCancelled(jobId: String) {
        synchronized(jobLock) {
            prunePreCancelledLocked()
            val active = jobs[jobId]
            if (active != null) {
                active.set(true)
            } else {
                preCancelledJobs[jobId] = System.currentTimeMillis()
            }
        }
    }

    private fun submitJob(
        invoke: Invoke,
        jobId: String,
        failure: (MediaBridgeException) -> JSObject,
        work: (AtomicBoolean) -> JSObject
    ) {
        val cancelFlag = acquireJob(jobId)
        try {
            workPool.execute {
                val result = try {
                    work(cancelFlag)
                } catch (e: MediaBridgeException) {
                    failure(e)
                } catch (e: Exception) {
                    failure(
                        MediaBridgeException(
                            "INTERNAL_ERROR",
                            e.message ?: "内部错误",
                            e
                        )
                    )
                }
                try {
                    invoke.resolve(result)
                } catch (_: Exception) {
                } finally {
                    jobs.remove(jobId, cancelFlag)
                }
            }
        } catch (e: RejectedExecutionException) {
            jobs.remove(jobId, cancelFlag)
            runCatching {
                invoke.resolve(failure(MediaBridgeException("CANCELLED", "任务已取消", e)))
            }
        }
    }
}

private data class PostDownloadEventData(
    val eventId: String,
    val title: String,
    val text: String,
    val isError: Boolean
)

@InvokeArg
class MuxVideoAudioArgs {
    var jobId: String? = null
    var videoPath: String? = null
    var audioPath: String? = null
    var outputPath: String? = null
}

@InvokeArg
class RemuxSingleArgs {
    var jobId: String? = null
    var inputPath: String? = null
    var outputPath: String? = null
    var audioOnly: Boolean = false
}

@InvokeArg
class ConcatSegmentsArgs {
    var jobId: String? = null
    var segmentPaths: Array<String>? = null
    var outputPath: String? = null
}

@InvokeArg
class ExportToDownloadsArgs {
    var jobId: String? = null
    var sourcePath: String? = null
    var stem: String? = null
    var extension: String? = null
    var mimeType: String? = null
    var autoNumber: Boolean = false
}

@InvokeArg
class CancelJobArgs {
    var jobId: String? = null
}

@InvokeArg
class MediaExistsArgs {
    var contentUri: String? = null
}

@InvokeArg
class OpenMediaArgs {
    var contentUri: String? = null
    var mimeType: String? = null
}

@InvokeArg
class SyncDownloadNotificationArgs {
    var activeCount: Int = 0
    var title: String? = null
    var stageLabel: String? = null
    var progressPercent: Int = 0
    var indeterminate: Boolean = false
    var speedBytesPerSec: Long = 0L
    var userInitiated: Boolean = false
}

@InvokeArg
class WaitPendingShareArgs {
    var sinceSeq: Long = 0L
}

@InvokeArg
class PostDownloadEventArgs {
    var eventId: String? = null
    var title: String? = null
    var text: String? = null
    var isError: Boolean = false
    var contentUri: String? = null
}

@InvokeArg
class RequestNotificationPermissionArgs {
    var openSettingsIfDenied: Boolean = false
}

@InvokeArg
class FinalizeExportArgs {
    var contentUri: String? = null
}

@InvokeArg
class DiscardPendingExportArgs {
    var contentUri: String? = null
}
