package com.bilibilidown.rust

import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.media.MediaMuxer
import android.os.ParcelFileDescriptor
import java.io.Closeable
import java.io.File
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.abs

private const val INITIAL_BUFFER_SIZE = 4 * 1024 * 1024
private const val MAX_BUFFER_SIZE = 16 * 1024 * 1024
private const val DEFAULT_FRAME_INTERVAL_US = 33_333L
internal const val SEGMENT_PTS_PRESCAN_SAMPLES = 16
internal val COMPAT_CSD_KEYS = listOf("csd-0", "csd-1", "csd-2")

private enum class TrackKind(val prefix: String, val label: String) {
    VIDEO("video/", "视频"),
    AUDIO("audio/", "音频")
}

private class TimestampCursor {
    var lastAudioPtsUs: Long = Long.MIN_VALUE
}

private class InterleaveStats {
    var maxPtsUs: Long = Long.MIN_VALUE
    var minPositiveDeltaUs: Long = Long.MAX_VALUE
}

private data class TrackLayout(
    val kind: TrackKind,
    val mime: String,
    val format: MediaFormat
)

private data class SelectedTrack(
    val index: Int,
    val format: MediaFormat,
    val mime: String
)

private fun cancelled(): MediaBridgeException = MediaBridgeException("CANCELLED", "已取消")

private fun normalizeMuxException(error: Throwable): MediaBridgeException = when (error) {
    is MediaBridgeException -> error
    else -> MediaBridgeException(
        "MUX_FAILED",
        "媒体混流失败: ${error.message ?: error.javaClass.simpleName}",
        error
    )
}

private fun validateInputFile(file: File, label: String) {
    if (!file.isFile || !file.exists()) {
        throw MediaBridgeException("INVALID_INPUT", "${label}文件不存在: ${file.path}")
    }
    if (file.length() <= 0L) {
        throw MediaBridgeException("INVALID_INPUT", "${label}文件为空: ${file.path}")
    }
}

private fun validateOutputNotInput(outputPath: File, inputs: List<File>) {
    val outputCanonical = runCatching { outputPath.canonicalFile }.getOrElse { outputPath.absoluteFile }
    for (input in inputs) {
        val inputCanonical = runCatching { input.canonicalFile }.getOrElse { input.absoluteFile }
        if (outputCanonical == inputCanonical) {
            throw MediaBridgeException("INVALID_PATH", "输出路径不能与输入路径相同")
        }
    }
}

/**
 * Only SAMPLE_FLAG_SYNC and SAMPLE_FLAG_PARTIAL_FRAME are translated. Unrelated extractor bits
 * and BUFFER_FLAG_CODEC_CONFIG are intentionally never forwarded.
 */
private fun mapSampleFlags(extractorFlags: Int): Int {
    var codecFlags = 0
    if (extractorFlags and MediaExtractor.SAMPLE_FLAG_SYNC != 0) {
        codecFlags = codecFlags or MediaCodec.BUFFER_FLAG_KEY_FRAME
    }
    if (extractorFlags and MediaExtractor.SAMPLE_FLAG_PARTIAL_FRAME != 0) {
        codecFlags = codecFlags or MediaCodec.BUFFER_FLAG_PARTIAL_FRAME
    }
    return codecFlags
}

private fun allocateSampleBuffer(format: MediaFormat): ByteBuffer {
    val maxInputSize = runCatching { format.getInteger(MediaFormat.KEY_MAX_INPUT_SIZE) }.getOrNull() ?: 0
    val requested = maxOf(INITIAL_BUFFER_SIZE.toLong(), maxInputSize.toLong())
    val capacity = requested.coerceAtMost(MAX_BUFFER_SIZE.toLong()).toInt()
    return ByteBuffer.allocateDirect(capacity)
}

