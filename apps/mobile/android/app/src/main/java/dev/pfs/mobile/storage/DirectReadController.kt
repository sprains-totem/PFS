package dev.pfs.mobile.storage

import dev.pfs.mobile.core.CancelToken
import dev.pfs.mobile.core.CapabilityStatus
import dev.pfs.mobile.core.DecisionSource
import dev.pfs.mobile.core.ErrorCode
import dev.pfs.mobile.core.OperationReceiptRecord
import dev.pfs.mobile.core.OperationState
import dev.pfs.mobile.core.PfsCoreBridge
import dev.pfs.mobile.core.PfsCoreException
import dev.pfs.mobile.core.ReadPurpose
import dev.pfs.mobile.core.ReceiptKind
import dev.pfs.mobile.core.VerificationLevel

enum class NetworkKind {
    WIFI_UNMETERED,
    CELLULAR_METERED,
    OFFLINE,
}

data class TransferPolicy(
    val allowCellularFullDownload: Boolean = false,
    val maxFullDownloadBytes: Long = 50L * 1024L * 1024L, // 50 MiB default guard
    val availableCacheBytes: Long = 512L * 1024L * 1024L,
)

enum class ConsentDecision {
    ALLOW_ONCE,
    DENY,
}

/**
 * Direct storage read state machine (TDD v2.5 §7.4.3, §11.2, M02).
 * Reads directly from storage instances (`s3` / `webdav` / `local`) without routing through Desktop/Worker.
 */
sealed interface DirectReadState {
    data object Idle : DirectReadState

    data class CacheHitReady(
        val assetId: String,
        val bytes: ByteArray,
        val offline: Boolean,
    ) : DirectReadState

    data class DirectRangeStreaming(
        val assetId: String,
        val instanceId: String,
        val pluginId: String,
        val bytes: ByteArray,
        val totalSizeBytes: Long,
    ) : DirectReadState

    data class NeedsFullDownloadConsent(
        val assetId: String,
        val displayName: String,
        val instanceId: String,
        val pluginId: String,
        val objectSizeBytes: Long,
        val networkKind: NetworkKind,
        val reason: String,
        val blockedByCellularPolicy: Boolean,
        val blockedByCacheLimit: Boolean,
    ) : DirectReadState

    data class FullDownloadCompleted(
        val assetId: String,
        val instanceId: String,
        val pluginId: String,
        val bytes: ByteArray,
    ) : DirectReadState

    data class OfflineUnavailable(
        val assetId: String,
        val message: String,
    ) : DirectReadState

    data class Failed(
        val assetId: String,
        val code: ErrorCode,
        val message: String,
    ) : DirectReadState
}

/**
 * Coordinates M02 direct storage reads and enforces Range-degradation consent prompts.
 */
