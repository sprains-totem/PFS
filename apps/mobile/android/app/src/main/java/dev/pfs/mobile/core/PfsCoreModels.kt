package dev.pfs.mobile.core

import kotlinx.serialization.Serializable

/**
 * Structured domain error codes matching Rust `core/model/src/error.rs` (TDD v2.5 §6.3).
 */
@Serializable
enum class ErrorCode(val retryableByDefault: Boolean = false) {
    SOURCE_OFFLINE(retryableByDefault = true),
    PERMISSION_REQUIRED,
    READ_ONLY_VIEW,
    AMBIGUOUS_ACTION,
    REV_CONFLICT,
    UNSUPPORTED_COMMAND_SCHEMA,
    RULE_UNAVAILABLE,
    CURSOR_EXPIRED,
    QUOTA,
    RETRY_LATER(retryableByDefault = true),
    INTEGRITY_FAILED,
    FORK_DETECTED,
    INCOMPLETE_BACKUP,
    STALE_PLAN,
    INVALID_INPUT,
    NOT_FOUND,
    FEATURE_DISABLED,
    STORAGE_ERROR,
    INTERNAL_ERROR,
}

@Serializable
data class PfsError(
    val code: ErrorCode,
    val message: String,
    val retryable: Boolean = code.retryableByDefault,
    val nextStep: String,
    val opId: String? = null,
)

class PfsCoreException(val error: PfsError) : RuntimeException("${error.code}: ${error.message}")

/**
 * Explicit v1 mobile scope flags (TDD v2.5 §11.2, ADR 0001).
 * Mobile v1 is strictly a reader + collector + queue client.
 */
@Serializable
data class MobileScopeFlags(
    val vaultCreation: Boolean = false,
    val hardlinkOps: Boolean = false,
    val authoritativePublisher: Boolean = false,
    val remoteGc: Boolean = false,
)

@Serializable
data class VersionsAndFeatures(
    val sdkApi: Int,
    val pluginApi: Int,
    val dbSchemaVersion: Int,
    val vaultFormatVersion: Int,
    val commandSchemaMinRead: Int,
    val commandSchemaMaxWrite: Int,
    val enabledFeatures: List<String>,
    val mobileScope: MobileScopeFlags = MobileScopeFlags(),
)

@Serializable
enum class StorageRole {
    PRIMARY,
    REPLICA,
    BACKUP,
}

@Serializable
enum class CapabilityStatus {
    AVAILABLE,
    UNSUPPORTED,
    UNAUTHORIZED,
    UNVERIFIED,
    EXPIRED,
}

@Serializable
data class DeclaredCapabilities(
    val read: Boolean,
    val writeNew: Boolean,
    val conditionalCreate: Boolean,
    val rangeRead: Boolean,
    val multipartUpload: Boolean,
    val listParts: Boolean,
    val exactVersionDelete: Boolean,
    val deleteTerminationProof: Boolean,
    val serverChecksum: Boolean,
    val quota: Boolean,
)

@Serializable
data class PluginDescriptor(
    val pluginId: String,
    val pluginVersion: String,
    val pluginApi: Int,
    val configSchema: Int,
    val displayName: String,
    val declared: DeclaredCapabilities,
)

@Serializable
data class CapabilityReport(
    val deviceId: String,
    val instanceId: String,
    val pluginId: String,
    val pluginVersion: String,
    val configRev: Long,
    val observedAtMs: Long,
    val expiresAtMs: Long,
    val rangeRead: CapabilityStatus,
    val conditionalCreate: CapabilityStatus,
    val multipartUpload: CapabilityStatus,
    val listParts: CapabilityStatus,
    val readbackVerify: CapabilityStatus,
    val exactVersionDelete: CapabilityStatus,
    val deleteTerminationProof: CapabilityStatus,
    val quota: CapabilityStatus,
    val safeForPublish: Boolean,
    val safeForGc: Boolean,
    val warnings: List<String> = emptyList(),
)

@Serializable
data class StorageInstanceState(
    val instanceId: String,
    val pluginId: String,
    val displayName: String,
    val role: StorageRole,
    val failureDomain: String?,
    val rootIdentityMasked: String,
    val bindingState: String, // ready | needs_auth | paused | needs_review
    val independentBackupVerified: Boolean,
    val capabilities: CapabilityReport,
)