private fun findTrack(extractor: MediaExtractor, kind: TrackKind): SelectedTrack {
    for (index in 0 until extractor.trackCount) {
        val format = extractor.getTrackFormat(index)
        val mime = format.getString(MediaFormat.KEY_MIME) ?: continue
        if (mime.startsWith(kind.prefix)) {
            return SelectedTrack(index, format, mime)
        }
    }
    throw MediaBridgeException("UNSUPPORTED_FORMAT", "未找到${kind.label}轨道")
}

private fun probeLayout(input: File): List<TrackLayout> {
    val extractor = MediaExtractor()
    try {
        extractor.setDataSource(input.absolutePath)
        var video: TrackLayout? = null
        var audio: TrackLayout? = null
        for (index in 0 until extractor.trackCount) {
            val format = extractor.getTrackFormat(index)
            val mime = format.getString(MediaFormat.KEY_MIME) ?: continue
            if (mime.startsWith(TrackKind.VIDEO.prefix) && video == null) {
                video = TrackLayout(TrackKind.VIDEO, mime, format)
            } else if (mime.startsWith(TrackKind.AUDIO.prefix) && audio == null) {
                audio = TrackLayout(TrackKind.AUDIO, mime, format)
            }
        }
        val result = ArrayList<TrackLayout>(2)
        video?.let { result.add(it) }
        audio?.let { result.add(it) }
        if (result.isEmpty()) {
            throw MediaBridgeException("UNSUPPORTED_FORMAT", "分段缺少可用的音视频轨道")
        }
        return result
    } catch (e: MediaBridgeException) {
        throw e
    } catch (e: Exception) {
        throw MediaBridgeException(
            "UNSUPPORTED_FORMAT",
            "无法解析分段媒体文件: ${input.name}",
            e
        )
    } finally {
        runCatching { extractor.release() }
    }
}

private fun optionalInt(format: MediaFormat, key: String): Int? =
    runCatching { format.getInteger(key) }.getOrNull()

private fun readCsdBytes(format: MediaFormat, key: String): ByteArray? {
    val buffer = runCatching { format.getByteBuffer(key) }.getOrNull() ?: return null
    val copy = buffer.duplicate()
    val bytes = ByteArray(copy.remaining())
    copy.get(bytes)
    return bytes
}

internal fun areCsdBytesCompatible(expected: ByteArray?, actual: ByteArray?): Boolean {
    if (expected == null && actual == null) return true
    if (expected == null || actual == null) return false
    return expected.contentEquals(actual)
}

internal fun findIncompatibleCsdKey(
    expected: Map<String, ByteArray?>,
    actual: Map<String, ByteArray?>
): String? {
    for (csdKey in COMPAT_CSD_KEYS) {
        if (!areCsdBytesCompatible(expected[csdKey], actual[csdKey])) {
            return csdKey
        }
    }
    return null
}

internal fun computeSegmentNormalizeOffsetUs(minFirstPtsUs: Long): Long = -minFirstPtsUs

internal fun computeMinPtsFromSamples(
    samplePtsUs: Iterable<Long>,
    maxSamples: Int = SEGMENT_PTS_PRESCAN_SAMPLES
): Long? {
    var minPtsUs: Long? = null
    var count = 0
    for (ptsUs in samplePtsUs) {
        if (count >= maxSamples) break
        minPtsUs = if (minPtsUs == null) ptsUs else minOf(minPtsUs, ptsUs)
        count++
    }
    return minPtsUs
}

private fun probeTrackMinPtsUs(
    input: File,
    kind: TrackKind,
    maxSamples: Int = SEGMENT_PTS_PRESCAN_SAMPLES,
    cancel: AtomicBoolean
): Long? {
    val extractor = MediaExtractor()
    try {
        extractor.setDataSource(input.absolutePath)
        val selected = findTrack(extractor, kind)
        extractor.selectTrack(selected.index)
        var minPtsUs: Long? = null
        var count = 0
        while (count < maxSamples) {
            if (cancel.get()) throw cancelled()
            if (extractor.sampleSize < 0) break
            val ptsUs = extractor.sampleTime
            val flags = extractor.sampleFlags
            if (count > 0 && kind == TrackKind.VIDEO && (flags and MediaExtractor.SAMPLE_FLAG_SYNC) != 0) {
                break
            }
            minPtsUs = if (minPtsUs == null) ptsUs else minOf(minPtsUs, ptsUs)
            count++
            if (!extractor.advance()) break
        }
        return minPtsUs
    } catch (e: MediaBridgeException) {
        throw e
    } catch (_: Exception) {
        return null
    } finally {
        runCatching { extractor.release() }
    }
}

