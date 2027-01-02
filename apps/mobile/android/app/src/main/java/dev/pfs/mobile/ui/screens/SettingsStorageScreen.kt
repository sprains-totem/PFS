package dev.pfs.mobile.ui.screens

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import dev.pfs.mobile.core.EvictResult
import dev.pfs.mobile.core.StorageInstanceState
import dev.pfs.mobile.core.VersionsAndFeatures
import dev.pfs.mobile.storage.NetworkKind
import dev.pfs.mobile.storage.TransferPolicy
import dev.pfs.mobile.ui.components.formatBytes

/**
 * Settings & Storage capability matrix screen (M02 + v1 scope boundaries).
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun SettingsStorageScreen(
    versions: VersionsAndFeatures,
    instances: List<StorageInstanceState>,
    networkKind: NetworkKind,
    policy: TransferPolicy,
    lastEvictResult: EvictResult?,
    onSelectNetworkKind: (NetworkKind) -> Unit,
    onToggleCellularFullDownload: (Boolean) -> Unit,
    onEvictCache: () -> Unit,
) {
    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item {
            Card(
                colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceVariant),
                modifier = Modifier.fillMaxWidth(),
            ) {
                Column(
                    modifier = Modifier.padding(14.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Text("移动端 v1 边界声明", style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
                    Text(
                        "sdk_api=${versions.sdkApi} · plugin_api=${versions.pluginApi} · db_schema=${versions.dbSchemaVersion} · features=${versions.enabledFeatures}",
                        style = MaterialTheme.typography.bodySmall,
                    )
                    Text(
                        "启用：只读浏览 / 采集 / 持久队列 / 直读；禁用：建仓=${versions.mobileScope.vaultCreation} · 硬链接=${versions.mobileScope.hardlinkOps} · 发布裁决=${versions.mobileScope.authoritativePublisher} · 远端GC=${versions.mobileScope.remoteGc}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }

        item {
            Card(modifier = Modifier.fillMaxWidth()) {
                Column(
                    modifier = Modifier.padding(14.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Text("直读网络与整件降级策略 (M02)", style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        FilterChip(
                            selected = networkKind == NetworkKind.WIFI_UNMETERED,
                            onClick = { onSelectNetworkKind(NetworkKind.WIFI_UNMETERED) },
                            label = { Text("Wi-Fi") },
                        )
                        FilterChip(
                            selected = networkKind == NetworkKind.CELLULAR_METERED,
                            onClick = { onSelectNetworkKind(NetworkKind.CELLULAR_METERED) },
                            label = { Text("移动数据") },
                        )
                        FilterChip(
                            selected = networkKind == NetworkKind.OFFLINE,
                            onClick = { onSelectNetworkKind(NetworkKind.OFFLINE) },
                            label = { Text("模拟离线") },
                        )
                    }
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text("允许移动网络整件降级下载", style = MaterialTheme.typography.bodyMedium)
                        Switch(
                            checked = policy.allowCellularFullDownload,
                            onCheckedChange = onToggleCellularFullDownload,
                        )
                    }
                    Button(onClick = onEvictCache) {
                        Text("驱逐可重建缓存（保留待传/冲突/固定离线）")
                    }
                    lastEvictResult?.let { res ->
                        Text(
                            "最近驱逐：${res.evictedCount} 项 (${formatBytes(res.evictedBytes)})；跳过 ${res.skippedReasons.size} 项",
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                }
            }
        }

        item {
            Text("存储实例能力矩阵", style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
        }

        items(instances, key = { it.instanceId }) { inst ->
            Card(modifier = Modifier.fillMaxWidth()) {
                Column(
                    modifier = Modifier.padding(14.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Text(inst.displayName, style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
                    Text(
                        "plugin=${inst.pluginId} · role=${inst.role.name} · 故障域=${inst.failureDomain ?: "未知"}",
                        style = MaterialTheme.typography.bodySmall,
                    )
                    Text(
                        "Range=${inst.capabilities.rangeRead.name} · 条件新建=${inst.capabilities.conditionalCreate.name} · 续传=${inst.capabilities.multipartUpload.name} · 精确删除=${inst.capabilities.exactVersionDelete.name}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    inst.capabilities.warnings.forEach { warn ->
                        Text(
                            "⚠ $warn",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.error,
                        )
                    }
                }
            }
        }
    }
}
