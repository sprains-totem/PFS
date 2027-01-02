package dev.pfs.mobile

import dev.pfs.mobile.core.InMemoryPfsCoreBridge
import dev.pfs.mobile.storage.ConsentDecision
import dev.pfs.mobile.storage.DirectReadController
import dev.pfs.mobile.storage.DirectReadState
import dev.pfs.mobile.storage.NetworkKind
import dev.pfs.mobile.storage.TransferPolicy
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Acceptance tests for TDD v2.5 Appendix D.2.3 case M02:
 * - Cache hit reads succeed offline with zero network dependency.
 * - Uncached remote object while offline returns OfflineUnavailable (never fakes readable).
 * - S3 primary supports direct Range streaming without Desktop/Worker proxy.
 * - WebDAV without Range triggers full-download consent prompt; cellular policy & cache limit respected.
 */
class M02DirectReadAndDegradationTest {

    @Test
    fun cacheHitSucceedsOfflineAndUncachedRemoteFailsHonestly() {
        val core = InMemoryPfsCoreBridge(seedDemoData = true)
        val controller = DirectReadController(core)

        // asset-local-1 is cached offline.
        val cachedState = controller.openAndRead(
            assetId = "asset-local-1",
            displayName = "西湖晨雾_IMG_1001.heic",
            networkKind = NetworkKind.OFFLINE,
            policy = TransferPolicy(),
        )
        assertTrue(cachedState is DirectReadState.CacheHitReady)
        assertTrue((cachedState as DirectReadState.CacheHitReady).offline)
        assertTrue(cachedState.bytes.isNotEmpty())

        // asset-remote-3 is remote-only (not cached).
        val uncachedState = controller.openAndRead(
            assetId = "asset-remote-3",
            displayName = "体检报告_2026.pdf",
            networkKind = NetworkKind.OFFLINE,
            policy = TransferPolicy(),
        )
        assertTrue(uncachedState is DirectReadState.OfflineUnavailable)
    }

    @Test
    fun s3DirectRangeStreamsWithoutProxyOrConsentPrompt() {
        val core = InMemoryPfsCoreBridge(seedDemoData = true)
        val controller = DirectReadController(core)

        val state = controller.openAndRead(
            assetId = "asset-remote-3",
            displayName = "体检报告_2026.pdf",
            offset = 0L,
            length = 64,
            networkKind = NetworkKind.WIFI_UNMETERED,
            policy = TransferPolicy(),
        )
        assertTrue(state is DirectReadState.DirectRangeStreaming)
        val streaming = state as DirectReadState.DirectRangeStreaming
        assertEquals("s3", streaming.pluginId)
        assertEquals("inst-s3-primary", streaming.instanceId)
        assertTrue(streaming.bytes.isNotEmpty())
    }

    @Test
    fun webdavWithoutRangeTriggersConsentRespectingCellularAndCacheLimits() {
        val core = InMemoryPfsCoreBridge(seedDemoData = true)
        val controller = DirectReadController(core)

        // asset-webdav-4 is 128 MiB on inst-webdav-archive (rangeRead = UNSUPPORTED).
        val cellularPrompt = controller.openAndRead(
            assetId = "asset-webdav-4",
            displayName = "NAS归档录像_未支持Range.mkv",
            networkKind = NetworkKind.CELLULAR_METERED,
            policy = TransferPolicy(
                allowCellularFullDownload = false,
                maxFullDownloadBytes = 200L * 1024L * 1024L,
                availableCacheBytes = 512L * 1024L * 1024L,
            ),
        )
        assertTrue(cellularPrompt is DirectReadState.NeedsFullDownloadConsent)
        val prompt = cellularPrompt as DirectReadState.NeedsFullDownloadConsent
        assertEquals("webdav", prompt.pluginId)
        assertTrue(prompt.blockedByCellularPolicy)
        assertFalse(prompt.blockedByCacheLimit)
        assertTrue(prompt.objectSizeBytes > 128_000_000L)

        // User denial avoids downloading anything.
        val denied = controller.openAndRead(
            assetId = "asset-webdav-4",
            displayName = "NAS归档录像_未支持Range.mkv",
            networkKind = NetworkKind.CELLULAR_METERED,
            policy = TransferPolicy(maxFullDownloadBytes = 200L * 1024L * 1024L),
            userConsent = ConsentDecision.DENY,
        )
        assertTrue(denied is DirectReadState.OfflineUnavailable)

        // Cache limit exceeded blocks even ALLOW_ONCE.
        val blockedCache = controller.openAndRead(
            assetId = "asset-webdav-4",
            displayName = "NAS归档录像_未支持Range.mkv",
            networkKind = NetworkKind.WIFI_UNMETERED,
            policy = TransferPolicy(maxFullDownloadBytes = 50L * 1024L * 1024L),
            userConsent = ConsentDecision.ALLOW_ONCE,
        )
        assertTrue(blockedCache is DirectReadState.NeedsFullDownloadConsent)
        assertTrue((blockedCache as DirectReadState.NeedsFullDownloadConsent).blockedByCacheLimit)

        // Explicit ALLOW_ONCE within budget completes full download and caches locally.
        val allowed = controller.openAndRead(
            assetId = "asset-webdav-4",
            displayName = "NAS归档录像_未支持Range.mkv",
            networkKind = NetworkKind.WIFI_UNMETERED,
            policy = TransferPolicy(
                maxFullDownloadBytes = 200L * 1024L * 1024L,
                availableCacheBytes = 512L * 1024L * 1024L,
            ),
            userConsent = ConsentDecision.ALLOW_ONCE,
        )
        assertTrue(allowed is DirectReadState.FullDownloadCompleted)
        assertTrue(core.getAsset("asset-webdav-4")!!.isCachedOffline)
    }
}