private fun validateFormatCompatibility(
    expected: MediaFormat,
    actual: MediaFormat,
    kind: TrackKind
) {
    if (kind == TrackKind.VIDEO) {
        val expectedWidth = optionalInt(expected, MediaFormat.KEY_WIDTH)
        val actualWidth = optionalInt(actual, MediaFormat.KEY_WIDTH)
        if (expectedWidth != null && actualWidth != null && expectedWidth != actualWidth) {
            throw MediaBridgeException("UNSUPPORTED_FORMAT", "分段视频宽度不一致")
        }
        val expectedHeight = optionalInt(expected, MediaFormat.KEY_HEIGHT)
        val actualHeight = optionalInt(actual, MediaFormat.KEY_HEIGHT)
        if (expectedHeight != null && actualHeight != null && expectedHeight != actualHeight) {
            throw MediaBridgeException("UNSUPPORTED_FORMAT", "分段视频高度不一致")
        }
    } else {
        val expectedSampleRate = optionalInt(expected, MediaFormat.KEY_SAMPLE_RATE)
        val actualSampleRate = optionalInt(actual, MediaFormat.KEY_SAMPLE_RATE)
        if (expectedSampleRate != null && actualSampleRate != null && expectedSampleRate != actualSampleRate) {
            throw MediaBridgeException("UNSUPPORTED_FORMAT", "分段音频采样率不一致")
        }
        val expectedChannels = optionalInt(expected, MediaFormat.KEY_CHANNEL_COUNT)
        val actualChannels = optionalInt(actual, MediaFormat.KEY_CHANNEL_COUNT)
        if (expectedChannels != null && actualChannels != null && expectedChannels != actualChannels) {
            throw MediaBridgeException("UNSUPPORTED_FORMAT", "分段音频声道数不一致")
        }
    }
    val expectedCsd = COMPAT_CSD_KEYS.associateWith { readCsdBytes(expected, it) }
    val actualCsd = COMPAT_CSD_KEYS.associateWith { readCsdBytes(actual, it) }
    val incompatibleKey = findIncompatibleCsdKey(expectedCsd, actualCsd)
    if (incompatibleKey != null) {
        throw MediaBridgeException("UNSUPPORTED_FORMAT", "分段编解码配置 ($incompatibleKey) 不一致")
    }
}

private fun estimateFrameIntervalUs(layout: List<TrackLayout>, observedMinDeltaUs: Long): Long {
    for (track in layout) {
        if (track.kind == TrackKind.VIDEO) {
            val frameRate = optionalInt(track.format, MediaFormat.KEY_FRAME_RATE) ?: 0
            if (frameRate > 0) {
                return maxOf(1L, 1_000_000L / frameRate.toLong())
            }
        }
    }
    if (observedMinDeltaUs in 1..1_000_000L) {
        return observedMinDeltaUs
    }
    for (track in layout) {
        if (track.kind == TrackKind.AUDIO) {
            val sampleRate = optionalInt(track.format, MediaFormat.KEY_SAMPLE_RATE) ?: 0
            if (sampleRate > 0) {
                return maxOf(1L, 1024L * 1_000_000L / sampleRate.toLong())
            }
        }
    }
    return DEFAULT_FRAME_INTERVAL_US
}

/**
 * A selected, pre-fetched extractor track. The current sample stays in [buffer] until the caller
 * writes it and calls [advance].
 */
