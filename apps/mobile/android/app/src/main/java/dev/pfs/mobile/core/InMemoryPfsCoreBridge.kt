package dev.pfs.mobile.core

import java.util.UUID
import java.util.concurrent.atomic.AtomicLong

/**
 * In-memory M0/preview implementation of [PfsCoreBridge] enforcing real TDD v2.5 invariants:
 * - M01: partial/revoked source grants hide or pause items and pause dependent jobs; NEVER delete items.
 *        Overlapping observations across sources deduplicate cleanly.
 * - M02: direct reads honor offline cache hits, expose genuine vs degraded Range slices, and support
 *        both `s3` and `webdav` instances without routing through Desktop or Worker.
 * - M03: single durable `jobs` queue with `kind + dedupKey + inputRev` idempotency, `opId = importId`
 *        request-digest conflict detection, strict `local_acceptance` vs `terminal` receipt separation,
 *        and restart reconciliation preserving user input on conflict.
 */
class InMemoryPfsCoreBridge(
    private val spaceId: String = "space-mobile-demo",
    private val actorDevice: String = "android-pixel-demo",
    private val clockMs: () -> Long = { System.currentTimeMillis() },
    private val seedDemoData: Boolean = true,
) : PfsCoreBridge {

    private val lock = Any()
    private val seqCounter = AtomicLong(10L)

    private val plugins = mutableListOf<PluginDescriptor>()
    private val instances = linkedMapOf<String, StorageInstanceState>()
    private val grants = linkedMapOf<String, SourceGrant>()
    private val observations = linkedMapOf<String, SourceObservation>() // key = sourceId::originId::incarnation
    private val originAliasToAsset = linkedMapOf<String, String>() // key = originId::incarnation -> assetId
    private val assets = linkedMapOf<String, AssetSummary>()
    private val assetBytes = linkedMapOf<String, ByteArray>()
    private val handles = linkedMapOf<String, ReadHandle>()
    private val jobs = linkedMapOf<String, JobRecord>()
    private val jobKeyIndex = linkedMapOf<String, String>() // kind::dedupKey::inputRev -> jobId
    private val plans = linkedMapOf<String, CommandPlan>()
    private val planCommands = linkedMapOf<String, OperationCommand>()
    private val receipts = linkedMapOf<String, OperationReceiptRecord>() // opId -> record

    init {
        initPluginsAndInstances()
        if (seedDemoData) {
            seedSampleCatalog()
        }
    }

    private fun initPluginsAndInstances() {
        plugins += PluginDescriptor(
            pluginId = "local",
            pluginVersion = "0.1.0",
            pluginApi = 1,
            configSchema = 1,
            displayName = "本地目录参考适配器",
            declared = DeclaredCapabilities(
                read = true, writeNew = true, conditionalCreate = true, rangeRead = true,
                multipartUpload = false, listParts = false, exactVersionDelete = false,
                deleteTerminationProof = false, serverChecksum = false, quota = true,
            ),
        )
        plugins += PluginDescriptor(
            pluginId = "s3",
            pluginVersion = "0.1.0",
            pluginApi = 1,
            configSchema = 1,
            displayName = "S3 兼容对象存储",
            declared = DeclaredCapabilities(
                read = true, writeNew = true, conditionalCreate = true, rangeRead = true,
                multipartUpload = true, listParts = true, exactVersionDelete = true,
                deleteTerminationProof = false, serverChecksum = false, quota = false,
            ),
        )
        plugins += PluginDescriptor(
            pluginId = "webdav",
            pluginVersion = "0.1.0",
            pluginApi = 1,
            configSchema = 1,
            displayName = "WebDAV 存储服务",
            declared = DeclaredCapabilities(
                read = true, writeNew = true, conditionalCreate = false, rangeRead = true,
                multipartUpload = false, listParts = false, exactVersionDelete = false,
                deleteTerminationProof = false, serverChecksum = false, quota = true,
            ),
        )

        val now = clockMs()
        val expires = now + 86_400_000L

        instances["inst-s3-primary"] = StorageInstanceState(
            instanceId = "inst-s3-primary",
            pluginId = "s3",
            displayName = "主仓库 · S3 兼容桶 A",
            role = StorageRole.PRIMARY,
            failureDomain = "cloud-account-a",
            rootIdentityMasked = "s3://***-bucket-a/pfs/",
            bindingState = "ready",
            independentBackupVerified = false,
            capabilities = CapabilityReport(
                deviceId = actorDevice,
                instanceId = "inst-s3-primary",
                pluginId = "s3",
                pluginVersion = "0.1.0",
                configRev = 3L,
                observedAtMs = now,
                expiresAtMs = expires,
                rangeRead = CapabilityStatus.AVAILABLE,
                conditionalCreate = CapabilityStatus.AVAILABLE,
                multipartUpload = CapabilityStatus.AVAILABLE,
                listParts = CapabilityStatus.AVAILABLE,
                readbackVerify = CapabilityStatus.AVAILABLE,
                exactVersionDelete = CapabilityStatus.UNVERIFIED,
                deleteTerminationProof = CapabilityStatus.UNSUPPORTED,
                quota = CapabilityStatus.UNSUPPORTED,
                safeForPublish = false, // mobile v1 is not an authoritative publisher
                safeForGc = false,
                warnings = listOf("移动端仅直读与上传，不执行远端 GC"),
            ),
        )

        instances["inst-webdav-archive"] = StorageInstanceState(
            instanceId = "inst-webdav-archive",
            pluginId = "webdav",
            displayName = "备用读取 · 家用 NAS WebDAV",
            role = StorageRole.REPLICA,
            failureDomain = "home-nas-rack-1",
            rootIdentityMasked = "https://nas.***/dav/pfs/",
            bindingState = "ready",
            independentBackupVerified = false,
            capabilities = CapabilityReport(
                deviceId = actorDevice,
                instanceId = "inst-webdav-archive",
                pluginId = "webdav",
                pluginVersion = "0.1.0",
                configRev = 2L,
                observedAtMs = now,
                expiresAtMs = expires,
                rangeRead = CapabilityStatus.UNSUPPORTED, // demonstrates M02 HTTP 200 full-object fallback
                conditionalCreate = CapabilityStatus.UNSUPPORTED,
                multipartUpload = CapabilityStatus.UNSUPPORTED,
                listParts = CapabilityStatus.UNSUPPORTED,
                readbackVerify = CapabilityStatus.AVAILABLE,
                exactVersionDelete = CapabilityStatus.UNSUPPORTED,
                deleteTerminationProof = CapabilityStatus.UNSUPPORTED,
                quota = CapabilityStatus.AVAILABLE,
                safeForPublish = false,
                safeForGc = false,
                warnings = listOf("该实例返回整件 (HTTP 200)，Range 读将触发整件下载确认"),
            ),
        )

        instances["inst-s3-backup"] = StorageInstanceState(
            instanceId = "inst-s3-backup",
            pluginId = "s3",
            displayName = "独立版本备份 · 账户 B 桶",
            role = StorageRole.BACKUP,
            failureDomain = "cloud-account-b",
            rootIdentityMasked = "s3://***-backup-b/pfs/",
            bindingState = "ready",
            independentBackupVerified = true,
            capabilities = CapabilityReport(
                deviceId = actorDevice,
                instanceId = "inst-s3-backup",
                pluginId = "s3",
                pluginVersion = "0.1.0",
                configRev = 1L,
                observedAtMs = now,
                expiresAtMs = expires,
                rangeRead = CapabilityStatus.AVAILABLE,
                conditionalCreate = CapabilityStatus.AVAILABLE,
                multipartUpload = CapabilityStatus.AVAILABLE,
                listParts = CapabilityStatus.AVAILABLE,
                readbackVerify = CapabilityStatus.AVAILABLE,
                exactVersionDelete = CapabilityStatus.UNSUPPORTED,
                deleteTerminationProof = CapabilityStatus.UNSUPPORTED,
                quota = CapabilityStatus.UNSUPPORTED,
                safeForPublish = false,
                safeForGc = false,
                warnings = listOf("独立故障域只读备份，普通同步 GC 不可触碰"),
            ),
        )
    }

    private fun seedSampleCatalog() {
        val now = clockMs()
        grants["src-mediastore"] = SourceGrant(
            sourceId = "src-mediastore",
            kind = SourceKind.MEDIA_STORE,
            displayName = "手机相册 (MediaStore)",
            treeUriOrBucket = "media://images+video",
            accessLevel = MediaAccessLevel.PARTIAL,
            grantedOriginIds = setOf("ms-1001", "ms-1002"),
            isReadOnly = true,
            scanRev = 4L,
            lastVerifiedAtMs = now - 120_000L,
        )
        grants["src-saf-docs"] = SourceGrant(
            sourceId = "src-saf-docs",
            kind = SourceKind.SAF_TREE,
            displayName = "扫描件目录 (SAF)",
            treeUriOrBucket = "content://com.android.externalstorage.documents/tree/primary%3ADocuments%2FScans",
            accessLevel = MediaAccessLevel.FULL,
            grantedOriginIds = setOf("saf-2001"),
            isReadOnly = true,
            scanRev = 2L,
            lastVerifiedAtMs = now - 60_000L,
        )

        val demoAssets = listOf(
            AssetSummary(
                assetId = "asset-local-1",
                spaceId = spaceId,
                kind = "photo",
                lifecycle = "active",
                displayName = "西湖晨雾_IMG_1001.heic",
                currentRevId = "rev-1",
                sizeBytes = 3_420_000L,
                sourceKind = SourceKind.MEDIA_STORE,
                isCachedOffline = true,
                primaryInstanceId = null,
                verificationLevel = VerificationLevel.UNVERIFIED,
                backupCovered = false,
                opId = null,
                createdSeq = 1L,
                changedSeq = 1L,
                facetValues = mapOf(
                    "core.kind" to "photo",
                    "core.month" to "2026-12",
                    "photo.place" to "杭州",
                    "person.id" to null, // unknown bucket
                    "collection.id" to "冬季旅行",
                ),
            ),
            AssetSummary(
                assetId = "asset-pending-2",
                spaceId = spaceId,
                kind = "video",
                lifecycle = "active",
                displayName = "元旦烟花_VID_1002.mp4",
                currentRevId = "rev-2",
                sizeBytes = 42_800_000L,
                sourceKind = SourceKind.MEDIA_STORE,
                isCachedOffline = true,
                primaryInstanceId = "inst-s3-primary",
                verificationLevel = VerificationLevel.UNVERIFIED,
                backupCovered = false,
                opId = "op-import-1002",
                createdSeq = 2L,
                changedSeq = 2L,
                facetValues = mapOf(
                    "core.kind" to "video",
                    "core.month" to "2026-12",
                    "photo.place" to "杭州",
                    "person.id" to "家人",
                    "collection.id" to "冬季旅行",
                ),
            ),
            AssetSummary(
                assetId = "asset-remote-3",
                spaceId = spaceId,
                kind = "document",
                lifecycle = "active",
                displayName = "体检报告_2026.pdf",
                currentRevId = "rev-3",
                sizeBytes = 8_600_000L,
                sourceKind = SourceKind.SAF_TREE,
                isCachedOffline = false,
                primaryInstanceId = "inst-s3-primary",
                verificationLevel = VerificationLevel.DECRYPT_PLAINTEXT,
                backupCovered = true,
                opId = "op-import-2001",
                createdSeq = 3L,
                changedSeq = 3L,
                facetValues = mapOf(
                    "core.kind" to "document",
                    "core.month" to "2026-11",
                    "photo.place" to null,
                    "person.id" to "本人",
                    "collection.id" to "重要证件",
                ),
            ),
            AssetSummary(
                assetId = "asset-webdav-4",
                spaceId = spaceId,
                kind = "document",
                lifecycle = "active",
                displayName = "NAS归档录像_未支持Range.mkv",
                currentRevId = "rev-4",
                sizeBytes = 128_000_000L,
                sourceKind = null,
                isCachedOffline = false,
                primaryInstanceId = "inst-webdav-archive",
                verificationLevel = VerificationLevel.DESTINATION_CIPHER_READBACK,
                backupCovered = false,
                opId = "op-import-3001",
                createdSeq = 4L,
                changedSeq = 4L,
                facetValues = mapOf(
                    "core.kind" to "video",
                    "core.month" to "2026-10",
                    "photo.place" to null,
                    "person.id" to null,
                    "collection.id" to "家庭录像",
                ),
            ),
            AssetSummary(
                assetId = "asset-conflict-5",
                spaceId = spaceId,
                kind = "document",
                lifecycle = "active",
                displayName = "报销发票_12月.pdf",
                currentRevId = "rev-5",
                sizeBytes = 1_240_000L,
                sourceKind = SourceKind.SAF_TREE,
                isCachedOffline = true,
                primaryInstanceId = "inst-s3-primary",
                verificationLevel = VerificationLevel.SOURCE_TRANSFER_DIGEST,
                backupCovered = false,
                opId = "op-rename-4001",
                createdSeq = 5L,
                changedSeq = 5L,
                facetValues = mapOf(
                    "core.kind" to "document",
                    "core.month" to "2026-12",
                    "photo.place" to null,
                    "person.id" to "本人",
                    "collection.id" to "报销",
                ),
            ),
        )
        for (asset in demoAssets) {
            assets[asset.assetId] = asset
            assetBytes[asset.assetId] = "PFS_DEMO_CONTENT:${asset.assetId}:${asset.displayName}".toByteArray()
        }

        // Seed receipts spanning all M03 visual states:
        // 1. Pending upload job
        jobs["job-upload-1002"] = JobRecord(
            jobId = "job-upload-1002",
            kind = JobKind.COLLECT_UPLOAD,
            dedupKey = "src-mediastore:ms-1002",
            instanceId = "inst-s3-primary",
            bindingRev = 3L,
            inputRev = "sha256:aaa1002:rev1",
            opId = "op-import-1002",
            sourceId = "src-mediastore",
            originId = "ms-1002",
            payloadJson = """{"display_name":"元旦烟花_VID_1002.mp4"}""",
            checkpoint = JobCheckpoint(
                confirmedCipherOffset = 12_582_912L,
                totalCipherBytes = 42_810_464L,
                uploadedPartNumbers = listOf(1, 2),
                generationId = "gen-1002",
                sourceInputRev = "sha256:aaa1002:rev1",
            ),
            state = JobState.PAUSED,
            pauseReason = JobPauseReason.WAIT_FOR_WIFI,
            updatedAtMs = now - 30_000L,
        )
        jobKeyIndex["COLLECT_UPLOAD::src-mediastore:ms-1002::sha256:aaa1002:rev1"] = "job-upload-1002"

        // 2. Accepted local / pending publish (publisher offline)
        val cmdPending = OperationCommand(
            opId = "op-import-1002",
            spaceId = spaceId,
            actorDevice = actorDevice,
            entity = "asset",
            entityId = "asset-pending-2",
            kind = "asset.import",
            payloadJson = """{"import_id":"op-import-1002","name":"元旦烟花_VID_1002.mp4"}""",
            requestDigest = "d1002aa8f90c",
            userInputSummary = "加入「冬季旅行」相册",
        )
        receipts[cmdPending.opId] = OperationReceiptRecord(
            command = cmdPending,
            localAcceptance = OperationReceipt(
                receiptId = "rcpt-local-1002",
                opId = cmdPending.opId,
                spaceId = spaceId,
                requestDigest = cmdPending.requestDigest,
                receiptKind = ReceiptKind.LOCAL_ACCEPTANCE,
                status = OperationState.PENDING_PUBLISH,
                updatedAtMs = now - 25_000L,
            ),
            uploadStage = UploadStage.PENDING_UPLOAD,
            verificationLevel = VerificationLevel.UNVERIFIED,
        )

        val cmdUploadedPendingPublish = OperationCommand(
            opId = "op-import-3001",
            spaceId = spaceId,
            actorDevice = actorDevice,
            entity = "asset",
            entityId = "asset-webdav-4",
            kind = "asset.import",
            payloadJson = """{"import_id":"op-import-3001","name":"NAS归档录像_未支持Range.mkv"}""",
            requestDigest = "d3001cc4e81b",
            userInputSummary = "已直传到主存储，等待发布者裁决",
        )
        receipts[cmdUploadedPendingPublish.opId] = OperationReceiptRecord(
            command = cmdUploadedPendingPublish,
            localAcceptance = OperationReceipt(
                receiptId = "rcpt-local-3001",
                opId = cmdUploadedPendingPublish.opId,
                spaceId = spaceId,
                requestDigest = cmdUploadedPendingPublish.requestDigest,
                receiptKind = ReceiptKind.LOCAL_ACCEPTANCE,
                status = OperationState.PENDING_PUBLISH,
                updatedAtMs = now - 18_000L,
            ),
            uploadStage = UploadStage.UPLOADED_PENDING_PUBLISH,
            verificationLevel = VerificationLevel.DESTINATION_CIPHER_READBACK,
        )

        // 3. Committed remote AND independent backup covered
        val cmdBackedUp = OperationCommand(
            opId = "op-import-2001",
            spaceId = spaceId,
            actorDevice = actorDevice,
            entity = "asset",
            entityId = "asset-remote-3",
            kind = "asset.import",
            payloadJson = """{"import_id":"op-import-2001","name":"体检报告_2026.pdf"}""",
            requestDigest = "d2001bb7a34f",
            userInputSummary = "归档到「重要证件」",
        )
        receipts[cmdBackedUp.opId] = OperationReceiptRecord(
            command = cmdBackedUp,
            localAcceptance = OperationReceipt(
                receiptId = "rcpt-local-2001",
                opId = cmdBackedUp.opId,
                spaceId = spaceId,
                requestDigest = cmdBackedUp.requestDigest,
                receiptKind = ReceiptKind.LOCAL_ACCEPTANCE,
                status = OperationState.ACCEPTED_LOCAL,
                updatedAtMs = now - 90_000L,
            ),
            terminal = OperationReceipt(
                receiptId = "rcpt-term-2001",
                opId = cmdBackedUp.opId,
                spaceId = spaceId,
                requestDigest = cmdBackedUp.requestDigest,
                receiptKind = ReceiptKind.TERMINAL,
                status = OperationState.COMMITTED_REMOTE,
                decisionSource = DecisionSource.PUBLISHER,
                decisionEpoch = "ep-desktop-2026a",
                decisionSeq = 42L,
                updatedAtMs = now - 70_000L,
            ),
            uploadStage = UploadStage.UPLOADED_PENDING_PUBLISH,
            verificationLevel = VerificationLevel.DECRYPT_PLAINTEXT,
            primaryFailureDomain = "cloud-account-a",
            independentBackupCovered = true,
            backupFailureDomain = "cloud-account-b",
            restoreDrillPassed = true,
            localDigestUnchanged = true,
        )

        // 4. Conflict preserving user input
        val cmdConflict = OperationCommand(
            opId = "op-rename-4001",
            spaceId = spaceId,
            actorDevice = actorDevice,
            entity = "entry",
            entityId = "entry-4001",
            kind = "entry.rename",
            expectedNameRev = 3L,
            payloadJson = """{"name":"报销发票_12月_已核验.pdf"}""",
            requestDigest = "d4001ee2b990",
            userInputSummary = "报销发票_12月_已核验.pdf",
        )
        receipts[cmdConflict.opId] = OperationReceiptRecord(
            command = cmdConflict,
            localAcceptance = OperationReceipt(
                receiptId = "rcpt-local-4001",
                opId = cmdConflict.opId,
                spaceId = spaceId,
                requestDigest = cmdConflict.requestDigest,
                receiptKind = ReceiptKind.LOCAL_ACCEPTANCE,
                status = OperationState.ACCEPTED_LOCAL,
                updatedAtMs = now - 50_000L,
            ),
            terminal = OperationReceipt(
                receiptId = "rcpt-term-4001",
                opId = cmdConflict.opId,
                spaceId = spaceId,
                requestDigest = cmdConflict.requestDigest,
                receiptKind = ReceiptKind.TERMINAL,
                status = OperationState.CONFLICT,
                decisionSource = DecisionSource.PUBLISHER,
                decisionEpoch = "ep-desktop-2026a",
                decisionSeq = 45L,
                conflictDetail = ConflictDetail(
                    reason = "REV_CONFLICT: expected_name_rev=3, actual_name_rev=4",
                    localValue = "报销发票_12月_已核验.pdf",
                    remoteValue = "12月差旅发票_终版.pdf",
                    preservedUserInput = "报销发票_12月_已核验.pdf",
                ),
                updatedAtMs = now - 40_000L,
            ),
            uploadStage = UploadStage.UPLOADED_PENDING_PUBLISH,
            verificationLevel = VerificationLevel.SOURCE_TRANSFER_DIGEST,
        )

        // Seed sample observations
        observations["src-mediastore::ms-1001::inc-1"] = SourceObservation(
            sourceId = "src-mediastore",
            originId = "ms-1001",
            incarnation = "inc-1",
            name = "西湖晨雾_IMG_1001.heic",
            mimeType = "image/heic",
            kind = "photo",
            sizeBytes = 3_420_000L,
            mtimeMs = now - 500_000L,
            contentUri = "content://media/external/images/media/1001",
            status = ObservationStatus.VISIBLE,
            observedScanRev = 4L,
        )
        observations["src-mediastore::ms-1002::inc-1"] = SourceObservation(
            sourceId = "src-mediastore",
            originId = "ms-1002",
            incarnation = "inc-1",
            name = "元旦烟花_VID_1002.mp4",
            mimeType = "video/mp4",
            kind = "video",
            sizeBytes = 42_800_000L,
            mtimeMs = now - 300_000L,
            contentUri = "content://media/external/video/media/1002",
            status = ObservationStatus.VISIBLE,
            observedScanRev = 4L,
        )
        observations["src-mediastore::ms-1003::inc-1"] = SourceObservation(
            sourceId = "src-mediastore",
            originId = "ms-1003",
            incarnation = "inc-1",
            name = "未授权照片_IMG_1003.jpg",
            mimeType = "image/jpeg",
            kind = "photo",
            sizeBytes = 2_100_000L,
            mtimeMs = now - 400_000L,
            contentUri = "content://media/external/images/media/1003",
            status = ObservationStatus.HIDDEN_UNGRANTED,
            observedScanRev = 3L,
        )
    }

    override fun describe(): VersionsAndFeatures = VersionsAndFeatures(
        sdkApi = 1,
        pluginApi = 1,
        dbSchemaVersion = 25,
        vaultFormatVersion = 1,
        commandSchemaMinRead = 1,
        commandSchemaMaxWrite = 2,
        enabledFeatures = listOf("base", "vault"),
        mobileScope = MobileScopeFlags(
            vaultCreation = false,
            hardlinkOps = false,
            authoritativePublisher = false,
            remoteGc = false,
        ),
    )

    override fun listStoragePlugins(): List<PluginDescriptor> = synchronized(lock) { plugins.toList() }

    override fun listStorageInstances(): List<StorageInstanceState> = synchronized(lock) {
        instances.values.toList()
    }

    override fun probeStorage(instanceId: String, allowWriteTest: Boolean): CapabilityReport = synchronized(lock) {
        val inst = instances[instanceId] ?: throw PfsCoreException(
            PfsError(ErrorCode.NOT_FOUND, "Unknown instance: $instanceId", false, "Check storage bindings.")
        )
        val now = clockMs()
        val refreshed = inst.capabilities.copy(
            observedAtMs = now,
            expiresAtMs = now + 86_400_000L,
        )
        instances[instanceId] = inst.copy(capabilities = refreshed)
        refreshed
    }

    override fun attachSource(grant: SourceGrant, options: ScanOptions): JobRecord = synchronized(lock) {
        require(options.readOnly) { "Mobile v1 sources must remain read-only." }
        grants[grant.sourceId] = grant.copy(isReadOnly = true)
        val dedupKey = "scan:${grant.sourceId}"
        val inputRev = "rev-${grant.scanRev}-${grant.accessLevel}"
        val composite = "SOURCE_SCAN::$dedupKey::$inputRev"
        jobKeyIndex[composite]?.let { existingId ->
            return@synchronized jobs.getValue(existingId)
        }
        val jobId = "job-${UUID.randomUUID().toString().take(8)}"
        val job = JobRecord(
            jobId = jobId,
            kind = JobKind.SOURCE_SCAN,
            dedupKey = dedupKey,
            inputRev = inputRev,
            sourceId = grant.sourceId,
            payloadJson = """{"source_id":"${grant.sourceId}","read_only":true}""",
            state = if (grant.accessLevel == MediaAccessLevel.REVOKED || grant.accessLevel == MediaAccessLevel.DENIED) {
                JobState.PAUSED
            } else {
                JobState.QUEUED
            },
            pauseReason = if (grant.accessLevel == MediaAccessLevel.REVOKED || grant.accessLevel == MediaAccessLevel.DENIED) {
                JobPauseReason.PERMISSION_REQUIRED
            } else {
                null
            },
            updatedAtMs = clockMs(),
        )
        jobs[jobId] = job
        jobKeyIndex[composite] = jobId
        job
    }

    override fun syncSourceObservation(
        grant: SourceGrant,
        observations: List<SourceObservation>,
    ): SourceSyncResult = synchronized(lock) {
        grants[grant.sourceId] = grant.copy(isReadOnly = true)
        val warnings = mutableListOf<String>()
        var deduplicatedOverlapCount = 0

        // 1. Update observed entries (deduplicating overlapping origin+incarnation identities).
        val seenKeys = mutableSetOf<String>()
        for (obs in observations) {
            val key = "${obs.sourceId}::${obs.originId}::${obs.incarnation}"
            val aliasKey = "${obs.originId}::${obs.incarnation}"
            seenKeys += key
            if (aliasKey in originAliasToAsset && this.observations[key] == null) {
                deduplicatedOverlapCount++
            }
            val assetId = originAliasToAsset.getOrPut(aliasKey) { "asset-${obs.originId}" }
            val nextStatus = when (grant.accessLevel) {
                MediaAccessLevel.REVOKED, MediaAccessLevel.DENIED -> ObservationStatus.PAUSED_PERMISSION_REQUIRED
                MediaAccessLevel.PARTIAL -> if (obs.originId in grant.grantedOriginIds) {
                    ObservationStatus.VISIBLE
                } else {
                    ObservationStatus.HIDDEN_UNGRANTED
                }
                MediaAccessLevel.FULL -> ObservationStatus.VISIBLE
            }
            this.observations[key] = obs.copy(status = nextStatus, observedScanRev = grant.scanRev)
            if (assetId !in assets) {
                assets[assetId] = AssetSummary(
                    assetId = assetId,
                    spaceId = spaceId,
                    kind = obs.kind,
                    lifecycle = "active",
                    displayName = obs.name,
                    sizeBytes = obs.sizeBytes,
                    sourceKind = grant.kind,
                    isCachedOffline = true,
                    observationStatus = nextStatus,
                    createdSeq = seqCounter.incrementAndGet(),
                    changedSeq = seqCounter.get(),
                )
            } else {
                assets[assetId] = assets.getValue(assetId).copy(observationStatus = nextStatus)
            }
        }

        // 2. For previously known observations under this source NOT seen in this batch:
        //    NEVER treat missing items as deleted under PARTIAL, REVOKED, or DENIED grants (M01).
        val pausedJobIds = mutableListOf<String>()
        var hiddenCount = 0
        var pausedPermCount = 0
        var visibleCount = 0

        for ((key, existing) in this.observations.toMap()) {
            if (existing.sourceId != grant.sourceId) continue
            val updatedStatus = when (grant.accessLevel) {
                MediaAccessLevel.REVOKED, MediaAccessLevel.DENIED -> ObservationStatus.PAUSED_PERMISSION_REQUIRED
                MediaAccessLevel.PARTIAL -> when {
                    key in seenKeys && existing.originId in grant.grantedOriginIds -> ObservationStatus.VISIBLE
                    existing.originId !in grant.grantedOriginIds -> ObservationStatus.HIDDEN_UNGRANTED
                    else -> existing.status
                }
                MediaAccessLevel.FULL -> if (key in seenKeys) ObservationStatus.VISIBLE else existing.status
            }
            if (updatedStatus != existing.status) {
                this.observations[key] = existing.copy(status = updatedStatus)
                originAliasToAsset["${existing.originId}::${existing.incarnation}"]?.let { aid ->
                    assets[aid]?.let { assets[aid] = it.copy(observationStatus = updatedStatus) }
                }
            }
            when (updatedStatus) {
                ObservationStatus.VISIBLE -> visibleCount++
                ObservationStatus.HIDDEN_UNGRANTED -> hiddenCount++
                ObservationStatus.PAUSED_PERMISSION_REQUIRED -> pausedPermCount++
                ObservationStatus.SOURCE_OFFLINE -> Unit
            }
        }

        // 3. Pause active jobs whose source lost permission (never deleting queued/checkpointed work).
        val needsReauth = grant.accessLevel == MediaAccessLevel.REVOKED ||
            grant.accessLevel == MediaAccessLevel.DENIED ||
            grant.accessLevel == MediaAccessLevel.PARTIAL
        if (grant.accessLevel == MediaAccessLevel.REVOKED || grant.accessLevel == MediaAccessLevel.DENIED) {
            for ((jid, job) in jobs.toMap()) {
                if (job.sourceId == grant.sourceId && job.state in setOf(JobState.QUEUED, JobState.RUNNING)) {
                    jobs[jid] = job.copy(
                        state = JobState.PAUSED,
                        pauseReason = JobPauseReason.PERMISSION_REQUIRED,
                        claimToken = null,
                        lastError = PfsError(
                            code = ErrorCode.PERMISSION_REQUIRED,
                            message = "Source grant revoked or denied for ${grant.sourceId}.",
                            retryable = false,
                            nextStep = "Re-authorize the source in Android system picker.",
                        ),
                        updatedAtMs = clockMs(),
                    )
                    pausedJobIds += jid
                }
            }
            warnings += "来源授权已撤销/拒绝：相关任务已暂停，未授权项目不会被视为删除。"
        } else if (grant.accessLevel == MediaAccessLevel.PARTIAL) {
            for ((jid, job) in jobs.toMap()) {
                if (job.sourceId == grant.sourceId &&
                    job.originId != null &&
                    job.originId !in grant.grantedOriginIds &&
                    job.state in setOf(JobState.QUEUED, JobState.RUNNING)
                ) {
                    jobs[jid] = job.copy(
                        state = JobState.PAUSED,
                        pauseReason = JobPauseReason.PERMISSION_REQUIRED,
                        claimToken = null,
                        updatedAtMs = clockMs(),
                    )
                    pausedJobIds += jid
                }
            }
            warnings += "当前为部分媒体授权：未授权项目已隐藏，不会被标记为删除。"
        }

        SourceSyncResult(
            sourceId = grant.sourceId,
            accessLevel = grant.accessLevel,
            visibleCount = visibleCount,
            hiddenUngrantedCount = hiddenCount,
            pausedPermissionCount = pausedPermCount,
            deletedCount = 0, // M01 invariant
            deduplicatedOverlapCount = deduplicatedOverlapCount,
            needsReauthorization = needsReauth,
            pausedJobIds = pausedJobIds,
            warnings = warnings,
        )
    }

    override fun listTrackedObservations(sourceId: String?): List<SourceObservation> = synchronized(lock) {
        observations.values.filter { sourceId == null || it.sourceId == sourceId }
    }

    override fun listChildren(nodeId: String, cursor: String?, pageSize: Int): Page<NodeItem> = synchronized(lock) {
        val readOnlyCap = NodeCapability(
            browse = true,
            hydrate = true,
            stream = true,
            create = false,
            rename = false,
            moveEntry = false,
            addToCollection = true,
            removeFromCollection = false,
            editMetadata = false,
            deleteToTrash = false,
            restore = false,
            evict = false,
            requiresAppConfirmation = true,
            offlineBehavior = "cache_only",
        )
        val items = assets.values
            .filter { it.observationStatus == ObservationStatus.VISIBLE }
            .take(pageSize)
            .map { asset ->
                NodeItem(
                    nodeId = "node-${asset.assetId}",
                    assetId = asset.assetId,
                    label = asset.displayName,
                    nodeKind = asset.kind,
                    sourceUri = null,
                    isCachedOffline = asset.isCachedOffline,
                    observationStatus = asset.observationStatus,
                    capability = readOnlyCap.copy(evict = asset.isCachedOffline && asset.opId == null),
                )
            }
        Page(
            items = items,
            anchor = QueryAnchor(seq = seqCounter.get(), localScanRev = 4L, ruleRev = "r1", policyRev = 1L, timeBucket = "2026-12"),
            warnings = listOf("移动端文件视图仅开放安全读取与加入集合；不含桌面硬链接动作。"),
        )
    }

    override fun query(rule: QueryRule, anchor: QueryAnchor?, cursor: String?): Page<AssetSummary> = synchronized(lock) {
        val filtered = assets.values.filter { asset ->
            if (asset.observationStatus != ObservationStatus.VISIBLE) return@filter false
            if (rule.queryText.isNotBlank() && !asset.displayName.contains(rule.queryText, ignoreCase = true)) {
                return@filter false
            }
            rule.dimensionFilters.all { (dim, wanted) ->
                val value = asset.facetValues[dim]
                if (wanted == "__UNKNOWN__") value == null else value == wanted
            }
        }
        Page(
            items = filtered,
            anchor = QueryAnchor(seq = seqCounter.get(), localScanRev = 4L, ruleRev = "r1", policyRev = 1L, timeBucket = "2026-12"),
        )
    }

    override fun facets(rule: QueryRule, dimension: String, cursor: String?): Page<Bucket> = synchronized(lock) {
        val base = query(rule.copy(dimensionFilters = rule.dimensionFilters - dimension)).items
        val counts = linkedMapOf<String?, Int>()
        for (asset in base) {
            val v = asset.facetValues[dimension]
            counts[v] = (counts[v] ?: 0) + 1
        }
        val buckets = counts.entries
            .sortedWith(compareBy<Map.Entry<String?, Int>> { it.key == null }.thenByDescending { it.value })
            .map { (value, count) ->
                if (value == null) {
                    Bucket(dimension, "__UNKNOWN__", "未知 / 未分析", count, isUnknown = true)
                } else {
                    Bucket(dimension, value, value, count, isUnknown = false)
                }
            }
        Page(items = buckets)
    }

    override fun explain(viewId: String?, assetId: String, anchor: QueryAnchor): ExplainResult = synchronized(lock) {
        val asset = assets[assetId] ?: throw PfsCoreException(
            PfsError(ErrorCode.NOT_FOUND, "Asset not found: $assetId", false, "Reload list.")
        )
        val unknown = asset.facetValues.filterValues { it == null }.keys.toList()
        ExplainResult(
            viewId = viewId,
            assetId = assetId,
            matched = true,
            matchedFacts = asset.facetValues.filterValues { it != null }.map { "${it.key}=${it.value}" },
            unknownFields = unknown,
            evidenceChain = listOf("scope=authorized", "observation=visible"),
        )
    }

    override fun locations(assetId: String): OriginsAndProtection = synchronized(lock) {
        val asset = assets[assetId] ?: throw PfsCoreException(
            PfsError(ErrorCode.NOT_FOUND, "Asset not found: $assetId", false, "Reload list.")
        )
        val entries = listOf(
            LocationEntry(
                entryId = "entry-$assetId",
                name = asset.displayName,
                origin = if (asset.sourceKind != null) "observed" else "managed",
                volumeScope = asset.sourceKind?.name?.lowercase(),
                availability = if (asset.isCachedOffline) "cached_local" else "remote_direct",
            )
        )
        OriginsAndProtection(
            assetId = assetId,
            lifecycle = asset.lifecycle,
            isManaged = asset.primaryInstanceId != null,
            entries = entries,
            knownEntryCount = entries.size,
            completeness = "within_mobile_grant",
            backupCovered = asset.backupCovered,
            verifiedLevels = listOf(asset.verificationLevel),
            protectionRoles = buildList {
                add("working")
                if (asset.isPinnedOffline) add("pinned_keep")
                if (asset.backupCovered) add("independent_backup")
            },
        )
    }

    override fun previewCommand(command: OperationCommand): CommandPlan = synchronized(lock) {
        val blockers = mutableListOf<PfsError>()
        if (command.commandSchema == 1 && (command.kind == "entry.reparent" || command.kind == "entry.update")) {
            blockers += PfsError(
                ErrorCode.UNSUPPORTED_COMMAND_SCHEMA,
                "Legacy v1 ${command.kind} is always rejected.",
                false,
                "Resubmit using command_schema=2.",
                opId = command.opId,
            )
        }
        if (command.kind == "vault.create" || command.kind == "hardlink.merge" || command.kind == "gc.dispatch") {
            blockers += PfsError(
                ErrorCode.FEATURE_DISABLED,
                "Command '${command.kind}' is disabled in mobile v1.",
                false,
                "Run on Desktop or authorized Worker.",
                opId = command.opId,
            )
        }
        val planId = "plan-${UUID.randomUUID().toString().take(8)}"
        val plan = CommandPlan(
            planId = planId,
            opId = command.opId,
            requestDigest = command.requestDigest,
            effects = listOf("排队命令 ${command.kind} (${command.entity}:${command.entityId})"),
            blockers = blockers,
            expiresAtMs = clockMs() + 300_000L,
        )
        plans[planId] = plan
        planCommands[planId] = command
        plan
    }

    override fun commitCommand(planId: String, opId: String): OperationReceipt = synchronized(lock) {
        val command = planCommands[planId] ?: throw PfsCoreException(
            PfsError(ErrorCode.STALE_PLAN, "Plan not found or expired: $planId", false, "Preview again.", opId)
        )
        val plan = plans.getValue(planId)
        if (plan.blockers.isNotEmpty()) {
            throw PfsCoreException(plan.blockers.first())
        }
        if (clockMs() > plan.expiresAtMs) {
            throw PfsCoreException(
                PfsError(ErrorCode.STALE_PLAN, "Plan expired.", false, "Re-preview command.", opId)
            )
        }
        // D14 / §8.1: Check existing op_id idempotency & request_digest conflict BEFORE mutating state.
        receipts[opId]?.let { existing ->
            if (existing.command.requestDigest != command.requestDigest) {
                throw PfsCoreException(
                    PfsError(
                        ErrorCode.REV_CONFLICT,
                        "op_id '$opId' already exists with a different request_digest.",
                        false,
                        "Use a new op_id for changed parameters.",
                        opId = opId,
                    )
                )
            }
            return@synchronized existing.terminal ?: existing.localAcceptance!!
        }

        val acceptance = OperationReceipt(
            receiptId = "rcpt-local-${UUID.randomUUID().toString().take(8)}",
            opId = opId,
            spaceId = command.spaceId,
            requestDigest = command.requestDigest,
            receiptKind = ReceiptKind.LOCAL_ACCEPTANCE,
            status = OperationState.PENDING_PUBLISH,
            decisionSource = null,
            decisionEpoch = null,
            decisionSeq = null,
            updatedAtMs = clockMs(),
        )
        receipts[opId] = OperationReceiptRecord(
            command = command,
            localAcceptance = acceptance,
            uploadStage = UploadStage.UPLOADED_PENDING_PUBLISH,
        )
        acceptance
    }

    override fun getOperationReceipt(opId: String): OperationReceiptRecord? = synchronized(lock) {
        receipts[opId]
    }

    override fun listReceipts(spaceId: String?): List<OperationReceiptRecord> = synchronized(lock) {
        receipts.values.filter { spaceId == null || it.command.spaceId == spaceId }.sortedByDescending {
            it.terminal?.updatedAtMs ?: it.localAcceptance?.updatedAtMs ?: 0L
        }
    }

    override fun applyPublisherTerminalReceipt(receipt: OperationReceipt): OperationReceiptRecord = synchronized(lock) {
        val existing = receipts[receipt.opId] ?: throw PfsCoreException(
            PfsError(ErrorCode.NOT_FOUND, "No operation found for opId=${receipt.opId}", false, "Check queue.", receipt.opId)
        )
        if (existing.command.requestDigest != receipt.requestDigest) {
            throw PfsCoreException(
                PfsError(
                    ErrorCode.REV_CONFLICT,
                    "Terminal receipt digest mismatch for opId=${receipt.opId}.",
                    false,
                    "Freeze queue and audit publisher conflict.",
                    opId = receipt.opId,
                )
            )
        }
        require(receipt.receiptKind == ReceiptKind.TERMINAL) { "Expected TERMINAL receipt kind." }
        require(receipt.decisionSource == DecisionSource.PUBLISHER) { "Remote terminal receipt requires PUBLISHER source." }
        require(!receipt.decisionEpoch.isNullOrBlank() && receipt.decisionSeq != null) {
            "Publisher terminal receipt requires (epoch, seq)."
        }

        val updated = existing.copy(terminal = receipt)
        receipts[receipt.opId] = updated
        // Close matching queued/review job only when terminal receipt arrives (M03).
        for ((jid, job) in jobs.toMap()) {
            if (job.opId == receipt.opId && job.state != JobState.DONE) {
                jobs[jid] = job.copy(
                    state = if (receipt.status == OperationState.COMMITTED_REMOTE) JobState.DONE else JobState.NEEDS_REVIEW,
                    claimToken = null,
                    updatedAtMs = clockMs(),
                )
            }
        }
        updated
    }

    override fun reconcileOperationAfterRestart(opId: String): OperationReceiptRecord? = synchronized(lock) {
        // Return authoritative existing state by opId without ever duplicating the asset or command.
        receipts[opId]
    }

    override fun openContent(assetId: String, revId: String?, purpose: ReadPurpose): ReadHandle = synchronized(lock) {
        val asset = assets[assetId] ?: throw PfsCoreException(
            PfsError(ErrorCode.NOT_FOUND, "Asset not found: $assetId", false, "Reload view.")
        )
        val handle = ReadHandle(
            handleId = "hdl-${UUID.randomUUID().toString().take(8)}",
            assetId = assetId,
            revId = revId ?: asset.currentRevId,
            instanceId = asset.primaryInstanceId,
            totalPlainBytes = asset.sizeBytes,
            servedFromCache = asset.isCachedOffline,
        )
        handles[handle.handleId] = handle
        handle
    }

    override fun readAt(
        handle: ReadHandle,
        offset: Long,
        length: Int,
        allowFullDownload: Boolean,
        cancelToken: CancelToken,
    ): RangeReadResponse = synchronized(lock) {
        if (cancelToken.isCancelled) {
            throw PfsCoreException(PfsError(ErrorCode.RETRY_LATER, "Read cancelled.", true, "Retry when ready."))
        }
        val active = handles[handle.handleId] ?: throw PfsCoreException(
            PfsError(ErrorCode.NOT_FOUND, "Read handle not open.", false, "Re-open content.")
        )
        if (active.closed) {
            throw PfsCoreException(PfsError(ErrorCode.INVALID_INPUT, "Read handle already closed.", false, "Re-open content."))
        }
        val bytes = assetBytes[active.assetId] ?: ByteArray(0)
        if (active.servedFromCache || active.instanceId == null) {
            val safeOffset = offset.coerceIn(0L, bytes.size.toLong()).toInt()
            val safeEnd = (safeOffset + length.coerceAtLeast(0)).coerceAtMost(bytes.size)
            return@synchronized RangeReadResponse(
                bytes = bytes.copyOfRange(safeOffset, safeEnd),
                isPartialSlice = true,
                totalSizeBytes = active.totalPlainBytes,
                fromCache = true,
            )
        }
        val inst = instances[active.instanceId]
        val rangeSupported = inst?.capabilities?.rangeRead == CapabilityStatus.AVAILABLE
        if (!rangeSupported && !allowFullDownload) {
            // Return full-object indicator without partial slice so caller triggers M02 consent prompt.
            return@synchronized RangeReadResponse(
                bytes = ByteArray(0),
                isPartialSlice = false,
                totalSizeBytes = active.totalPlainBytes,
                fromCache = false,
            )
        }
        val safeOffset = offset.coerceIn(0L, bytes.size.toLong()).toInt()
        val safeEnd = (safeOffset + length.coerceAtLeast(0)).coerceAtMost(bytes.size)
        if (!rangeSupported && allowFullDownload) {
            assets[active.assetId]?.let { assets[active.assetId] = it.copy(isCachedOffline = true) }
            return@synchronized RangeReadResponse(
                bytes = bytes,
                isPartialSlice = false,
                totalSizeBytes = active.totalPlainBytes,
                fromCache = false,
            )
        }
        RangeReadResponse(
            bytes = bytes.copyOfRange(safeOffset, safeEnd),
            isPartialSlice = true,
            totalSizeBytes = active.totalPlainBytes,
            fromCache = false,
        )
    }

    override fun closeHandle(handle: ReadHandle) = synchronized(lock) {
        handles[handle.handleId]?.let { handles[handle.handleId] = it.copy(closed = true) }
        Unit
    }

    override fun evictCache(targetId: String?): EvictResult = synchronized(lock) {
        var evictedBytes = 0L
        var evictedCount = 0
        val skipped = mutableListOf<String>()
        for ((id, asset) in assets.toMap()) {
            if (targetId != null && id != targetId) continue
            if (!asset.isCachedOffline) continue
            val rcpt = asset.opId?.let { receipts[it] }
            val hasPending = rcpt != null && !rcpt.effectiveState.isTerminal
            val hasConflict = rcpt?.effectiveState == OperationState.CONFLICT
            when {
                hasPending -> skipped += "${asset.displayName}: 待上传/待发布内容不可驱逐"
                hasConflict -> skipped += "${asset.displayName}: 冲突内容不可驱逐"
                asset.isPinnedOffline -> skipped += "${asset.displayName}: 已固定离线"
                asset.primaryInstanceId == null -> skipped += "${asset.displayName}: 仅本机唯一内容不可驱逐"
                else -> {
                    assets[id] = asset.copy(isCachedOffline = false)
                    evictedBytes += asset.sizeBytes
                    evictedCount++
                }
            }
        }
        EvictResult(evictedBytes, evictedCount, skipped)
    }

    override fun enqueueCollectJob(request: CollectJobRequest): JobRecord = synchronized(lock) {
        val dedupKey = "${request.sourceId}:${request.originId}"
        val composite = "COLLECT_UPLOAD::$dedupKey::${request.inputRev}"

        // 1. Check receipt digest conflict if importId already existed with different input fingerprint.
        val requestDigest = "sha256:${request.plainSha256}:${request.plainSizeBytes}:${request.targetInstanceId}:${request.displayName}"
        receipts[request.importId]?.let { existingRcpt ->
            if (existingRcpt.command.requestDigest != requestDigest) {
                throw PfsCoreException(
                    PfsError(
                        ErrorCode.REV_CONFLICT,
                        "import_id '${request.importId}' reused with different input parameters.",
                        false,
                        "Create a new import_id for modified content or target.",
                        opId = request.importId,
                    )
                )
            }
        }

        // 2. Deduplicate durable job queue on (kind, dedup_key, input_rev).
        jobKeyIndex[composite]?.let { existingJobId ->
            return@synchronized jobs.getValue(existingJobId)
        }

        val jobId = "job-${UUID.randomUUID().toString().take(8)}"
        val command = OperationCommand(
            opId = request.importId,
            spaceId = request.spaceId,
            actorDevice = actorDevice,
            entity = "asset",
            entityId = "asset-${request.originId}",
            kind = "asset.import",
            payloadJson = """{"import_id":"${request.importId}","name":"${request.displayName}"}""",
            requestDigest = requestDigest,
            userInputSummary = request.userInputSummary ?: request.displayName,
        )
        val acceptance = OperationReceipt(
            receiptId = "rcpt-local-${UUID.randomUUID().toString().take(8)}",
            opId = request.importId,
            spaceId = request.spaceId,
            requestDigest = requestDigest,
            receiptKind = ReceiptKind.LOCAL_ACCEPTANCE,
            status = OperationState.ACCEPTED_LOCAL,
            updatedAtMs = clockMs(),
        )
        receipts.putIfAbsent(
            request.importId,
            OperationReceiptRecord(
                command = command,
                localAcceptance = acceptance,
                uploadStage = UploadStage.PENDING_UPLOAD,
            ),
        )

        val job = JobRecord(
            jobId = jobId,
            kind = JobKind.COLLECT_UPLOAD,
            dedupKey = dedupKey,
            instanceId = request.targetInstanceId,
            bindingRev = request.targetBindingRev,
            inputRev = request.inputRev,
            opId = request.importId,
            sourceId = request.sourceId,
            originId = request.originId,
            payloadJson = command.payloadJson,
            checkpoint = JobCheckpoint(
                confirmedCipherOffset = 0L,
                totalCipherBytes = request.plainSizeBytes + 32L + 16L * ((request.plainSizeBytes + 65535L) / 65536L),
                sourceInputRev = request.inputRev,
            ),
            state = JobState.QUEUED,
            updatedAtMs = clockMs(),
        )
        jobs[jobId] = job
        jobKeyIndex[composite] = jobId
        job
    }

    override fun claimNextRunnableJob(workerTag: String, allowedKinds: Set<JobKind>): JobRecord? = synchronized(lock) {
        val candidate = jobs.values.firstOrNull {
            it.state == JobState.QUEUED && it.kind in allowedKinds
        } ?: return@synchronized null
        val claimed = candidate.copy(
            state = JobState.RUNNING,
            claimToken = "claim-${UUID.randomUUID().toString().take(8)}",
            claimedBy = workerTag,
            updatedAtMs = clockMs(),
        )
        jobs[claimed.jobId] = claimed
        claimed
    }

    override fun advanceJobCheckpoint(jobId: String, claimToken: String, checkpoint: JobCheckpoint): JobRecord =
        synchronized(lock) {
            val job = jobs[jobId] ?: throw PfsCoreException(
                PfsError(ErrorCode.NOT_FOUND, "Job not found: $jobId", false, "Refresh queue.")
            )
            if (job.claimToken != claimToken) {
                throw PfsCoreException(
                    PfsError(ErrorCode.REV_CONFLICT, "Stale claim token for job $jobId.", false, "Re-claim job.")
                )
            }
            val updated = job.copy(checkpoint = checkpoint, updatedAtMs = clockMs())
            jobs[jobId] = updated
            updated
        }

    override fun pauseJob(jobId: String, reason: JobPauseReason, error: PfsError?): JobRecord = synchronized(lock) {
        val job = jobs[jobId] ?: throw PfsCoreException(
            PfsError(ErrorCode.NOT_FOUND, "Job not found: $jobId", false, "Refresh queue.")
        )
        val updated = job.copy(
            state = JobState.PAUSED,
            pauseReason = reason,
            claimToken = null,
            lastError = error,
            updatedAtMs = clockMs(),
        )
        jobs[jobId] = updated
        updated
    }

    override fun markJobNeedsReview(jobId: String, error: PfsError): JobRecord = synchronized(lock) {
        val job = jobs[jobId] ?: throw PfsCoreException(
            PfsError(ErrorCode.NOT_FOUND, "Job not found: $jobId", false, "Refresh queue.")
        )
        val updated = job.copy(
            state = JobState.NEEDS_REVIEW,
            claimToken = null,
            lastError = error,
            updatedAtMs = clockMs(),
        )
        jobs[jobId] = updated
        job.opId?.let { opId ->
            receipts[opId]?.let { rec ->
                if (rec.terminal == null) {
                    receipts[opId] = rec.copy(
                        localAcceptance = rec.localAcceptance?.copy(status = OperationState.NEEDS_REVIEW),
                    )
                }
            }
        }
        updated
    }

    override fun completeJob(jobId: String, claimToken: String, receipt: OperationReceipt): JobRecord =
        synchronized(lock) {
            val job = jobs[jobId] ?: throw PfsCoreException(
                PfsError(ErrorCode.NOT_FOUND, "Job not found: $jobId", false, "Refresh queue.")
            )
            if (job.claimToken != claimToken) {
                throw PfsCoreException(
                    PfsError(ErrorCode.REV_CONFLICT, "Stale claim token for job $jobId.", false, "Re-claim job.")
                )
            }
            val opId = receipt.opId
            receipts[opId]?.let { rec ->
                // Upload completion only yields PENDING_PUBLISH (local_acceptance), NEVER COMMITTED_REMOTE (M03).
                if (receipt.receiptKind == ReceiptKind.LOCAL_ACCEPTANCE) {
                    receipts[opId] = rec.copy(
                        localAcceptance = receipt,
                        uploadStage = UploadStage.UPLOADED_PENDING_PUBLISH,
                    )
                } else {
                    receipts[opId] = rec.copy(terminal = receipt)
                }
            }
            val nextJobState = if (receipt.receiptKind == ReceiptKind.TERMINAL && receipt.status.isTerminal) {
                JobState.DONE
            } else {
                // Upload finished; waiting on publisher terminal receipt keeps visibility in receipts.
                JobState.DONE
            }
            val updated = job.copy(
                state = nextJobState,
                claimToken = null,
                pauseReason = null,
                updatedAtMs = clockMs(),
            )
            jobs[jobId] = updated
            updated
        }

    override fun resumeJob(jobId: String): JobRecord = synchronized(lock) {
        val job = jobs[jobId] ?: throw PfsCoreException(
            PfsError(ErrorCode.NOT_FOUND, "Job not found: $jobId", false, "Refresh queue.")
        )
        val updated = job.copy(
            state = JobState.QUEUED,
            pauseReason = null,
            lastError = null,
            updatedAtMs = clockMs(),
        )
        jobs[jobId] = updated
        updated
    }

    override fun resumeJobsForSource(sourceId: String): List<JobRecord> = synchronized(lock) {
        val resumed = mutableListOf<JobRecord>()
        for ((jid, job) in jobs.toMap()) {
            if (job.sourceId == sourceId && job.state == JobState.PAUSED && job.pauseReason == JobPauseReason.PERMISSION_REQUIRED) {
                val updated = job.copy(
                    state = JobState.QUEUED,
                    pauseReason = null,
                    lastError = null,
                    updatedAtMs = clockMs(),
                )
                jobs[jid] = updated
                resumed += updated
            }
        }
        resumed
    }

    override fun cancelJob(jobId: String): JobRecord = synchronized(lock) {
        val job = jobs[jobId] ?: throw PfsCoreException(
            PfsError(ErrorCode.NOT_FOUND, "Job not found: $jobId", false, "Refresh queue.")
        )
        val updated = job.copy(state = JobState.CANCELLED, claimToken = null, updatedAtMs = clockMs())
        jobs[jobId] = updated
        updated
    }

    override fun listJobs(states: Set<JobState>?): List<JobRecord> = synchronized(lock) {
        jobs.values.filter { states == null || it.state in states }.sortedByDescending { it.updatedAtMs }
    }

    // Helper hooks used by UI demo and tests to simulate publisher/backup transitions cleanly.
    fun simulateBackupVerification(opId: String, backupFailureDomain: String, restoreDrillPassed: Boolean) =
        synchronized(lock) {
            val rec = receipts[opId] ?: return@synchronized
            receipts[opId] = rec.copy(
                verificationLevel = VerificationLevel.DECRYPT_PLAINTEXT,
                primaryFailureDomain = rec.primaryFailureDomain ?: "cloud-account-a",
                independentBackupCovered = backupFailureDomain != (rec.primaryFailureDomain ?: "cloud-account-a"),
                backupFailureDomain = backupFailureDomain,
                restoreDrillPassed = restoreDrillPassed,
            )
        }

    fun getAsset(assetId: String): AssetSummary? = synchronized(lock) { assets[assetId] }

    fun getSourceGrant(sourceId: String): SourceGrant? = synchronized(lock) { grants[sourceId] }

    fun listSourceGrants(): List<SourceGrant> = synchronized(lock) { grants.values.toList() }
}
