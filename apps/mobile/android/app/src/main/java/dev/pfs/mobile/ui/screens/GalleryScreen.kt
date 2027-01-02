package dev.pfs.mobile.ui.screens

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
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
import dev.pfs.mobile.core.AssetSummary
import dev.pfs.mobile.core.MediaAccessLevel
import dev.pfs.mobile.core.OperationReceiptRecord
import dev.pfs.mobile.ui.components.ReceiptStatusRow
import dev.pfs.mobile.ui.components.formatBytes

/**
 * Gallery screen for MediaStore read-only browsing (M01/M02/M03).
 * Explicitly surfaces partial media access without ever treating ungranted items as deleted.
 */
@Composable
fun GalleryScreen(
    assets: List<AssetSummary>,
    mediaAccessLevel: MediaAccessLevel,
    hiddenUngrantedCount: Int,
    receiptsByOpId: Map<String, OperationReceiptRecord>,
    onCollect: (AssetSummary) -> Unit,
    onOpenDirect: (AssetSummary) -> Unit,
    onReauthorize: () -> Unit,
) {
    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        if (mediaAccessLevel != MediaAccessLevel.FULL) {
            item {
                Card(
                    colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.primaryContainer),
                    shape = RoundedCornerShape(12.dp),
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column(
                        modifier = Modifier.padding(12.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Text(
                            text = when (mediaAccessLevel) {
                                MediaAccessLevel.PARTIAL -> "部分媒体授权中（另有 $hiddenUngrantedCount 项未授权已隐藏）"
                                MediaAccessLevel.REVOKED -> "授权已撤销：相关任务已暂停"
                                MediaAccessLevel.DENIED -> "尚未授予相册读取权限"
                                MediaAccessLevel.FULL -> ""
                            },
                            style = MaterialTheme.typography.titleSmall,
                            fontWeight = FontWeight.SemiBold,
                            color = MaterialTheme.colorScheme.onPrimaryContainer,
                        )
                        Text(
                            "未授权或撤权项目不会被视为删除，且不在源相册执行任何写入。",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onPrimaryContainer,
                        )
                        OutlinedButton(onClick = onReauthorize) {
                            Text("重新授权 / 选择更多照片")
                        }
                    }
                }
            }
        }

        items(assets, key = { it.assetId }) { asset ->
            val receipt = asset.opId?.let { receiptsByOpId[it] }
            Card(
                modifier = Modifier.fillMaxWidth(),
                elevation = CardDefaults.cardElevation(defaultElevation = 1.dp),
            ) {
                Column(
                    modifier = Modifier.padding(14.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Text(
                            text = asset.displayName,
                            style = MaterialTheme.typography.titleSmall,
                            fontWeight = FontWeight.SemiBold,
                            modifier = Modifier.weight(1f),
                        )
                        Text(
                            text = if (asset.isCachedOffline) "离线缓存" else "云端直读",
                            style = MaterialTheme.typography.labelSmall,
                            modifier = Modifier
                                .background(
                                    MaterialTheme.colorScheme.surfaceVariant,
                                    RoundedCornerShape(6.dp),
                                )
                                .padding(horizontal = 6.dp, vertical = 2.dp),
                        )
                    }
                    Text(
                        text = "${asset.kind.uppercase()} · ${formatBytes(asset.sizeBytes)} · 验证 ${asset.verificationLevel.name}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    ReceiptStatusRow(record = receipt)
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        OutlinedButton(onClick = { onOpenDirect(asset) }) {
                            Text("直读预览")
                        }
                        if (receipt == null) {
                            Button(onClick = { onCollect(asset) }) {
                                Text("加入采集队列")
                            }
                        }
                    }
                }
            }
        }
    }
}