private class TrackSource(
    input: File,
    val kind: TrackKind,
    private val cancel: AtomicBoolean
) : Closeable {
    private val extractor = MediaExtractor()
    private var buffer: ByteBuffer
    private var closed = false
    private val trackIndex: Int

    val format: MediaFormat
    val mime: String

    var hasSample: Boolean = false
        private set
    var ptsUs: Long = 0L
        private set
    var flags: Int = 0
        private set
    var sampleSize: Int = 0
        private set
    var muxerTrackIndex: Int = -1

    init {
        try {
            extractor.setDataSource(input.absolutePath)
            val selected = findTrack(extractor, kind)
            trackIndex = selected.index
            format = selected.format
            mime = selected.mime
            extractor.selectTrack(trackIndex)
            buffer = allocateSampleBuffer(format)
            advance()
        } catch (e: MediaBridgeException) {
            runCatching { extractor.release() }
            closed = true
            throw e
        } catch (e: Exception) {
            runCatching { extractor.release() }
            closed = true
            throw MediaBridgeException(
                "UNSUPPORTED_FORMAT",
                "无法解析媒体文件: ${input.name}",
                e
            )
        }
    }

    fun advance() {
        if (closed) return
        while (true) {
            if (cancel.get()) throw cancelled()
            val size = try {
                buffer.clear()
                extractor.readSampleData(buffer, 0)
            } catch (e: IllegalArgumentException) {
                growBuffer()
                continue
            } catch (e: MediaBridgeException) {
                throw e
            } catch (e: Exception) {
                throw MediaBridgeException(
                    "MUX_FAILED",
                    "读取媒体样本失败: ${e.message ?: e.javaClass.simpleName}",
                    e
                )
            }
            if (size < 0) {
                hasSample = false
                sampleSize = 0
                return
            }
            val sampleTimeUs = extractor.sampleTime
            val sampleFlags = extractor.sampleFlags
            if (size > buffer.capacity()) {
                growBuffer()
                continue
            }
            buffer.position(0)
            buffer.limit(size)
            sampleSize = size
            ptsUs = sampleTimeUs
            flags = sampleFlags
            hasSample = true
            try {
                extractor.advance()
            } catch (e: Exception) {
                throw MediaBridgeException(
                    "MUX_FAILED",
                    "推进媒体样本失败: ${e.message ?: e.javaClass.simpleName}",
                    e
                )
            }
            return
        }
    }

    fun writeTo(session: MuxSession, presentationTimeUs: Long) {
        val info = MediaCodec.BufferInfo()
        info.set(0, sampleSize, presentationTimeUs, mapSampleFlags(flags))
        buffer.position(0)
        buffer.limit(sampleSize)
        session.write(muxerTrackIndex, buffer, info)
    }

    private fun growBuffer() {
        val currentCapacity = buffer.capacity()
        if (currentCapacity >= MAX_BUFFER_SIZE) {
            throw MediaBridgeException("MUX_FAILED", "媒体样本超过 16 MiB 缓冲区上限")
        }
        val nextCapacity = minOf(MAX_BUFFER_SIZE, currentCapacity * 2)
        buffer = ByteBuffer.allocateDirect(nextCapacity)
    }

    override fun close() {
        if (closed) return
        closed = true
        runCatching { extractor.release() }
    }
}