@Serializable
enum class VerificationLevel {
    UNVERIFIED,
    STAT,
    SOURCE_TRANSFER_DIGEST,
    DESTINATION_CIPHER_READBACK,
    DECRYPT_PLAINTEXT,
}

@Serializable
enum class OperationState {
    ACCEPTED_LOCAL,
    PENDING_PUBLISH,
    COMMITTED_LOCAL,
    COMMITTED_REMOTE,
    CONFLICT,
    REJECTED,
    NEEDS_REVIEW;

    val isTerminal: Boolean
        get() = this == COMMITTED_LOCAL || this == COMMITTED_REMOTE || this == CONFLICT || this == REJECTED

    val isSyncedSuccess: Boolean
        get() = this == COMMITTED_REMOTE
}

@Serializable
enum class ReceiptKind {
    LOCAL_ACCEPTANCE,
    TERMINAL,
}

@Serializable
enum class DecisionSource {
    LOCAL,
    PUBLISHER,
}

@Serializable
data class OperationCommand(
    val opId: String,
    val spaceId: String,
    val actorDevice: String,
    val commandSchema: Int = 2,
    val entity: String,
    val entityId: String,
    val kind: String,
    val baseRev: Long? = null,
    val expectedNameRev: Long? = null,
    val expectedParentRev: Long? = null,
    val payloadSchema: Int = 2,
    val payloadJson: String,
    /** Immutable content/parameter fingerprint computed over normalized intent fields (excluding timestamps/paths). */
    val requestDigest: String,
    /** User-authored description/edits preserved on conflict (M03). */
    val userInputSummary: String? = null,
)

@Serializable
data class CommandPlan(
    val planId: String,
    val opId: String,
    val requestDigest: String,
    val effects: List<String>,
    val blockers: List<PfsError>,
    val expiresAtMs: Long,
)

@Serializable
data class OperationReceipt(
    val receiptId: String,
    val opId: String,
    val spaceId: String,
    val requestDigest: String,
    val receiptKind: ReceiptKind,
    val status: OperationState,
    val decisionSource: DecisionSource? = null,
    val decisionEpoch: String? = null,
    val decisionSeq: Long? = null,
    val conflictDetail: ConflictDetail? = null,
    val resultJson: String = "{}",
    val updatedAtMs: Long,
)

@Serializable
data class ConflictDetail(
    val reason: String,
    val localValue: String,
    val remoteValue: String,
    val preservedUserInput: String,
)

@Serializable
data class OperationReceiptRecord(
    val command: OperationCommand,
    val localAcceptance: OperationReceipt? = null,
    val terminal: OperationReceipt? = null,
    val uploadStage: UploadStage = UploadStage.LOCAL_ONLY,
    val verificationLevel: VerificationLevel = VerificationLevel.UNVERIFIED,
    val primaryFailureDomain: String? = null,
    val independentBackupCovered: Boolean = false,
    val backupFailureDomain: String? = null,
    val restoreDrillPassed: Boolean = false,
    val localDigestUnchanged: Boolean = true,
) {
    val effectiveState: OperationState
        get() = terminal?.status ?: localAcceptance?.status ?: OperationState.ACCEPTED_LOCAL

    val isSyncedCommitted: Boolean
        get() = terminal?.receiptKind == ReceiptKind.TERMINAL &&
            terminal.status == OperationState.COMMITTED_REMOTE &&
            terminal.decisionSource == DecisionSource.PUBLISHER &&
            !terminal.decisionEpoch.isNullOrBlank() &&
            terminal.decisionSeq != null
}

@Serializable
enum class UploadStage {
    LOCAL_ONLY,
    PENDING_UPLOAD,
    UPLOADING,
    UPLOADED_PENDING_PUBLISH,
}

@Serializable
enum class JobState {
    QUEUED,
    RUNNING,
    PAUSED,
    NEEDS_REVIEW,
    DONE,
    FAILED,
    CANCELLED,
}

@Serializable
enum class JobKind {
    SOURCE_SCAN,
    COLLECT_UPLOAD,
    CACHE_EVICT,
    RECONCILE_RECEIPT,
}

@Serializable
enum class JobPauseReason {
    PERMISSION_REQUIRED,
    SOURCE_OFFLINE,
    WAIT_FOR_WIFI,
    WAIT_FOR_CHARGING,
    USER_PAUSED,
    STORAGE_POLICY_BLOCKED,
}

