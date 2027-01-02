package dev.pfs.mobile.worker

import dev.pfs.mobile.core.DecisionSource
import dev.pfs.mobile.core.ErrorCode
import dev.pfs.mobile.core.JobCheckpoint
import dev.pfs.mobile.core.JobKind
import dev.pfs.mobile.core.JobPauseReason
import dev.pfs.mobile.core.JobRecord
import dev.pfs.mobile.core.OperationReceipt
import dev.pfs.mobile.core.OperationState
import dev.pfs.mobile.core.PfsCoreBridge
import dev.pfs.mobile.core.PfsError
import dev.pfs.mobile.core.ReceiptKind
import dev.pfs.mobile.sources.SourceGrantTracker

/**
 * Pure Kotlin execution engine invoked by [PfsSyncWorker] on wakeup.
 *
 * Enforces TDD v2.5 §11.2 & M01/M03:
 * - Zero second business queue: every wakeup claims exclusively from Core's durable `jobs` queue.
 * - Verifies active source grant before reading/uploading; if revoked, pauses job cleanly.
 * - Duplicate wakeups or process restarts reconcile against original `opId` + checkpoint without
 *   duplicating assets or claiming `COMMITTED_REMOTE` before a publisher terminal receipt arrives.
 */
class PfsWorkRunner(
    private val core: PfsCoreBridge,
    private val grantTracker: SourceGrantTracker,
    private val uploader: ChunkUploader = UnwiredChunkUploader,
    private val clockMs: () -> Long = { System.currentTimeMillis() },
) {
    sealed interface RunOutcome {
        data object Idle : RunOutcome
        data class Progressed(val jobId: String, val opId: String?, val status: OperationState) : RunOutcome
        data class Paused(val jobId: String, val reason: JobPauseReason) : RunOutcome
        data class RetryableFailure(val jobId: String, val error: PfsError) : RunOutcome
        data class NeedsReview(val jobId: String, val error: PfsError) : RunOutcome
    }

    /**
     * Claims at most one runnable job from Core's durable queue and executes a resumable step.
     */
    fun runOnce(workerTag: String = "workmanager-wake"): RunOutcome {
        val job = core.claimNextRunnableJob(
            workerTag = workerTag,
            allowedKinds = setOf(JobKind.COLLECT_UPLOAD, JobKind.RECONCILE_RECEIPT),
        ) ?: return RunOutcome.Idle

        val claimToken = job.claimToken
            ?: return RunOutcome.Idle

        return when (job.kind) {
            JobKind.COLLECT_UPLOAD -> executeCollectUpload(job, claimToken)
            JobKind.RECONCILE_RECEIPT -> reconcileReceipt(job, claimToken)
            else -> {
                core.pauseJob(job.jobId, JobPauseReason.USER_PAUSED)
                RunOutcome.Paused(job.jobId, JobPauseReason.USER_PAUSED)
            }
        }
    }

    private fun executeCollectUpload(job: JobRecord, claimToken: String): RunOutcome {
        // 1. Fail loudly if COLLECT_UPLOAD lacks a stable opId (never substitute jobId).
        val opId = job.opId
        if (opId.isNullOrBlank()) {
            val err = PfsError(
                code = ErrorCode.INVALID_INPUT,
                message = "COLLECT_UPLOAD job ${job.jobId} is missing opId (import_id).",
                retryable = false,
                nextStep = "Cancel malformed job and re-enqueue with an explicit import_id.",
            )
            core.markJobNeedsReview(job.jobId, err)
            return RunOutcome.NeedsReview(job.jobId, err)
        }

        // 2. Check existing receipt first so restart/retry after upload never re-uploads blindly (M03).
        val existing = core.reconcileOperationAfterRestart(opId)
        val existingTerm = existing?.terminal
        if (existingTerm != null &&
            existingTerm.decisionSource == DecisionSource.PUBLISHER &&
            !existingTerm.decisionEpoch.isNullOrBlank() &&
            existingTerm.decisionSeq != null
        ) {
            core.completeJob(job.jobId, claimToken, existingTerm)
            return RunOutcome.Progressed(job.jobId, opId, existingTerm.status)
        }

        // 3. Re-verify source grant BEFORE touching source content (M01).
        val sourceId = job.sourceId
        if (sourceId != null && !grantTracker.hasActiveReadPermission(sourceId, job.originId)) {
            val err = PfsError(
                code = ErrorCode.PERMISSION_REQUIRED,
                message = "Source read grant missing or revoked for $sourceId.",
                retryable = false,
                nextStep = "Re-authorize the source and resume queued upload.",
                opId = opId,
            )
            core.pauseJob(job.jobId, JobPauseReason.PERMISSION_REQUIRED, err)
            return RunOutcome.Paused(job.jobId, JobPauseReason.PERMISSION_REQUIRED)
        }

        // 4. Resume strictly from Core's persisted checkpoint offset.
        val cp = job.checkpoint ?: JobCheckpoint(sourceInputRev = job.inputRev)
        if (cp.sourceInputRev != job.inputRev) {
            val err = PfsError(
                code = ErrorCode.REV_CONFLICT,
                message = "Source input changed since job was queued; refusing to reuse old session.",
                retryable = false,
                nextStep = "Re-preview and enqueue a fresh collect job.",
                opId = opId,
            )
            core.markJobNeedsReview(job.jobId, err)
            return RunOutcome.NeedsReview(job.jobId, err)
        }

        return when (val uploadResult = uploader.uploadFromOffset(job, cp)) {
            is UploadResult.UploadedPendingPublish -> {
                if (cp.totalCipherBytes > 0L && uploadResult.confirmedCipherBytes != cp.totalCipherBytes) {
                    val err = PfsError(
                        code = ErrorCode.INTEGRITY_FAILED,
                        message = "Uploaded byte count (${uploadResult.confirmedCipherBytes}) does not match expected ciphertext size (${cp.totalCipherBytes}).",
                        retryable = false,
                        nextStep = "Keep job in needs_review and reconcile remote target before retrying.",
                        opId = opId,
                    )
                    core.markJobNeedsReview(job.jobId, err)
                    return RunOutcome.NeedsReview(job.jobId, err)
                }

                val finalCheckpoint = cp.copy(
                    confirmedCipherOffset = uploadResult.confirmedCipherBytes,
                    uploadedPartNumbers = uploadResult.confirmedParts,
                )
                core.advanceJobCheckpoint(job.jobId, claimToken, finalCheckpoint)

                // Upload completion yields LOCAL_ACCEPTANCE / PENDING_PUBLISH — NEVER COMMITTED_REMOTE (M03).
                // Reuse existing local receiptId when present so retries stay idempotent.
                val localReceiptId = existing?.localAcceptance?.receiptId ?: "rcpt-local-$opId"
                val pendingReceipt = OperationReceipt(
                    receiptId = localReceiptId,
                    opId = opId,
                    spaceId = uploadResult.spaceId,
                    requestDigest = uploadResult.requestDigest,
                    receiptKind = ReceiptKind.LOCAL_ACCEPTANCE,
                    status = OperationState.PENDING_PUBLISH,
                    decisionSource = null,
                    decisionEpoch = null,
                    decisionSeq = null,
                    updatedAtMs = clockMs(),
                )
                core.completeJob(job.jobId, claimToken, pendingReceipt)
                RunOutcome.Progressed(job.jobId, pendingReceipt.opId, OperationState.PENDING_PUBLISH)
            }
            is UploadResult.TransientFailure -> {
                core.advanceJobCheckpoint(job.jobId, claimToken, uploadResult.updatedCheckpoint)
                core.pauseJob(job.jobId, JobPauseReason.SOURCE_OFFLINE, uploadResult.error)
                RunOutcome.RetryableFailure(job.jobId, uploadResult.error)
            }
            is UploadResult.UnknownOutcome -> {
                core.markJobNeedsReview(job.jobId, uploadResult.error)
                RunOutcome.NeedsReview(job.jobId, uploadResult.error)
            }
        }
    }

    private fun reconcileReceipt(job: JobRecord, claimToken: String): RunOutcome {
        val opId = job.opId ?: return RunOutcome.Idle
        val record = core.reconcileOperationAfterRestart(opId) ?: return RunOutcome.Idle
        val terminal = record.terminal
        val hasValidPublisherProof = terminal != null &&
            terminal.decisionSource == DecisionSource.PUBLISHER &&
            !terminal.decisionEpoch.isNullOrBlank() &&
            terminal.decisionSeq != null

        return if (hasValidPublisherProof) {
            core.completeJob(job.jobId, claimToken, terminal!!)
            RunOutcome.Progressed(job.jobId, opId, terminal.status)
        } else {
            // Still awaiting publisher terminal receipt; reuse existing local receiptId honestly.
            val local = record.localAcceptance ?: OperationReceipt(
                receiptId = "rcpt-local-$opId",
                opId = opId,
                spaceId = record.command.spaceId,
                requestDigest = record.command.requestDigest,
                receiptKind = ReceiptKind.LOCAL_ACCEPTANCE,
                status = OperationState.PENDING_PUBLISH,
                updatedAtMs = clockMs(),
            )
            core.completeJob(job.jobId, claimToken, local)
            RunOutcome.Progressed(job.jobId, opId, OperationState.PENDING_PUBLISH)
        }
    }
}

interface ChunkUploader {
    fun uploadFromOffset(job: JobRecord, checkpoint: JobCheckpoint): UploadResult
}

sealed interface UploadResult {
    data class UploadedPendingPublish(
        val spaceId: String,
        val requestDigest: String,
        val confirmedParts: List<Int>,
        val confirmedCipherBytes: Long,
    ) : UploadResult

    data class TransientFailure(
        val updatedCheckpoint: JobCheckpoint,
        val error: PfsError,
    ) : UploadResult

    data class UnknownOutcome(
        val error: PfsError,
    ) : UploadResult
}

/**
 * Fail-closed default uploader preventing production builds from falsely reporting uploads complete
 * before `sdk/bindings` native transfer APIs are wired.
 */
object UnwiredChunkUploader : ChunkUploader {
    override fun uploadFromOffset(job: JobRecord, checkpoint: JobCheckpoint): UploadResult =
        UploadResult.UnknownOutcome(
            PfsError(
                code = ErrorCode.FEATURE_DISABLED,
                message = "Native chunk uploader is not wired yet for job ${job.jobId}.",
                retryable = false,
                nextStep = "Link libpfs_sdk_ffi.so transfer module or inject a test/preview uploader.",
                opId = job.opId,
            )
        )
}
