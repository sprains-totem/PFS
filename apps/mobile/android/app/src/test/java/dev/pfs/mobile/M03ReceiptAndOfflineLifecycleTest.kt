package dev.pfs.mobile

import dev.pfs.mobile.core.CollectJobRequest
import dev.pfs.mobile.core.ConflictDetail
import dev.pfs.mobile.core.DecisionSource
import dev.pfs.mobile.core.ErrorCode
import dev.pfs.mobile.core.InMemoryPfsCoreBridge
import dev.pfs.mobile.core.MediaAccessLevel
import dev.pfs.mobile.core.OperationReceipt
import dev.pfs.mobile.core.OperationState
import dev.pfs.mobile.core.PfsCoreException
import dev.pfs.mobile.core.PfsError
import dev.pfs.mobile.core.ReceiptKind
import dev.pfs.mobile.core.SourceKind
import dev.pfs.mobile.core.VerificationLevel
import dev.pfs.mobile.sources.SourceGrantTracker
import dev.pfs.mobile.storage.ReleaseSourceSafetyGate
import dev.pfs.mobile.ui.components.MobileDisplayStatus
import dev.pfs.mobile.ui.components.ReceiptStatusMapper
import dev.pfs.mobile.worker.PfsWorkRunner
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test

/**
 * Acceptance tests for TDD v2.5 Appendix D.2.3 case M03 & §7.3:
 * - Upload completion while publisher is offline stays `本地已受理·待发布`, NEVER `已同步提交`.
 * - Restart reconciles by `opId` + `requestDigest`; reusing `opId` with altered params conflicts.
 * - Publisher `COMMITTED_REMOTE` with `(epoch, seq)` transitions to `已同步提交`.
 * - Publisher `CONFLICT` transitions to `冲突` and preserves user input.
 * - Releasing a local original is blocked until ALL §7.3 conditions hold (including distinct backup domain).
 */
class M03ReceiptAndOfflineLifecycleTest {

    @Test
    fun offlineUploadStaysPendingPublishUntilPublisherTerminalReceipt() {
        val core = InMemoryPfsCoreBridge(seedDemoData = false)
        val tracker = SourceGrantTracker(core)
        tracker.recordGrant("src-ms", SourceKind.MEDIA_STORE, "Photos", "media://all", MediaAccessLevel.FULL, setOf("p1"))

        val req = CollectJobRequest(
            importId = "op-m03-1",
            spaceId = "space-mobile-demo",
            sourceId = "src-ms",
            originId = "p1",
            displayName = "trip.heic",
            plainSizeBytes = 2048L,
            plainSha256 = "hash-p1",
            inputRev = "r1",
            targetInstanceId = "inst-s3-primary",
            targetBindingRev = 3L,
            userInputSummary = "加入「秋游」相册",
        )
        core.enqueueCollectJob(req)

        // Before upload finishes: PENDING_UPLOAD (`待上传`).
        val beforeUpload = core.getOperationReceipt("op-m03-1")!!
        assertEquals(MobileDisplayStatus.PENDING_UPLOAD, ReceiptStatusMapper.primaryStatus(beforeUpload))
        assertFalse(ReleaseSourceSafetyGate.evaluate(beforeUpload).canOfferSystemTrash)

        // Execute upload while publisher is offline -> ACCEPTED_LOCAL_PENDING_PUBLISH (`本地已受理·待发布`).
        val fakeUploader = object : dev.pfs.mobile.worker.ChunkUploader {
            override fun uploadFromOffset(
                job: dev.pfs.mobile.core.JobRecord,
                checkpoint: dev.pfs.mobile.core.JobCheckpoint,
            ) = dev.pfs.mobile.worker.UploadResult.UploadedPendingPublish(
                spaceId = "space-mobile-demo",
                requestDigest = beforeUpload.command.requestDigest,
                confirmedParts = listOf(1),
                confirmedCipherBytes = checkpoint.totalCipherBytes,
            )
        }
        val runner = PfsWorkRunner(core, tracker, uploader = fakeUploader)
        val outcome = runner.runOnce("wake-after-restart")
        assertEquals(
            OperationState.PENDING_PUBLISH,
            (outcome as PfsWorkRunner.RunOutcome.Progressed).status,
        )
        val afterUpload = core.reconcileOperationAfterRestart("op-m03-1")!!
        assertEquals(MobileDisplayStatus.ACCEPTED_LOCAL_PENDING_PUBLISH, ReceiptStatusMapper.primaryStatus(afterUpload))
        assertFalse(afterUpload.isSyncedCommitted)
        assertFalse(ReleaseSourceSafetyGate.evaluate(afterUpload).canOfferSystemTrash)

        // Reusing the same import_id with changed parameters MUST conflict (D14 / §8.1).
        try {
            core.enqueueCollectJob(req.copy(plainSha256 = "different-hash"))
            fail("Expected REV_CONFLICT when reusing import_id with changed digest")
        } catch (ex: PfsCoreException) {
            assertEquals(ErrorCode.REV_CONFLICT, ex.error.code)
        }

        // Publisher comes back and commits remotely with (epoch, seq).
        val terminal = OperationReceipt(
            receiptId = "rcpt-term-m03-1",
            opId = "op-m03-1",
            spaceId = "space-mobile-demo",
            requestDigest = afterUpload.command.requestDigest,
            receiptKind = ReceiptKind.TERMINAL,
            status = OperationState.COMMITTED_REMOTE,
            decisionSource = DecisionSource.PUBLISHER,
            decisionEpoch = "ep-desktop-1",
            decisionSeq = 101L,
            updatedAtMs = 999L,
        )
        val committed = core.applyPublisherTerminalReceipt(terminal)
        assertEquals(MobileDisplayStatus.SYNCED_COMMITTED, ReceiptStatusMapper.primaryStatus(committed))
        assertTrue(committed.isSyncedCommitted)

        // Still blocked from releasing original because backup coverage & restore drill are absent (§7.3).
        assertFalse(ReleaseSourceSafetyGate.evaluate(committed).canOfferSystemTrash)

        // Same failure domain backup MUST NOT count as independent backup!
        core.simulateBackupVerification("op-m03-1", backupFailureDomain = "cloud-account-a", restoreDrillPassed = true)
        val sameDomain = core.getOperationReceipt("op-m03-1")!!
        assertFalse(ReleaseSourceSafetyGate.evaluate(sameDomain).canOfferSystemTrash)

        // Distinct failure domain + DECRYPT_PLAINTEXT + restore drill unlocks §7.3 prompt.
        core.simulateBackupVerification("op-m03-1", backupFailureDomain = "cloud-account-b", restoreDrillPassed = true)
        val fullyCovered = core.getOperationReceipt("op-m03-1")!!
        assertEquals(
            listOf(MobileDisplayStatus.SYNCED_COMMITTED, MobileDisplayStatus.BACKUP_COVERED),
            ReceiptStatusMapper.statusBadges(fullyCovered),
        )
        assertEquals(VerificationLevel.DECRYPT_PLAINTEXT, fullyCovered.verificationLevel)
        assertTrue(ReleaseSourceSafetyGate.evaluate(fullyCovered).canOfferSystemTrash)
    }

