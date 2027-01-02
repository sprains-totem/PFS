package dev.pfs.mobile

import dev.pfs.mobile.core.CollectJobRequest
import dev.pfs.mobile.core.ErrorCode
import dev.pfs.mobile.core.InMemoryPfsCoreBridge
import dev.pfs.mobile.core.JobPauseReason
import dev.pfs.mobile.core.JobState
import dev.pfs.mobile.core.MediaAccessLevel
import dev.pfs.mobile.core.ObservationStatus
import dev.pfs.mobile.core.PfsCoreException
import dev.pfs.mobile.core.SourceKind
import dev.pfs.mobile.core.SourceObservation
import dev.pfs.mobile.sources.SourceGrantTracker
import dev.pfs.mobile.worker.PfsWorkRunner
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test

/**
 * Acceptance tests for TDD v2.5 Appendix D.2.3 case M01:
 * - Partial media grants never mark ungranted items as deleted.
 * - Revoking SAF permission pauses dependent Core jobs and preserves items/checkpoints.
 * - Duplicate WorkManager wakeups do NOT create duplicate jobs or duplicate assets.
 * - Mobile v1 rejects disallowed vault creation / hardlink / publisher / GC operations.
 */
class M01SourceGrantAndQueueTest {

    @Test
    fun partialMediaGrantHidesUngrantedItemsWithoutDeleting() {
        val core = InMemoryPfsCoreBridge(seedDemoData = false)
        val tracker = SourceGrantTracker(core)

        val fullGrant = tracker.recordGrant(
            sourceId = "src-ms",
            kind = SourceKind.MEDIA_STORE,
            displayName = "Photos",
            treeUriOrBucket = "media://all",
            accessLevel = MediaAccessLevel.FULL,
            grantedOriginIds = setOf("o1", "o2"),
        )
        val obs1 = SourceObservation(
            sourceId = "src-ms", originId = "o1", incarnation = "inc1",
            name = "a.jpg", mimeType = "image/jpeg", kind = "photo",
            sizeBytes = 1000L, mtimeMs = 1L, contentUri = "content://ms/1",
        )
        val obs2 = SourceObservation(
            sourceId = "src-ms", originId = "o2", incarnation = "inc1",
            name = "b.jpg", mimeType = "image/jpeg", kind = "photo",
            sizeBytes = 2000L, mtimeMs = 2L, contentUri = "content://ms/2",
        )
        val firstSync = tracker.ingestBatch(fullGrant, listOf(obs1, obs2))
        assertEquals(2, firstSync.visibleCount)
        assertEquals(0, firstSync.deletedCount)

        // Shrink access to PARTIAL containing only o1. o2 must become HIDDEN_UNGRANTED, never deleted.
        val partialGrant = tracker.recordGrant(
            sourceId = "src-ms",
            kind = SourceKind.MEDIA_STORE,
            displayName = "Photos",
            treeUriOrBucket = "media://all",
            accessLevel = MediaAccessLevel.PARTIAL,
            grantedOriginIds = setOf("o1"),
        )
        val partialSync = tracker.ingestBatch(partialGrant, listOf(obs1))
        assertEquals(1, partialSync.visibleCount)
        assertEquals(1, partialSync.hiddenUngrantedCount)
        assertEquals(0, partialSync.deletedCount)
        assertTrue(partialSync.needsReauthorization)

        val tracked = core.listTrackedObservations("src-ms").associateBy { it.originId }
        assertEquals(ObservationStatus.VISIBLE, tracked.getValue("o1").status)
        assertEquals(ObservationStatus.HIDDEN_UNGRANTED, tracked.getValue("o2").status)
    }

