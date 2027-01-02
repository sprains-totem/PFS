package dev.pfs.mobile.core

/**
 * Language-neutral Core SDK contract exposed to Android via UniFFI / C ABI (`sdk/bindings/`).
 *
 * Explicitly scoped for Android v1 (TDD v2.5 §6.2.1, §6.3, §11.2, ADR 0001):
 * - Reader + collector + durable queue client.
 * - NO vault creation.
 * - NO desktop hardlink enumeration/rewrite operations.
 * - NO authoritative publisher sequencer / epoch handoff.
 * - NO remote GC dispatch.
 */
interface PfsCoreBridge {
    fun describe(): VersionsAndFeatures

    fun listStoragePlugins(): List<PluginDescriptor>

    fun listStorageInstances(): List<StorageInstanceState>

    fun probeStorage(instanceId: String, allowWriteTest: Boolean = false): CapabilityReport

    // Source observation (read-only; M01 partial/revoked grant safety)
    fun attachSource(grant: SourceGrant, options: ScanOptions = ScanOptions()): JobRecord

    fun syncSourceObservation(
        grant: SourceGrant,
        observations: List<SourceObservation>,
    ): SourceSyncResult

    fun listTrackedObservations(sourceId: String? = null): List<SourceObservation>

    // Query & browse
    fun listChildren(nodeId: String, cursor: String? = null, pageSize: Int = 50): Page<NodeItem>

    fun query(rule: QueryRule, anchor: QueryAnchor? = null, cursor: String? = null): Page<AssetSummary>

    fun facets(rule: QueryRule, dimension: String, cursor: String? = null): Page<Bucket>

    fun explain(viewId: String?, assetId: String, anchor: QueryAnchor): ExplainResult

    fun locations(assetId: String): OriginsAndProtection

    // Command preview -> commit -> receipt (§8.1, M03)
    fun previewCommand(command: OperationCommand): CommandPlan

    fun commitCommand(planId: String, opId: String): OperationReceipt

    fun getOperationReceipt(opId: String): OperationReceiptRecord?

    fun listReceipts(spaceId: String? = null): List<OperationReceiptRecord>

    fun applyPublisherTerminalReceipt(receipt: OperationReceipt): OperationReceiptRecord

    fun reconcileOperationAfterRestart(opId: String): OperationReceiptRecord?

    // Direct content read & cache management (§7.3, §7.4.3, M02)
    fun openContent(assetId: String, revId: String? = null, purpose: ReadPurpose): ReadHandle

    fun readAt(
        handle: ReadHandle,
        offset: Long,
        length: Int,
        allowFullDownload: Boolean = false,
        cancelToken: CancelToken = CancelToken(),
    ): RangeReadResponse

    fun closeHandle(handle: ReadHandle)

    fun evictCache(targetId: String? = null): EvictResult

    // Single durable `jobs` queue owned exclusively by Core (M01 / M03; zero second queue in Android).
    fun enqueueCollectJob(request: CollectJobRequest): JobRecord

    fun claimNextRunnableJob(
        workerTag: String,
        allowedKinds: Set<JobKind> = setOf(JobKind.COLLECT_UPLOAD, JobKind.SOURCE_SCAN, JobKind.RECONCILE_RECEIPT),
    ): JobRecord?

    fun advanceJobCheckpoint(jobId: String, claimToken: String, checkpoint: JobCheckpoint): JobRecord

    fun pauseJob(jobId: String, reason: JobPauseReason, error: PfsError? = null): JobRecord

    fun markJobNeedsReview(jobId: String, error: PfsError): JobRecord

    fun completeJob(jobId: String, claimToken: String, receipt: OperationReceipt): JobRecord

    fun resumeJob(jobId: String): JobRecord

    fun resumeJobsForSource(sourceId: String): List<JobRecord>

    fun cancelJob(jobId: String): JobRecord

    fun listJobs(states: Set<JobState>? = null): List<JobRecord>

    /**
     * Explicit boundary guard for disallowed v1 mobile actions (vault creation, hardlink ops,
     * authoritative publisher, remote GC). Always throws [PfsCoreException] with [ErrorCode.FEATURE_DISABLED].
     */
    fun rejectUnsupportedMobileAction(actionName: String): Nothing {
        throw PfsCoreException(
            PfsError(
                code = ErrorCode.FEATURE_DISABLED,
                message = "Action '$actionName' is disabled in mobile v1 (reader/collector/queue client).",
                retryable = false,
                nextStep = "Run this operation on Desktop or an authorized Worker host.",
            )
        )
    }
}
