package dev.pfs.mobile.ui

import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import dev.pfs.mobile.PfsApplication
import dev.pfs.mobile.core.AssetSummary
import dev.pfs.mobile.core.Bucket
import dev.pfs.mobile.core.CollectJobRequest
import dev.pfs.mobile.core.EvictResult
import dev.pfs.mobile.core.InMemoryPfsCoreBridge
import dev.pfs.mobile.core.JobRecord
import dev.pfs.mobile.core.MediaAccessLevel
import dev.pfs.mobile.core.NodeItem
import dev.pfs.mobile.core.ObservationStatus
import dev.pfs.mobile.core.OperationReceiptRecord
import dev.pfs.mobile.core.QueryRule
import dev.pfs.mobile.core.SourceKind
import dev.pfs.mobile.core.StorageInstanceState
import dev.pfs.mobile.core.VersionsAndFeatures
import dev.pfs.mobile.storage.ConsentDecision
import dev.pfs.mobile.storage.DirectReadState
import dev.pfs.mobile.storage.NetworkKind
import dev.pfs.mobile.storage.TransferPolicy
import dev.pfs.mobile.worker.PfsWorkScheduler
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import java.util.UUID

data class PfsUiState(
    val versions: VersionsAndFeatures,
    val mediaAccessLevel: MediaAccessLevel = MediaAccessLevel.PARTIAL,
    val hiddenUngrantedCount: Int = 1,
    val galleryAssets: List<AssetSummary> = emptyList(),
    val fileNodes: List<NodeItem> = emptyList(),
    val selectedFacetDimension: String = "photo.place",
    val activeFacetFilters: Map<String, String> = emptyMap(),
    val facetBuckets: List<Bucket> = emptyList(),
    val filteredAssets: List<AssetSummary> = emptyList(),
    val jobs: List<JobRecord> = emptyList(),
    val receipts: List<OperationReceiptRecord> = emptyList(),
    val receiptsByOpId: Map<String, OperationReceiptRecord> = emptyMap(),
    val storageInstances: List<StorageInstanceState> = emptyList(),
    val networkKind: NetworkKind = NetworkKind.WIFI_UNMETERED,
    val transferPolicy: TransferPolicy = TransferPolicy(),
    val readState: DirectReadState = DirectReadState.Idle,
    val pendingConsentRequest: DirectReadState.NeedsFullDownloadConsent? = null,
    val lastEvictResult: EvictResult? = null,
    val statusBanner: String? = null,
)