    @Test
    fun safRevocationPausesJobsAndAllowsResumeAfterReauthorization() {
        val core = InMemoryPfsCoreBridge(seedDemoData = false)
        val tracker = SourceGrantTracker(core)

        val grant = tracker.recordGrant(
            sourceId = "src-saf",
            kind = SourceKind.SAF_TREE,
            displayName = "Scans",
            treeUriOrBucket = "content://saf/scans",
            accessLevel = MediaAccessLevel.FULL,
            grantedOriginIds = setOf("doc-1"),
        )
        tracker.ingestBatch(
            grant,
            listOf(
                SourceObservation(
                    sourceId = "src-saf", originId = "doc-1", incarnation = "v1",
                    name = "contract.pdf", mimeType = "application/pdf", kind = "document",
                    sizeBytes = 5000L, mtimeMs = 1L, contentUri = "content://saf/scans/doc-1",
                )
            ),
        )
        val job = core.enqueueCollectJob(
            CollectJobRequest(
                importId = "op-saf-1",
                spaceId = "space-mobile-demo",
                sourceId = "src-saf",
                originId = "doc-1",
                displayName = "contract.pdf",
                plainSizeBytes = 5000L,
                plainSha256 = "abc123",
                inputRev = "r1",
                targetInstanceId = "inst-s3-primary",
                targetBindingRev = 3L,
            )
        )

        val revoked = tracker.markRevoked("src-saf")
        assertEquals(0, revoked.deletedCount)
        assertEquals(1, revoked.pausedPermissionCount)
        assertTrue(revoked.pausedJobIds.contains(job.jobId))
        val pausedJob = core.listJobs().first { it.jobId == job.jobId }
        assertEquals(JobState.PAUSED, pausedJob.state)
        assertEquals(JobPauseReason.PERMISSION_REQUIRED, pausedJob.pauseReason)

        // Worker wakeup while revoked keeps job paused without deleting anything.
        val fakeUploader = object : dev.pfs.mobile.worker.ChunkUploader {
            override fun uploadFromOffset(
                job: dev.pfs.mobile.core.JobRecord,
                checkpoint: dev.pfs.mobile.core.JobCheckpoint,
            ) = dev.pfs.mobile.worker.UploadResult.UploadedPendingPublish(
                spaceId = "space-mobile-demo",
                requestDigest = "job:${job.dedupKey}:${job.inputRev}",
                confirmedParts = listOf(1),
                confirmedCipherBytes = checkpoint.totalCipherBytes,
            )
        }
        val runner = PfsWorkRunner(core, tracker, uploader = fakeUploader)
        assertEquals(PfsWorkRunner.RunOutcome.Idle, runner.runOnce("wake-1"))

        // Reauthorize syncs updated grant to Core AND restores queued state so worker can continue.
        tracker.reauthorize("src-saf", MediaAccessLevel.FULL, setOf("doc-1"))
        val resumedJob = core.listJobs().first { it.jobId == job.jobId }
        assertEquals(JobState.QUEUED, resumedJob.state)
        assertEquals(ObservationStatus.VISIBLE, core.listTrackedObservations("src-saf").first().status)
        val runOutcome = runner.runOnce("wake-2")
        assertTrue(runOutcome is PfsWorkRunner.RunOutcome.Progressed)
    }

