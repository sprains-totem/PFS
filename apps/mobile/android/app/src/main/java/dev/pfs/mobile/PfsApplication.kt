package dev.pfs.mobile

import android.app.Application
import dev.pfs.mobile.core.InMemoryPfsCoreBridge
import dev.pfs.mobile.core.PfsCoreBridge
import dev.pfs.mobile.core.UniFFiNativeSymbols
import dev.pfs.mobile.core.UniFFiPfsCoreBridge
import dev.pfs.mobile.sources.SourceGrantTracker
import dev.pfs.mobile.storage.DirectReadController
import dev.pfs.mobile.worker.PfsWorkRunner

/**
 * Application-scoped dependency container.
 *
 * Uses [UniFFiPfsCoreBridge] automatically if `libpfs_sdk_ffi.so` is present in the APK;
 * otherwise falls back transparently to [InMemoryPfsCoreBridge] for M0 preview/validation.
 * Holds ZERO separate Android task queue (Core `jobs` is the sole durable queue).
 */
class PfsApplication : Application() {

    lateinit var coreBridge: PfsCoreBridge
        private set

    lateinit var grantTracker: SourceGrantTracker
        private set

    lateinit var workRunner: PfsWorkRunner
        private set

    lateinit var directReadController: DirectReadController
        private set

    override fun onCreate() {
        super.onCreate()
        coreBridge = if (UniFFiNativeSymbols.tryLoadLibrary()) {
            UniFFiPfsCoreBridge()
        } else {
            InMemoryPfsCoreBridge()
        }
        grantTracker = SourceGrantTracker(coreBridge)
        (coreBridge as? InMemoryPfsCoreBridge)?.listSourceGrants()?.forEach { grant ->
            grantTracker.recordGrant(
                sourceId = grant.sourceId,
                kind = grant.kind,
                displayName = grant.displayName,
                treeUriOrBucket = grant.treeUriOrBucket,
                accessLevel = grant.accessLevel,
                grantedOriginIds = grant.grantedOriginIds,
            )
        }
        val uploader = if (coreBridge is InMemoryPfsCoreBridge && BuildConfig.DEBUG) {
            object : dev.pfs.mobile.worker.ChunkUploader {
                override fun uploadFromOffset(
                    job: dev.pfs.mobile.core.JobRecord,
                    checkpoint: dev.pfs.mobile.core.JobCheckpoint,
                ): dev.pfs.mobile.worker.UploadResult =
                    dev.pfs.mobile.worker.UploadResult.UploadedPendingPublish(
                        spaceId = "space-mobile-demo",
                        requestDigest = "job:${job.dedupKey}:${job.inputRev}",
                        confirmedParts = (checkpoint.uploadedPartNumbers + listOf(1, 2, 3)).distinct().sorted(),
                        confirmedCipherBytes = checkpoint.totalCipherBytes,
                    )
            }
        } else {
            dev.pfs.mobile.worker.UnwiredChunkUploader
        }
        workRunner = PfsWorkRunner(core = coreBridge, grantTracker = grantTracker, uploader = uploader)
        directReadController = DirectReadController(core = coreBridge)
    }
}
