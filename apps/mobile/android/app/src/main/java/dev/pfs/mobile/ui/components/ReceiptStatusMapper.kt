package dev.pfs.mobile.ui.components

import dev.pfs.mobile.core.DecisionSource
import dev.pfs.mobile.core.OperationReceiptRecord
import dev.pfs.mobile.core.OperationState
import dev.pfs.mobile.core.ReceiptKind
import dev.pfs.mobile.core.UploadStage

/**
 * Explicit M03 mobile display statuses (TDD v2.5 §11.2, M03).
 *
 * Critical invariant:
 * - `ACCEPTED_LOCAL_PENDING_PUBLISH` covers `accepted_local`, `pending_publish`, and `needs_review`.
 *   UI must NEVER label any of these as "已同步提交" or "已同步成功".
 * - `SYNCED_COMMITTED` requires a `TERMINAL` receipt from `PUBLISHER` with `(epoch, seq)`.
 * - `BACKUP_COVERED` is tracked as a separate protection indicator beyond synced commit.
 */
enum class MobileDisplayStatus(val labelZh: String, val descriptionZh: String) {
    LOCAL_ONLY("仅本机", "未纳入托管或尚未排队上传"),
    PENDING_UPLOAD("待上传", "已进入 Core 持久队列，等待满足网络/授权条件后上传"),
    ACCEPTED_LOCAL_PENDING_PUBLISH(
        "本地已受理·待发布",
        "本机已记录或已上传密文，等待发布者裁决终态；当前不可释放原件"
    ),
    SYNCED_COMMITTED("已同步提交", "发布者已分配 (epoch, seq) 并写入终态提交"),
    CONFLICT("冲突", "发布者判定冲突；已保留用户输入，等待人工复核"),
    REJECTED("已拒绝", "发布者拒绝本次操作；请查看原因并重新预览"),
    BACKUP_COVERED("备份已覆盖", "已有不同故障域的独立已核验备份覆盖该版本"),
}

object ReceiptStatusMapper {
    fun primaryStatus(record: OperationReceiptRecord?): MobileDisplayStatus {
        if (record == null) return MobileDisplayStatus.LOCAL_ONLY

        val terminal = record.terminal
        if (terminal != null && terminal.receiptKind == ReceiptKind.TERMINAL) {
            return when (terminal.status) {
                OperationState.COMMITTED_REMOTE -> {
                    val hasPublisherProof = terminal.decisionSource == DecisionSource.PUBLISHER &&
                        !terminal.decisionEpoch.isNullOrBlank() &&
                        terminal.decisionSeq != null
                    if (hasPublisherProof) {
                        MobileDisplayStatus.SYNCED_COMMITTED
                    } else {
                        MobileDisplayStatus.ACCEPTED_LOCAL_PENDING_PUBLISH
                    }
                }
                OperationState.CONFLICT -> MobileDisplayStatus.CONFLICT
                OperationState.REJECTED -> MobileDisplayStatus.REJECTED
                else -> MobileDisplayStatus.ACCEPTED_LOCAL_PENDING_PUBLISH
            }
        }

        if (record.uploadStage == UploadStage.PENDING_UPLOAD &&
            record.localAcceptance?.status != OperationState.NEEDS_REVIEW
        ) {
            return MobileDisplayStatus.PENDING_UPLOAD
        }

        return MobileDisplayStatus.ACCEPTED_LOCAL_PENDING_PUBLISH
    }

    fun statusBadges(record: OperationReceiptRecord?): List<MobileDisplayStatus> {
        val primary = primaryStatus(record)
        val badges = mutableListOf(primary)
        if (record != null &&
            record.independentBackupCovered &&
            !record.backupFailureDomain.isNullOrBlank() &&
            record.backupFailureDomain != record.primaryFailureDomain
        ) {
            badges += MobileDisplayStatus.BACKUP_COVERED
        }
        return badges
    }
}