private class MuxSession(
    private val outputPath: File,
    private val cancel: AtomicBoolean
) {
    private var pfd: ParcelFileDescriptor? = null
    private var muxer: MediaMuxer? = null
    private var started = false
    private var finished = false
    private var writtenSamples = 0

    fun open() {
        if (cancel.get()) throw cancelled()
        if (outputPath.exists() && outputPath.isDirectory) {
            throw MediaBridgeException("INVALID_PATH", "输出路径是目录")
        }
        val parent = outputPath.parentFile
        if (parent != null && !parent.exists()) {
            if (!parent.mkdirs() && !parent.exists()) {
                throw MediaBridgeException("MUX_FAILED", "无法创建输出目录")
            }
        }
        try {
            val descriptor = ParcelFileDescriptor.open(
                outputPath,
                ParcelFileDescriptor.MODE_CREATE or
                    ParcelFileDescriptor.MODE_READ_WRITE or
                    ParcelFileDescriptor.MODE_TRUNCATE
            )
            pfd = descriptor
            muxer = MediaMuxer(
                descriptor.fileDescriptor,
                MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4
            )
        } catch (e: Exception) {
            throw MediaBridgeException(
                "MUX_FAILED",
                "无法创建输出文件: ${e.message ?: e.javaClass.simpleName}",
                e
            )
        }
    }

    fun addTrack(format: MediaFormat): Int {
        val activeMuxer = muxer ?: throw MediaBridgeException("MUX_FAILED", "封装器未初始化")
        return try {
            activeMuxer.addTrack(format)
        } catch (e: Exception) {
            throw MediaBridgeException(
                "UNSUPPORTED_FORMAT",
                "不支持的轨道格式: ${e.message ?: e.javaClass.simpleName}",
                e
            )
        }
    }

    fun start() {
        val activeMuxer = muxer ?: throw MediaBridgeException("MUX_FAILED", "封装器未初始化")
        try {
            activeMuxer.start()
            started = true
        } catch (e: Exception) {
            throw MediaBridgeException(
                "MUX_FAILED",
                "启动封装器失败: ${e.message ?: e.javaClass.simpleName}",
                e
            )
        }
    }

    fun write(trackIndex: Int, buffer: ByteBuffer, info: MediaCodec.BufferInfo) {
        if (cancel.get()) throw cancelled()
        val activeMuxer = muxer ?: throw MediaBridgeException("MUX_FAILED", "封装器未初始化")
        if (!started) throw MediaBridgeException("MUX_FAILED", "封装器尚未启动")
        try {
            activeMuxer.writeSampleData(trackIndex, buffer, info)
            writtenSamples++
        } catch (e: Exception) {
            throw MediaBridgeException(
                "MUX_FAILED",
                "写入媒体样本失败: ${e.message ?: e.javaClass.simpleName}",
                e
            )
        }
    }

    fun finish(): Long {
        if (cancel.get()) throw cancelled()
        val activeMuxer = muxer ?: throw MediaBridgeException("MUX_FAILED", "封装器未初始化")
        if (!started) throw MediaBridgeException("MUX_FAILED", "封装器尚未启动")
        if (writtenSamples <= 0) throw MediaBridgeException("MUX_FAILED", "未写入任何媒体样本")
        try {
            activeMuxer.stop()
        } catch (e: Exception) {
            throw MediaBridgeException(
                "MUX_FAILED",
                "完成封装失败: ${e.message ?: e.javaClass.simpleName}",
                e
            )
        }
        if (cancel.get()) throw cancelled()
        if (!outputPath.isFile || outputPath.length() <= 0L) {
            throw MediaBridgeException("MUX_FAILED", "输出文件为空")
        }
        finished = true
        return outputPath.length()
    }

    fun close() {
        val activeMuxer = muxer
        muxer = null
        if (activeMuxer != null) {
            runCatching { activeMuxer.release() }
        }
        val descriptor = pfd
        pfd = null
        if (descriptor != null) {
            runCatching { descriptor.close() }
        }
        if (!finished) {
            runCatching {
                if (outputPath.isFile && outputPath.exists()) {
                    outputPath.delete()
                }
            }
        }
    }
}

