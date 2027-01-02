package dev.pfs.mobile.ui.screens

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import dev.pfs.mobile.core.JobRecord
import dev.pfs.mobile.core.JobState
import dev.pfs.mobile.core.OperationReceiptRecord
import dev.pfs.mobile.storage.ReleaseSourceSafetyGate
import dev.pfs.mobile.ui.components.ReceiptStatusRow

/**
 * Unified Queue & Receipts screen (M01 / M03):
 * - Displays Core's sole durable `jobs` queue (WorkManager holds zero business queue).
 * - Separates `local_acceptance` from publisher `terminal` receipts with `(epoch, seq)`.
 * - Preserves user input on conflict and renders §7.3 release-source safety gate blockers.
 */
@Composable
fun QueueReceiptsScreen(
    jobs: List<JobRecord>,
    receipts: List<OperationReceiptRecord>,
    onWakeWorker: () -> Unit,
    onResumeJob: (String) -> Unit,
) {
    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text("Core 持久任务队列 (${jobs.size})", style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
                Button(onClick = onWakeWorker) {
                    Text("唤醒执行")
                }
            }
        }

        items(jobs, key = { it.jobId }) { job ->
            Card(modifier = Modifier.fillMaxWidth()) {
                Column(
                    modifier = Modifier.padding(12.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Text(
                        "${job.kind.name} · ${job.state.name}",
                        style = MaterialTheme.typography.titleSmall,
                        fontWeight = FontWeight.SemiBold,
                    )
                    Text(
                        "dedupKey=${job.dedupKey} · opId=${job.opId ?: "-"}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    job.checkpoint?.let { cp ->
                        Text(
                            "断点偏移：${cp.confirmedCipherOffset} / ${cp.totalCipherBytes} B · 分段 ${cp.uploadedPartNumbers}",
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                    job.pauseReason?.let {
                        Text(
                            "暂停原因：${it.name}",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.error,
                        )
                    }
                    if (job.state == JobState.PAUSED) {
                        OutlinedButton(onClick = { onResumeJob(job.jobId) }) {
                            Text("恢复排队")
                        }
                    }
                }
            }
        }

        item {
            Text(
                "操作回执账本 (${receipts.size})",
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.SemiBold,
                modifier = Modifier.padding(top = 8.dp),
            )
        }

        items(receipts, key = { it.command.opId }) { rec ->
            val safety = ReleaseSourceSafetyGate.evaluate(rec)
            val conflict = rec.terminal?.conflictDetail
            Card(
                modifier = Modifier.fillMaxWidth(),
                colors = if (conflict != null) {
                    CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.errorContainer)
                } else {
                    CardDefaults.cardColors()
                },
            ) {
                Column(
                    modifier = Modifier.padding(12.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Text(
                        "${rec.command.kind} · ${rec.command.opId}",
                        style = MaterialTheme.typography.titleSmall,
                        fontWeight = FontWeight.SemiBold,
                    )
                    ReceiptStatusRow(record = rec)
                    Text(
                        "指纹：${rec.command.requestDigest.take(16)} · 验证：${rec.verificationLevel.name}",
                        style = MaterialTheme.typography.bodySmall,
                    )
                    rec.terminal?.let { term ->
                        Text(
                            "终态来源：${term.decisionSource ?: "-"} · epoch=${term.decisionEpoch ?: "-"} · seq=${term.decisionSeq ?: "-"}",
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                    if (conflict != null) {
                        Text(
                            "冲突原因：${conflict.reason}\n保留输入：${conflict.preservedUserInput}\n远端值：${conflict.remoteValue}",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onErrorContainer,
                        )
                    }
                    Text(
                        if (safety.canOfferSystemTrash) {
                            "释放原件条件：已满足 §7.3（仍需用户二次确认后移入系统回收站）"
                        } else {
                            "不可释放原件：${safety.blockers.first()}"
                        },
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }
    }
}
