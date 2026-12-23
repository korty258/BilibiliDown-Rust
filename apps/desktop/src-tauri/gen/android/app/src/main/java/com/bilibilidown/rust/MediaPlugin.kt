package com.bilibilidown.rust

import android.app.Activity
import androidx.appcompat.app.AppCompatActivity
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.atomic.AtomicBoolean

private const val PRE_CANCEL_TTL_MS = 5 * 60 * 1000L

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

@TauriPlugin
class MediaPlugin(private val activity: Activity) : Plugin(activity) {
    private val workPool: ExecutorService = Executors.newFixedThreadPool(4)
    private val jobs = ConcurrentHashMap<String, AtomicBoolean>()
    private val preCancelledJobs = HashMap<String, Long>()
    private val jobLock = Any()
    private val exporter = MediaStoreExporter(activity)

    override fun onDestroy(activity: AppCompatActivity) {
        synchronized(jobLock) {
            jobs.values.forEach { it.set(true) }
            jobs.clear()
            preCancelledJobs.clear()
        }
        workPool.shutdownNow()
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
            workPool.execute {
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
        try {
            activity.runOnUiThread {
                try {
                    if (activity.isFinishing || activity.isDestroyed) {
                        respond(openMediaResult(false, "OPEN_FAILED", "当前界面不可用"))
                    } else {
                        exporter.openMedia(activity, request.contentUri, request.mimeType)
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

    private fun allowedRoots(): List<File> = listOfNotNull(
        activity.filesDir,
        activity.cacheDir,
        activity.dataDir,
        activity.noBackupFilesDir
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