class PfsViewModel(
    private val app: PfsApplication,
) : ViewModel() {

    private val core = app.coreBridge
    private val grantTracker = app.grantTracker
    private val readController = app.directReadController

    private val _uiState = MutableStateFlow(PfsUiState(versions = core.describe()))
    val uiState: StateFlow<PfsUiState> = _uiState.asStateFlow()

    init {
        refresh()
    }

    fun refresh() {
        val current = _uiState.value
        val rule = QueryRule(spaceId = "space-mobile-demo", dimensionFilters = current.activeFacetFilters)
        val allAssets = core.query(QueryRule(spaceId = "space-mobile-demo")).items
        val gallery = allAssets.filter { it.kind == "photo" || it.kind == "video" }
        val filtered = core.query(rule).items
        val buckets = core.facets(rule, current.selectedFacetDimension).items
        val files = core.listChildren("root").items
        val receipts = core.listReceipts()
        val observations = core.listTrackedObservations("src-mediastore")
        val hiddenCount = observations.count {
            it.status == ObservationStatus.HIDDEN_UNGRANTED ||
                it.status == ObservationStatus.PAUSED_PERMISSION_REQUIRED
        }
        val accessLevel = grantTracker.getGrant("src-mediastore")?.accessLevel ?: MediaAccessLevel.PARTIAL

        _uiState.update {
            it.copy(
                versions = core.describe(),
                mediaAccessLevel = accessLevel,
                hiddenUngrantedCount = hiddenCount,
                galleryAssets = gallery,
                fileNodes = files,
                facetBuckets = buckets,
                filteredAssets = filtered,
                jobs = core.listJobs(),
                receipts = receipts,
                receiptsByOpId = receipts.associateBy { r -> r.command.opId },
                storageInstances = core.listStorageInstances(),
            )
        }
    }

    fun enqueueAssetCollect(asset: AssetSummary) {
        val importId = "op-collect-${UUID.randomUUID().toString().take(8)}"
        core.enqueueCollectJob(
            CollectJobRequest(
                importId = importId,
                spaceId = asset.spaceId,
                sourceId = if (asset.sourceKind == SourceKind.SAF_TREE) "src-saf-docs" else "src-mediastore",
                originId = asset.assetId,
                displayName = asset.displayName,
                plainSizeBytes = asset.sizeBytes,
                plainSha256 = "demo-${asset.assetId}",
                inputRev = asset.currentRevId ?: "rev-1",
                targetInstanceId = "inst-s3-primary",
                targetBindingRev = 3L,
                userInputSummary = "从移动端采集：${asset.displayName}",
            )
        )
        runCatching {
            PfsWorkScheduler.enqueueWake(
                context = app,
                requireUnmeteredWifi = !_uiState.value.transferPolicy.allowCellularFullDownload,
            )
        }
        _uiState.update { it.copy(statusBanner = "已加入 Core 持久队列：$importId（WorkManager 仅唤醒，无第二套队列）") }
        refresh()
    }

    fun openAssetDirect(asset: AssetSummary, consent: ConsentDecision? = null) {
        val state = _uiState.value
        val result = readController.openAndRead(
            assetId = asset.assetId,
            displayName = asset.displayName,
            networkKind = state.networkKind,
            policy = state.transferPolicy,
            userConsent = consent,
        )
        when (result) {
            is DirectReadState.NeedsFullDownloadConsent -> {
                _uiState.update { it.copy(readState = result, pendingConsentRequest = result) }
            }
            is DirectReadState.CacheHitReady -> {
                _uiState.update {
                    it.copy(
                        readState = result,
                        pendingConsentRequest = null,
                        statusBanner = if (result.offline) {
                            "离线命中本地有效缓存：${asset.displayName}"
                        } else {
                            "命中本地缓存：${asset.displayName}"
                        },
                    )
                }
            }
            is DirectReadState.DirectRangeStreaming -> {
                _uiState.update {
                    it.copy(
                        readState = result,
                        pendingConsentRequest = null,
                        statusBanner = "直读 ${result.pluginId} (${result.instanceId}) Range 切片成功，未经过桌面/Worker",
                    )
                }
            }
            is DirectReadState.FullDownloadCompleted -> {
                _uiState.update {
                    it.copy(
                        readState = result,
                        pendingConsentRequest = null,
                        statusBanner = "已按用户确认整件下载并缓存：${asset.displayName}",
                    )
                }
                refresh()
            }
            is DirectReadState.OfflineUnavailable -> {
                _uiState.update {
                    it.copy(readState = result, pendingConsentRequest = null, statusBanner = result.message)
                }
            }
            is DirectReadState.Failed -> {
                _uiState.update {
                    it.copy(readState = result, pendingConsentRequest = null, statusBanner = "${result.code}: ${result.message}")
                }
            }
            DirectReadState.Idle -> Unit
        }
    }

    fun resolveRangeConsent(decision: ConsentDecision) {
        val prompt = _uiState.value.pendingConsentRequest ?: return
        val asset = core.query(QueryRule(spaceId = "space-mobile-demo")).items
            .firstOrNull { it.assetId == prompt.assetId }
            ?: return
        openAssetDirect(asset, consent = decision)
    }

    fun dismissConsentDialog() {
        _uiState.update { it.copy(pendingConsentRequest = null) }
    }

    fun selectFacetDimension(dimension: String) {
        _uiState.update { it.copy(selectedFacetDimension = dimension) }
        refresh()
    }

    fun toggleFacetFilter(dimension: String, bucketId: String) {
        _uiState.update { state ->
            val next = state.activeFacetFilters.toMutableMap()
            if (next[dimension] == bucketId) next.remove(dimension) else next[dimension] = bucketId
            state.copy(activeFacetFilters = next)
        }
        refresh()
    }

    fun clearFacetFilters() {
        _uiState.update { it.copy(activeFacetFilters = emptyMap()) }
        refresh()
    }

    fun wakeWorkerNow() {
        val outcome = app.workRunner.runOnce(workerTag = "manual-wake")
        _uiState.update { it.copy(statusBanner = "唤醒 Core 队列结果：$outcome") }
        refresh()
    }

    fun resumeJob(jobId: String) {
        core.resumeJob(jobId)
        _uiState.update { it.copy(statusBanner = "任务已恢复至 queued：$jobId") }
        refresh()
    }

    fun simulateReauthorizeMedia() {
        grantTracker.reauthorize("src-mediastore", MediaAccessLevel.FULL)
        val demo = core as? InMemoryPfsCoreBridge
        demo?.getSourceGrant("src-mediastore")?.let { g ->
            val allObs = core.listTrackedObservations("src-mediastore")
            grantTracker.ingestBatch(g.copy(accessLevel = MediaAccessLevel.FULL), allObs)
        }
        _uiState.update { it.copy(statusBanner = "模拟重新授予相册完整权限；暂停任务已恢复排队，无任何项目被删除。") }
        refresh()
    }

    fun setNetworkKind(networkKind: NetworkKind) {
        _uiState.update { it.copy(networkKind = networkKind) }
    }

    fun toggleCellularFullDownload(allowed: Boolean) {
        _uiState.update {
            it.copy(transferPolicy = it.transferPolicy.copy(allowCellularFullDownload = allowed))
        }
    }

    fun evictRebuildableCache() {
        val res = core.evictCache()
        _uiState.update {
            it.copy(
                lastEvictResult = res,
                statusBanner = "已驱逐 ${res.evictedCount} 项缓存 (${res.evictedBytes} B)；跳过 ${res.skippedReasons.size} 项受保护内容",
            )
        }
        refresh()
    }

    fun clearBanner() {
        _uiState.update { it.copy(statusBanner = null) }
    }
}

class PfsViewModelFactory(private val app: PfsApplication) : ViewModelProvider.Factory {
    @Suppress("UNCHECKED_CAST")
    override fun <T : ViewModel> create(modelClass: Class<T>): T {
        return PfsViewModel(app) as T
    }
}