    @Test
    fun duplicateWakeupsAndOverlappingSourcesDoNotDuplicateAssetsOrJobs() {
        val core = InMemoryPfsCoreBridge(seedDemoData = false)
        val tracker = SourceGrantTracker(core)

        val g1 = tracker.recordGrant("src-a", SourceKind.MEDIA_STORE, "A", "media://a", MediaAccessLevel.FULL, setOf("same-id"))
        val g2 = tracker.recordGrant("src-b", SourceKind.SAF_TREE, "B", "content://b", MediaAccessLevel.FULL, setOf("same-id"))
        val obsA = SourceObservation("src-a", "same-id", "inc-x", "photo.jpg", "image/jpeg", "photo", 10L, 1L, "content://a")
        val obsB = SourceObservation("src-b", "same-id", "inc-x", "photo.jpg", "image/jpeg", "photo", 10L, 1L, "content://b")

        tracker.ingestBatch(g1, listOf(obsA))
        val overlap = tracker.ingestBatch(g2, listOf(obsB))
        assertEquals(1, overlap.deduplicatedOverlapCount)

        val req = CollectJobRequest(
            importId = "op-dedup-1",
            spaceId = "space-mobile-demo",
            sourceId = "src-a",
            originId = "same-id",
            displayName = "photo.jpg",
            plainSizeBytes = 10L,
            plainSha256 = "deadbeef",
            inputRev = "r1",
            targetInstanceId = "inst-s3-primary",
            targetBindingRev = 3L,
        )
        val j1 = core.enqueueCollectJob(req)
        val j2 = core.enqueueCollectJob(req)
        assertEquals(j1.jobId, j2.jobId)
        assertEquals(1, core.listJobs().size)

        val fakeUploader = object : dev.pfs.mobile.worker.ChunkUploader {
            override fun uploadFromOffset(
                job: dev.pfs.mobile.core.JobRecord,
                checkpoint: dev.pfs.mobile.core.JobCheckpoint,
            ) = dev.pfs.mobile.worker.UploadResult.UploadedPendingPublish(
                spaceId = "space-mobile-demo",
                requestDigest = "job:${job.dedupKey}:${job.inputRev}",
                confirmedParts = listOf(1),
                confirmedCipherBytes = checkpoint.totalCipherBytes,
            )
        }
        val runner = PfsWorkRunner(core, tracker, uploader = fakeUploader)
        val first = runner.runOnce("wake-dup-1")
        val second = runner.runOnce("wake-dup-2")
        assertTrue(first is PfsWorkRunner.RunOutcome.Progressed)
        assertEquals(PfsWorkRunner.RunOutcome.Idle, second)
        assertEquals(1, core.listReceipts().size)
    }

    @Test
    fun unwiredDefaultUploaderFailsClosedIntoNeedsReview() {
        val core = InMemoryPfsCoreBridge(seedDemoData = false)
        val tracker = SourceGrantTracker(core)
        tracker.recordGrant("src-ms", SourceKind.MEDIA_STORE, "Photos", "media://all", MediaAccessLevel.FULL, setOf("p1"))
        core.enqueueCollectJob(
            CollectJobRequest(
                importId = "op-unwired",
                spaceId = "space-mobile-demo",
                sourceId = "src-ms",
                originId = "p1",
                displayName = "a.jpg",
                plainSizeBytes = 100L,
                plainSha256 = "abc",
                inputRev = "r1",
                targetInstanceId = "inst-s3-primary",
                targetBindingRev = 3L,
            )
        )
        val outcome = PfsWorkRunner(core, tracker).runOnce("wake-unwired")
        assertTrue(outcome is PfsWorkRunner.RunOutcome.NeedsReview)
        assertEquals(ErrorCode.FEATURE_DISABLED, (outcome as PfsWorkRunner.RunOutcome.NeedsReview).error.code)
    }

    @Test
    fun mobileV1ScopeRejectsVaultCreationHardlinksPublisherAndGc() {
        val core = InMemoryPfsCoreBridge(seedDemoData = false)
        val desc = core.describe()
        assertEquals(false, desc.mobileScope.vaultCreation)
        assertEquals(false, desc.mobileScope.hardlinkOps)
        assertEquals(false, desc.mobileScope.authoritativePublisher)
        assertEquals(false, desc.mobileScope.remoteGc)

        for (action in listOf("vault.create", "hardlink.merge", "publisher.handoff", "gc.dispatch")) {
            try {
                core.rejectUnsupportedMobileAction(action)
                fail("Expected FEATURE_DISABLED for $action")
            } catch (ex: PfsCoreException) {
                assertEquals(ErrorCode.FEATURE_DISABLED, ex.error.code)
            }
        }
    }
}