@Serializable
data class JobCheckpoint(
    val confirmedCipherOffset: Long = 0L,
    val totalCipherBytes: Long = 0L,
    val uploadedPartNumbers: List<Int> = emptyList(),
    val generationId: String? = null,
    val sourceInputRev: String,
)

@Serializable
data class JobRecord(
    val jobId: String,
    val kind: JobKind,
    val dedupKey: String,
    val instanceId: String? = null,
    val bindingRev: Long? = null,
    val inputRev: String,
    val opId: String? = null,
    val sourceId: String? = null,
    val originId: String? = null,
    val payloadJson: String,
    val checkpoint: JobCheckpoint? = null,
    val state: JobState,
    val pauseReason: JobPauseReason? = null,
    val claimToken: String? = null,
    val claimedBy: String? = null,
    val lastError: PfsError? = null,
    val updatedAtMs: Long,
)

@Serializable
data class CollectJobRequest(
    val importId: String,
    val spaceId: String,
    val sourceId: String,
    val originId: String,
    val displayName: String,
    val plainSizeBytes: Long,
    val plainSha256: String,
    val inputRev: String,
    val targetInstanceId: String,
    val targetBindingRev: Long,
    val targetCollectionId: String? = null,
    val userInputSummary: String? = null,
)

@Serializable
enum class MediaAccessLevel {
    FULL,
    PARTIAL,
    DENIED,
    REVOKED,
}

@Serializable
enum class SourceKind {
    MEDIA_STORE,
    SAF_TREE,
}

@Serializable
data class SourceGrant(
    val sourceId: String,
    val kind: SourceKind,
    val displayName: String,
    val treeUriOrBucket: String,
    val accessLevel: MediaAccessLevel,
    val grantedOriginIds: Set<String> = emptySet(),
    val isReadOnly: Boolean = true,
    val scanRev: Long = 0L,
    val lastVerifiedAtMs: Long = 0L,
)

@Serializable
enum class ObservationStatus {
    VISIBLE,
    HIDDEN_UNGRANTED,
    PAUSED_PERMISSION_REQUIRED,
    SOURCE_OFFLINE,
}

@Serializable
data class SourceObservation(
    val sourceId: String,
    val originId: String,
    val incarnation: String,
    val name: String,
    val mimeType: String,
    val kind: String, // photo | video | document | other
    val sizeBytes: Long,
    val mtimeMs: Long,
    val contentUri: String,
    val status: ObservationStatus = ObservationStatus.VISIBLE,
    val observedScanRev: Long = 0L,
    val plainSha256Hint: String? = null,
)

@Serializable
data class ScanOptions(
    val followSymlinks: Boolean = false,
    val recursive: Boolean = true,
    val readOnly: Boolean = true,
)

@Serializable
data class SourceSyncResult(
    val sourceId: String,
    val accessLevel: MediaAccessLevel,
    val visibleCount: Int,
    val hiddenUngrantedCount: Int,
    val pausedPermissionCount: Int,
    val deletedCount: Int = 0, // MUST remain 0 for partial/revoked grants (M01)
    val deduplicatedOverlapCount: Int,
    val needsReauthorization: Boolean,
    val pausedJobIds: List<String>,
    val warnings: List<String>,
)

@Serializable
data class NodeCapability(
    val browse: Boolean,
    val hydrate: Boolean,
    val stream: Boolean,
    val create: Boolean,
    val rename: Boolean,
    val moveEntry: Boolean,
    val addToCollection: Boolean,
    val removeFromCollection: Boolean,
    val editMetadata: Boolean,
    val deleteToTrash: Boolean,
    val restore: Boolean,
    val evict: Boolean,
    val requiresAppConfirmation: Boolean,
    val offlineBehavior: String,
)

@Serializable
data class QueryAnchor(
    val epoch: String? = null,
    val seq: Long,
    val localScanRev: Long,
    val ruleRev: String,
    val policyRev: Long,
    val timeBucket: String,
)

@Serializable
data class QueryRule(
    val spaceId: String,
    val queryText: String = "",
    val dimensionFilters: Map<String, String> = emptyMap(),
    val includeUnknown: Boolean = true,
)

@Serializable
data class Page<T>(
    val items: List<T>,
    val nextCursor: String? = null,
    val anchor: QueryAnchor? = null,
    val partial: Boolean = false,
    val warnings: List<String> = emptyList(),
)

