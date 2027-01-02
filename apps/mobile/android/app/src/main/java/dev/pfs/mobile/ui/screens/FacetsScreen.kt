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
import androidx.compose.material3.Card
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import dev.pfs.mobile.core.AssetSummary
import dev.pfs.mobile.core.Bucket

private val FacetDimensions = listOf(
    "core.kind" to "类型",
    "core.month" to "月份",
    "photo.place" to "地点",
    "person.id" to "人物",
    "collection.id" to "集合",
)

/**
 * Facets browsing screen preserving separate "未知 / 未分析" buckets per TDD v2.5 §12.2.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun FacetsScreen(
    selectedDimension: String,
    activeFilters: Map<String, String>,
    buckets: List<Bucket>,
    filteredAssets: List<AssetSummary>,
    onSelectDimension: (String) -> Unit,
    onToggleBucket: (String, String) -> Unit,
    onClearFilters: () -> Unit,
) {
    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item {
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                FacetDimensions.forEach { (dim, label) ->
                    FilterChip(
                        selected = dim == selectedDimension,
                        onClick = { onSelectDimension(dim) },
                        label = { Text(label) },
                    )
                }
            }
        }

        if (activeFilters.isNotEmpty()) {
            item {
                OutlinedButton(onClick = onClearFilters) {
                    Text("清除筛选 (${activeFilters.entries.joinToString { "${it.key}=${it.value}" }})")
                }
            }
        }

        item {
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                buckets.forEach { bucket ->
                    FilterChip(
                        selected = activeFilters[bucket.dimension] == bucket.bucketId,
                        onClick = { onToggleBucket(bucket.dimension, bucket.bucketId) },
                        label = {
                            val prefix = if (bucket.isUnknown) "◇ " else ""
                            Text("$prefix${bucket.label} (${bucket.count})")
                        },
                    )
                }
            }
        }

        items(filteredAssets, key = { it.assetId }) { asset ->
            Card(modifier = Modifier.fillMaxWidth()) {
                Column(
                    modifier = Modifier.padding(12.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Text(asset.displayName, style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
                    Text(
                        "类型：${asset.kind} · 月份：${asset.facetValues["core.month"] ?: "未知"} · 地点：${asset.facetValues["photo.place"] ?: "未知"}",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }
    }
}