class DirectReadController(
    private val core: PfsCoreBridge,
) {
    fun openAndRead(
        assetId: String,
        displayName: String,
        offset: Long = 0L,
        length: Int = 65_536,
        networkKind: NetworkKind,
        policy: TransferPolicy,
        userConsent: ConsentDecision? = null,
        cancelToken: CancelToken = CancelToken(),
    ): DirectReadState {
        val handle = try {
            core.openContent(assetId = assetId, purpose = ReadPurpose.STREAM)
        } catch (ex: PfsCoreException) {
            return DirectReadState.Failed(assetId, ex.error.code, ex.error.message)
        }

        try {
            // 1. Valid local cache hits work offline immediately without touching remote storage (M02).
            if (handle.servedFromCache) {
                val res = core.readAt(handle, offset, length, allowFullDownload = false, cancelToken = cancelToken)
                return DirectReadState.CacheHitReady(
                    assetId = assetId,
                    bytes = res.bytes,
                    offline = networkKind == NetworkKind.OFFLINE,
                )
            }
            if (handle.instanceId == null) {
                return DirectReadState.Failed(
                    assetId = assetId,
                    code = ErrorCode.SOURCE_OFFLINE,
                    message = "本地未缓存且未绑定远端存储实例。",
                )
            }

            // 2. Uncached remote content while offline must NEVER fake readability (M02).
            if (networkKind == NetworkKind.OFFLINE) {
                return DirectReadState.OfflineUnavailable(
                    assetId = assetId,
                    message = "当前离线且本地无有效缓存，无法直读云端对象。",
                )
            }

            val instance = core.listStorageInstances().firstOrNull { it.instanceId == handle.instanceId }
                ?: return DirectReadState.Failed(
                    assetId = assetId,
                    code = ErrorCode.NOT_FOUND,
                    message = "未找到存储实例 ${handle.instanceId}",
                )

            if (instance.bindingState == "needs_auth") {
                return DirectReadState.Failed(
                    assetId = assetId,
                    code = ErrorCode.PERMISSION_REQUIRED,
                    message = "存储实例 ${instance.displayName} 需要重新授权。",
                )
            }

            val cipherSizeBytes = rcloneCipherSizeForPlain(handle.totalPlainBytes)
            val rangeDeclaredAvailable = instance.capabilities.rangeRead == CapabilityStatus.AVAILABLE
            val blockedCellular = networkKind == NetworkKind.CELLULAR_METERED && !policy.allowCellularFullDownload
            val blockedCache = cipherSizeBytes > policy.maxFullDownloadBytes ||
                cipherSizeBytes > policy.availableCacheBytes
            val fullReadLength = handle.totalPlainBytes.coerceAtMost(Int.MAX_VALUE.toLong()).toInt()

            // 3. If Range is unsupported or user has not consented after a 200 full-body response:
            if (!rangeDeclaredAvailable) {
                if (userConsent == ConsentDecision.DENY) {
                    return DirectReadState.OfflineUnavailable(
                        assetId = assetId,
                        message = "已拒绝整件下载，未消耗网络流量。",
                    )
                }
                if (userConsent == ConsentDecision.ALLOW_ONCE && !blockedCache) {
                    val full = core.readAt(handle, 0L, fullReadLength, allowFullDownload = true, cancelToken = cancelToken)
                    return DirectReadState.FullDownloadCompleted(
                        assetId = assetId,
                        instanceId = instance.instanceId,
                        pluginId = instance.pluginId,
                        bytes = full.bytes,
                    )
                }
                return DirectReadState.NeedsFullDownloadConsent(
                    assetId = assetId,
                    displayName = displayName,
                    instanceId = instance.instanceId,
                    pluginId = instance.pluginId,
                    objectSizeBytes = cipherSizeBytes,
                    networkKind = networkKind,
                    reason = "该存储实例不支持可靠 Range 切片读取，需要整件下载密文并校验。",
                    blockedByCellularPolicy = blockedCellular,
                    blockedByCacheLimit = blockedCache,
                )
            }

            // 4. Attempt genuine Range read; inspect `isPartialSlice` so HTTP 200 full bodies are NEVER mistaken for slices.
            //    Note: in the native SDK HTTP transport, non-206 responses MUST abort reading the body immediately when allowFullDownload=false.
            val slice = core.readAt(handle, offset, length, allowFullDownload = false, cancelToken = cancelToken)
            if (!slice.isPartialSlice) {
                if (userConsent == ConsentDecision.DENY) {
                    return DirectReadState.OfflineUnavailable(
                        assetId = assetId,
                        message = "服务端未返回 206 切片，已取消整件下载。",
                    )
                }
                if (userConsent == ConsentDecision.ALLOW_ONCE && !blockedCache) {
                    val full = core.readAt(handle, 0L, fullReadLength, allowFullDownload = true, cancelToken = cancelToken)
                    return DirectReadState.FullDownloadCompleted(
                        assetId = assetId,
                        instanceId = instance.instanceId,
                        pluginId = instance.pluginId,
                        bytes = full.bytes,
                    )
                }
                return DirectReadState.NeedsFullDownloadConsent(
                    assetId = assetId,
                    displayName = displayName,
                    instanceId = instance.instanceId,
                    pluginId = instance.pluginId,
                    objectSizeBytes = cipherSizeBytes,
                    networkKind = networkKind,
                    reason = "服务端 Range 响应返回整件而非切片 (非 HTTP 206)，需确认后才允许整件下载密文。",
                    blockedByCellularPolicy = blockedCellular,
                    blockedByCacheLimit = blockedCache,
                )
            }

            return DirectReadState.DirectRangeStreaming(
                assetId = assetId,
                instanceId = instance.instanceId,
                pluginId = instance.pluginId,
                bytes = slice.bytes,
                totalSizeBytes = handle.totalPlainBytes,
            )
        } catch (ex: PfsCoreException) {
            return DirectReadState.Failed(assetId, ex.error.code, ex.error.message)
        } finally {
            core.closeHandle(handle)
        }
    }
}

/**
 * Safety gate before offering to send a managed phone original to system trash (TDD v2.5 §7.3, M03).
 *
 * ALL conditions must pass simultaneously; synced commit alone is NEVER sufficient.
 */
data class ReleaseSafetyEvaluation(
    val canOfferSystemTrash: Boolean,
    val blockers: List<String>,
)

object ReleaseSourceSafetyGate {
    fun evaluate(record: OperationReceiptRecord): ReleaseSafetyEvaluation {
        val blockers = mutableListOf<String>()

        val terminal = record.terminal
        val isRemotelyCommitted = terminal?.receiptKind == ReceiptKind.TERMINAL &&
            terminal.status == OperationState.COMMITTED_REMOTE &&
            terminal.decisionSource == DecisionSource.PUBLISHER &&
            !terminal.decisionEpoch.isNullOrBlank() &&
            terminal.decisionSeq != null

        if (!isRemotelyCommitted) {
            blockers += "尚未获得发布者终态 committed_remote（本地已受理/待发布或冲突不可释放原件）"
        }
        if (record.verificationLevel != VerificationLevel.DECRYPT_PLAINTEXT) {
            blockers += "主存储验证等级不足：需完成 decrypt_plaintext 解密核验（当前 ${record.verificationLevel.name}）"
        }
        val distinctDomain = !record.backupFailureDomain.isNullOrBlank() &&
            !record.primaryFailureDomain.isNullOrBlank() &&
            record.backupFailureDomain != record.primaryFailureDomain
        if (!record.independentBackupCovered || !distinctDomain) {
            blockers += "缺少不同故障域的独立已核验备份"
        }
        if (!record.restoreDrillPassed) {
            blockers += "尚未完成恢复演练核验"
        }
        if (!record.localDigestUnchanged) {
            blockers += "本机原件摘要已变化，需重新核验"
        }

        return ReleaseSafetyEvaluation(
            canOfferSystemTrash = blockers.isEmpty(),
            blockers = blockers,
        )
    }
}

/**
 * Exact `rclone crypt` single-object ciphertext size: `32 + L + 16 * ceil(L / 65536)`.
 */
internal fun rcloneCipherSizeForPlain(plainBytes: Long): Long {
    val safePlain = plainBytes.coerceAtLeast(0L)
    if (safePlain == 0L) return 32L
    val blocks = (safePlain - 1L) / 65_536L + 1L
    return 32L + safePlain + 16L * blocks
}
