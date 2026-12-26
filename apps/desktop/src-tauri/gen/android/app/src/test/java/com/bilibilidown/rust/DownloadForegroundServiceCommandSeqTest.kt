package com.bilibilidown.rust

import org.junit.Assert.assertEquals
import org.junit.Test

class DownloadForegroundServiceCommandSeqTest {
    @Test
    fun staleStopWithZeroActiveCountIsSuperseded() {
        val decision = DownloadForegroundService.resolveStartOrUpdateDecision(
            seq = 1L,
            latestSeq = 2L,
            activeCount = 0
        )
        assertEquals(DownloadForegroundService.FgsCommandDecision.SUPERSEDED, decision)
    }

    @Test
    fun currentStopWithZeroActiveCountStopsService() {
        val decision = DownloadForegroundService.resolveStartOrUpdateDecision(
            seq = 5L,
            latestSeq = 5L,
            activeCount = 0
        )
        assertEquals(DownloadForegroundService.FgsCommandDecision.STOP, decision)
    }

    @Test
    fun currentStartWithActiveTasksStartsOrUpdates() {
        val decision = DownloadForegroundService.resolveStartOrUpdateDecision(
            seq = 5L,
            latestSeq = 5L,
            activeCount = 2
        )
        assertEquals(DownloadForegroundService.FgsCommandDecision.START_OR_UPDATE, decision)
    }

    @Test
    fun staleStartWithActiveTasksIsSuperseded() {
        val decision = DownloadForegroundService.resolveStartOrUpdateDecision(
            seq = 3L,
            latestSeq = 4L,
            activeCount = 1
        )
        assertEquals(DownloadForegroundService.FgsCommandDecision.SUPERSEDED, decision)
    }

    @Test
    fun stopCommandRespectsCommandSeqOrdering() {
        assertEquals(
            DownloadForegroundService.FgsCommandDecision.SUPERSEDED,
            DownloadForegroundService.resolveStopDecision(seq = 10L, latestSeq = 11L)
        )
        assertEquals(
            DownloadForegroundService.FgsCommandDecision.STOP,
            DownloadForegroundService.resolveStopDecision(seq = 11L, latestSeq = 11L)
        )
    }
}