private fun writeInterleaved(
    session: MuxSession,
    sources: List<TrackSource>,
    normalizeOffsetUs: Long,
    baseOffsetUs: Long,
    cursor: TimestampCursor,
    cancel: AtomicBoolean,
    stats: InterleaveStats? = null,
    deltaKind: TrackKind? = null
) {
    var lastDeltaPtsUs = Long.MIN_VALUE
    while (true) {
        if (cancel.get()) throw cancelled()
        var next: TrackSource? = null
        for (source in sources) {
            if (!source.hasSample) continue
            if (next == null || source.ptsUs < next.ptsUs) {
                next = source
            }
        }
        val source = next ?: break
        val rawPtsUs = source.ptsUs
        var presentationTimeUs = rawPtsUs + normalizeOffsetUs + baseOffsetUs
        if (presentationTimeUs < baseOffsetUs) presentationTimeUs = baseOffsetUs
        if (presentationTimeUs < 0L) presentationTimeUs = 0L
        if (source.kind == TrackKind.AUDIO) {
            if (cursor.lastAudioPtsUs != Long.MIN_VALUE && presentationTimeUs < cursor.lastAudioPtsUs) {
                presentationTimeUs = cursor.lastAudioPtsUs
            }
            cursor.lastAudioPtsUs = presentationTimeUs
        }
        if (stats != null) {
            if (presentationTimeUs > stats.maxPtsUs) {
                stats.maxPtsUs = presentationTimeUs
            }
            if (deltaKind != null && source.kind == deltaKind) {
                if (lastDeltaPtsUs != Long.MIN_VALUE) {
                    val deltaUs = abs(rawPtsUs - lastDeltaPtsUs)
                    if (deltaUs > 0L && deltaUs < stats.minPositiveDeltaUs) {
                        stats.minPositiveDeltaUs = deltaUs
                    }
                }
                lastDeltaPtsUs = rawPtsUs
            }
        }
        source.writeTo(session, presentationTimeUs)
        source.advance()
    }
}

/**
 * Lossless Android native muxing backed by MediaExtractor + MediaMuxer.
 */
object NativeMediaMuxer {
    fun muxVideoAudio(
        videoPath: File,
        audioPath: File,
        outputPath: File,
        cancel: AtomicBoolean
    ): Long {
        validateOutputNotInput(outputPath, listOf(videoPath, audioPath))
        val session = MuxSession(outputPath, cancel)
        val sources = mutableListOf<TrackSource>()
        try {
            validateInputFile(videoPath, "视频")
            validateInputFile(audioPath, "音频")
            if (cancel.get()) throw cancelled()
            val video = TrackSource(videoPath, TrackKind.VIDEO, cancel).also { sources.add(it) }
            val audio = TrackSource(audioPath, TrackKind.AUDIO, cancel).also { sources.add(it) }
            if (!video.hasSample || !audio.hasSample) {
                throw MediaBridgeException("UNSUPPORTED_FORMAT", "输入文件不包含可读取的音视频样本")
            }
            val minFirstPtsUs = minOf(video.ptsUs, audio.ptsUs)
            val normalizeOffsetUs = if (minFirstPtsUs < 0L) -minFirstPtsUs else 0L
            session.open()
            video.muxerTrackIndex = session.addTrack(video.format)
            audio.muxerTrackIndex = session.addTrack(audio.format)
            session.start()
            writeInterleaved(
                session = session,
                sources = sources,
                normalizeOffsetUs = normalizeOffsetUs,
                baseOffsetUs = 0L,
                cursor = TimestampCursor(),
                cancel = cancel
            )
            return session.finish()
        } catch (e: Exception) {
            throw normalizeMuxException(e)
        } finally {
            for (source in sources) {
                runCatching { source.close() }
            }
            session.close()
        }
    }

    fun remuxSingle(
        inputPath: File,
        outputPath: File,
        audioOnly: Boolean,
        cancel: AtomicBoolean
    ): Long {
        validateOutputNotInput(outputPath, listOf(inputPath))
        val session = MuxSession(outputPath, cancel)
        var source: TrackSource? = null
        try {
            validateInputFile(inputPath, "输入")
            if (cancel.get()) throw cancelled()
            val kind = if (audioOnly) TrackKind.AUDIO else TrackKind.VIDEO
            val opened = TrackSource(inputPath, kind, cancel)
            source = opened
            if (!opened.hasSample) {
                throw MediaBridgeException("UNSUPPORTED_FORMAT", "输入文件不包含可读取的媒体样本")
            }
            val normalizeOffsetUs = if (opened.ptsUs < 0L) -opened.ptsUs else 0L
            session.open()
            opened.muxerTrackIndex = session.addTrack(opened.format)
            session.start()
            writeInterleaved(
                session = session,
                sources = listOf(opened),
                normalizeOffsetUs = normalizeOffsetUs,
                baseOffsetUs = 0L,
                cursor = TimestampCursor(),
                cancel = cancel
            )
            return session.finish()
        } catch (e: Exception) {
            throw normalizeMuxException(e)
        } finally {
            runCatching { source?.close() }
            session.close()
        }
    }

