package dev.pfs.mobile.ui

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.List
import androidx.compose.material.icons.filled.Home
import androidx.compose.material.icons.filled.Menu
import androidx.compose.material.icons.filled.Search
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.unit.dp
import dev.pfs.mobile.storage.ConsentDecision
import dev.pfs.mobile.ui.components.RangeDegradationDialog
import dev.pfs.mobile.ui.screens.FacetsScreen
import dev.pfs.mobile.ui.screens.FilesScreen
import dev.pfs.mobile.ui.screens.GalleryScreen
import dev.pfs.mobile.ui.screens.QueueReceiptsScreen
import dev.pfs.mobile.ui.screens.SettingsStorageScreen

private enum class MobileTab(val label: String, val icon: ImageVector) {
    GALLERY("图库", Icons.Filled.Home),
    FILES("文件", Icons.Filled.Menu),
    FACETS("分面", Icons.Filled.Search),
    QUEUE("队列", Icons.AutoMirrored.Filled.List),
    SETTINGS("设置", Icons.Filled.Settings),
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun PfsMobileApp(viewModel: PfsViewModel) {
    val state by viewModel.uiState.collectAsState()
    var activeTab by remember { mutableStateOf(MobileTab.GALLERY) }

    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text("个人数据空间 · ${activeTab.label}") },
            )
        },
        bottomBar = {
            NavigationBar {
                MobileTab.entries.forEach { tab ->
                    NavigationBarItem(
                        selected = activeTab == tab,
                        onClick = { activeTab = tab },
                        icon = { Icon(tab.icon, contentDescription = tab.label) },
                        label = { Text(tab.label) },
                    )
                }
            }
        },
    ) { padding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(padding),
        ) {
            state.statusBanner?.let { banner ->
                Surface(
                    color = MaterialTheme.colorScheme.secondaryContainer,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column(modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp)) {
                        Text(banner, style = MaterialTheme.typography.bodySmall)
                        TextButton(onClick = viewModel::clearBanner) { Text("知道了") }
                    }
                }
            }

            Box(modifier = Modifier.weight(1f)) {
                when (activeTab) {
                    MobileTab.GALLERY -> GalleryScreen(
                        assets = state.galleryAssets,
                        mediaAccessLevel = state.mediaAccessLevel,
                        hiddenUngrantedCount = state.hiddenUngrantedCount,
                        receiptsByOpId = state.receiptsByOpId,
                        onCollect = viewModel::enqueueAssetCollect,
                        onOpenDirect = { viewModel.openAssetDirect(it) },
                        onReauthorize = viewModel::simulateReauthorizeMedia,
                    )
                    MobileTab.FILES -> FilesScreen(
                        nodes = state.fileNodes,
                        assetsById = (state.galleryAssets + state.filteredAssets).associateBy { it.assetId },
                        onOpenDirect = { viewModel.openAssetDirect(it) },
                    )
                    MobileTab.FACETS -> FacetsScreen(
                        selectedDimension = state.selectedFacetDimension,
                        activeFilters = state.activeFacetFilters,
                        buckets = state.facetBuckets,
                        filteredAssets = state.filteredAssets,
                        onSelectDimension = viewModel::selectFacetDimension,
                        onToggleBucket = viewModel::toggleFacetFilter,
                        onClearFilters = viewModel::clearFacetFilters,
                    )
                    MobileTab.QUEUE -> QueueReceiptsScreen(
                        jobs = state.jobs,
                        receipts = state.receipts,
                        onWakeWorker = viewModel::wakeWorkerNow,
                        onResumeJob = viewModel::resumeJob,
                    )
                    MobileTab.SETTINGS -> SettingsStorageScreen(
                        versions = state.versions,
                        instances = state.storageInstances,
                        networkKind = state.networkKind,
                        policy = state.transferPolicy,
                        lastEvictResult = state.lastEvictResult,
                        onSelectNetworkKind = viewModel::setNetworkKind,
                        onToggleCellularFullDownload = viewModel::toggleCellularFullDownload,
                        onEvictCache = viewModel::evictRebuildableCache,
                    )
                }
            }
        }
    }

    state.pendingConsentRequest?.let { prompt ->
        RangeDegradationDialog(
            prompt = prompt,
            onAllowOnce = { viewModel.resolveRangeConsent(ConsentDecision.ALLOW_ONCE) },
            onDeny = { viewModel.resolveRangeConsent(ConsentDecision.DENY) },
        )
    }
}