@Serializable
data class AssetSummary(
    val assetId: String,
    val spaceId: String,
    val kind: String,
    val lifecycle: String,
    val displayName: String,
    val currentRevId: String? = null,
    val sizeBytes: Long = 0L,
    val sourceKind: SourceKind? = null,
    val isCachedOffline: Boolean = false,
    val isPinnedOffline: Boolean = false,
    val primaryInstanceId: String? = null,
    val verificationLevel: VerificationLevel = VerificationLevel.UNVERIFIED,
    val backupCovered: Boolean = false,
    val opId: String? = null,
    val observationStatus: ObservationStatus = ObservationStatus.VISIBLE,
    val createdSeq: Long = 0L,
    val changedSeq: Long = 0L,
    val matchedFields: List<String> = emptyList(),
    val facetValues: Map<String, String?> = emptyMap(),
)

@Serializable
data class Bucket(
    val dimension: String,
    val bucketId: String,
    val label: String,
    val count: Int,
    val isUnknown: Boolean,
)

@Serializable
data class NodeItem(
    val nodeId: String,
    val projectionId: String? = null,
    val assetId: String? = null,
    val label: String,
    val nodeKind: String,
    val count: Int? = null,
    val sourceUri: String? = null,
    val isCachedOffline: Boolean = false,
    val observationStatus: ObservationStatus = ObservationStatus.VISIBLE,
    val capability: NodeCapability,
)

@Serializable
data class ExplainResult(
    val viewId: String? = null,
    val assetId: String,
    val matched: Boolean,
    val matchedFacts: List<String>,
    val unknownFields: List<String>,
    val evidenceChain: List<String>,
)

@Serializable
data class LocationEntry(
    val entryId: String,
    val parentEntryId: String? = null,
    val name: String,
    val origin: String,
    val volumeScope: String? = null,
    val availability: String,
)

@Serializable
data class OriginsAndProtection(
    val assetId: String,
    val lifecycle: String,
    val isManaged: Boolean,
    val entries: List<LocationEntry>,
    val knownEntryCount: Int,
    val completeness: String,
    val backupCovered: Boolean,
    val verifiedLevels: List<VerificationLevel>,
    val protectionRoles: List<String>,
)

@Serializable
enum class ReadPurpose {
    PREVIEW,
    THUMBNAIL,
    STREAM,
    EXPORT,
}

@Serializable
data class ReadHandle(
    val handleId: String,
    val assetId: String,
    val revId: String?,
    val instanceId: String?,
    val totalPlainBytes: Long,
    val servedFromCache: Boolean,
    val closed: Boolean = false,
)

class CancelToken {
    @Volatile
    var isCancelled: Boolean = false
        private set

    fun cancel() {
        isCancelled = true
    }
}

@Serializable
data class RangeReadResponse(
    val bytes: ByteArray,
    /** True ONLY when remote storage returned a verified partial slice (HTTP 206 + matching Content-Range). */
    val isPartialSlice: Boolean,
    val totalSizeBytes: Long?,
    val fromCache: Boolean,
) {
    override fun equals(other: Any?): Boolean {
        if (this === other) return true
        if (other !is RangeReadResponse) return false
        return bytes.contentEquals(other.bytes) &&
            isPartialSlice == other.isPartialSlice &&
            totalSizeBytes == other.totalSizeBytes &&
            fromCache == other.fromCache
    }

    override fun hashCode(): Int {
        var result = bytes.contentHashCode()
        result = 31 * result + isPartialSlice.hashCode()
        result = 31 * result + (totalSizeBytes?.hashCode() ?: 0)
        result = 31 * result + fromCache.hashCode()
        return result
    }
}

@Serializable
data class EvictResult(
    val evictedBytes: Long,
    val evictedCount: Int,
    val skippedReasons: List<String>,
)

private val REDACT_REGEX = Regex(
    pattern = """(?i)(authorization:|bearer\s+|cookie:|password=|token=|x-amz-signature=|x-amz-credential=|x-amz-security-token=)([^\s,&;]+)""",
)

/**
 * Redact secrets/tokens/headers from logs per TDD v2.5 §15 without index-shift bugs.
 */
fun redactLogText(input: String): String =
    REDACT_REGEX.replace(input) { match -> "${match.groupValues[1]}[REDACTED]" }