    @Test
    fun publisherConflictRejectedAndNeedsReviewNeverShowSyncedAndPreserveUserInput() {
        val core = InMemoryPfsCoreBridge(seedDemoData = false)
        val tracker = SourceGrantTracker(core)
        tracker.recordGrant("src-ms", SourceKind.MEDIA_STORE, "Photos", "media://all", MediaAccessLevel.FULL, setOf("p2"))

        val job = core.enqueueCollectJob(
            CollectJobRequest(
                importId = "op-m03-conflict",
                spaceId = "space-mobile-demo",
                sourceId = "src-ms",
                originId = "p2",
                displayName = "invoice.pdf",
                plainSizeBytes = 1000L,
                plainSha256 = "hash-p2",
                inputRev = "r1",
                targetInstanceId = "inst-s3-primary",
                targetBindingRev = 3L,
                userInputSummary = "用户自定义备注：12月差旅",
            )
        )

        // Unknown transport outcome -> NEEDS_REVIEW (never synced success).
        core.markJobNeedsReview(
            job.jobId,
            PfsError(ErrorCode.RETRY_LATER, "Timeout waiting for upload response", true, "Reconcile receipt."),
        )
        val reviewing = core.getOperationReceipt("op-m03-conflict")!!
        assertEquals(MobileDisplayStatus.ACCEPTED_LOCAL_PENDING_PUBLISH, ReceiptStatusMapper.primaryStatus(reviewing))
        assertFalse(reviewing.isSyncedCommitted)

        // Publisher responds with CONFLICT preserving user input.
        val conflictReceipt = OperationReceipt(
            receiptId = "rcpt-term-conflict",
            opId = "op-m03-conflict",
            spaceId = "space-mobile-demo",
            requestDigest = reviewing.command.requestDigest,
            receiptKind = ReceiptKind.TERMINAL,
            status = OperationState.CONFLICT,
            decisionSource = DecisionSource.PUBLISHER,
            decisionEpoch = "ep-desktop-1",
            decisionSeq = 102L,
            conflictDetail = ConflictDetail(
                reason = "REV_CONFLICT",
                localValue = "invoice_local.pdf",
                remoteValue = "invoice_remote.pdf",
                preservedUserInput = "用户自定义备注：12月差旅",
            ),
            updatedAtMs = 1000L,
        )
        val conflicted = core.applyPublisherTerminalReceipt(conflictReceipt)
        assertEquals(MobileDisplayStatus.CONFLICT, ReceiptStatusMapper.primaryStatus(conflicted))
        assertEquals("用户自定义备注：12月差旅", conflicted.terminal?.conflictDetail?.preservedUserInput)
        assertFalse(conflicted.isSyncedCommitted)
        assertFalse(ReleaseSourceSafetyGate.evaluate(conflicted).canOfferSystemTrash)

        // Distinct REJECTED status mapping.
        val rejectedRecord = conflicted.copy(
            terminal = conflictReceipt.copy(status = OperationState.REJECTED, decisionSeq = 103L),
        )
        assertEquals(MobileDisplayStatus.REJECTED, ReceiptStatusMapper.primaryStatus(rejectedRecord))

        // Log redaction covers AWS query secrets and Turkish dotted I without shifting indices.
        val redacted = dev.pfs.mobile.core.redactLogText("İ header X-Amz-Credential=SECRET123&X-Amz-Signature=SIG456")
        assertFalse(redacted.contains("SECRET123"))
        assertFalse(redacted.contains("SIG456"))
    }

    @Test
    fun cacheEvictionSkipsPendingConflictPinnedAndLocalOnlyAssets() {
        val core = InMemoryPfsCoreBridge(seedDemoData = true)
        val res = core.evictCache()
        // In demo seed: local-only (asset-local-1), pending (asset-pending-2), conflict (asset-conflict-5)
        // must all be skipped.
        assertEquals(0, res.evictedCount)
        assertEquals(3, res.skippedReasons.size)
    }
}
