package dev.pfs.mobile.ui.screens

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Card
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import dev.pfs.mobile.core.AssetSummary
import dev.pfs.mobile.core.NodeItem

/**
 * Files screen showing authorized SAF & managed items with explicit capability chips.
 * Desktop hardlink ops and vault creation actions are intentionally absent in mobile v1.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun FilesScreen(
    nodes: List<NodeItem>,
    assetsById: Map<String, AssetSummary>,
    onOpenDirect: (AssetSummary) -> Unit,
) {
    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        item {
            Text(
                text = "已授权文件（只读浏览 · SAF 文档 ID 非 inode，不提供硬链接操作）",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        items(nodes, key = { it.nodeId }) { node ->
            val asset = node.assetId?.let { assetsById[it] }
            Card(modifier = Modifier.fillMaxWidth()) {
                Column(
                    modifier = Modifier.padding(14.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Text(
                        text = node.label,
                        style = MaterialTheme.typography.titleSmall,
                        fontWeight = FontWeight.SemiBold,
                    )
                    Text(
                        text = "类型：${node.nodeKind} · 离线行为：${node.capability.offlineBehavior}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    FlowRow(
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                        verticalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        if (node.capability.browse) AssistChip(onClick = {}, label = { Text("浏览") })
                        if (node.capability.stream) AssistChip(onClick = {}, label = { Text("直读") })
                        if (node.capability.addToCollection) AssistChip(onClick = {}, label = { Text("可加入集合") })
                        if (node.capability.evict) AssistChip(onClick = {}, label = { Text("可驱逐缓存") })
                    }
                    if (asset != null) {
                        OutlinedButton(onClick = { onOpenDirect(asset) }) {
                            Text("打开 / 测试 Range 直读")
                        }
                    }
                }
            }
        }
    }
}