    fun concatSegments(
        segmentPaths: List<File>,
        outputPath: File,
        cancel: AtomicBoolean
    ): Long {
        validateOutputNotInput(outputPath, segmentPaths)
        val session = MuxSession(outputPath, cancel)
        val cursor = TimestampCursor()
        try {
            if (segmentPaths.isEmpty()) {
                throw MediaBridgeException("INVALID_INPUT", "没有可拼接的分段文件")
            }
            for ((index, segment) in segmentPaths.withIndex()) {
                validateInputFile(segment, "分段 ${index + 1} ")
            }
            if (cancel.get()) throw cancelled()
            val layout = probeLayout(segmentPaths.first())
            session.open()
            val trackIndices = mutableMapOf<TrackKind, Int>()
            for (track in layout) {
                trackIndices[track.kind] = session.addTrack(track.format)
            }
            session.start()
            var baseOffsetUs = 0L
            for ((index, segment) in segmentPaths.withIndex()) {
                if (cancel.get()) throw cancelled()
                val segmentNumber = index + 1
                val segmentSources = mutableListOf<TrackSource>()
                try {
                    for (track in layout) {
                        val source = TrackSource(segment, track.kind, cancel).also {
                            segmentSources.add(it)
                        }
                        if (source.mime != track.mime) {
                            throw MediaBridgeException(
                                "UNSUPPORTED_FORMAT",
                                "分段 $segmentNumber 轨道格式不一致: 期望 ${track.mime}, 实际 ${source.mime}"
                            )
                        }
                        validateFormatCompatibility(track.format, source.format, track.kind)
                        source.muxerTrackIndex = trackIndices.getValue(track.kind)
                    }
                    if (segmentSources.any { !it.hasSample }) {
                        throw MediaBridgeException(
                            "UNSUPPORTED_FORMAT",
                            "分段 $segmentNumber 不包含可读取的媒体样本"
                        )
                    }
                    val minSegmentPtsUs = segmentSources.minOf { source ->
                        val scanned = probeTrackMinPtsUs(
                            input = segment,
                            kind = source.kind,
                            cancel = cancel
                        )
                        if (scanned != null) minOf(source.ptsUs, scanned) else source.ptsUs
                    }
                    val normalizeOffsetUs = computeSegmentNormalizeOffsetUs(minSegmentPtsUs)
                    val stats = InterleaveStats()
                    val deltaKind = if (layout.any { it.kind == TrackKind.VIDEO }) {
                        TrackKind.VIDEO
                    } else {
                        TrackKind.AUDIO
                    }
                    writeInterleaved(
                        session = session,
                        sources = segmentSources,
                        normalizeOffsetUs = normalizeOffsetUs,
                        baseOffsetUs = baseOffsetUs,
                        cursor = cursor,
                        cancel = cancel,
                        stats = stats,
                        deltaKind = deltaKind
                    )
                    val maxPtsUs = stats.maxPtsUs
                    if (maxPtsUs == Long.MIN_VALUE) {
                        throw MediaBridgeException(
                            "MUX_FAILED",
                            "分段 $segmentNumber 未写入任何媒体样本"
                        )
                    }
                    val frameIntervalUs = estimateFrameIntervalUs(layout, stats.minPositiveDeltaUs)
                    baseOffsetUs = maxPtsUs + frameIntervalUs
                } finally {
                    for (source in segmentSources) {
                        runCatching { source.close() }
                    }
                }
            }
            return session.finish()
        } catch (e: Exception) {
            throw normalizeMuxException(e)
        } finally {
            session.close()
        }
    }
}
