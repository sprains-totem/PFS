package dev.pfs.mobile.core

import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.encodeToJsonElement
import kotlinx.serialization.json.put

/**
 * C ABI / UniFFI JNI symbol declaration matching `sdk/bindings/`.
 *
 * When `sdk/bindings/` builds `libpfs_sdk_ffi.so` for Android ABIs (`arm64-v8a`, `x86_64`),
 * UniFFI-generated bindings or the thin JSON-over-C-ABI shim connect here without altering
 * any domain contract in [PfsCoreBridge].
 */
object UniFFiNativeSymbols {
    const val LIBRARY_NAME = "pfs_sdk_ffi"
    const val EXPECTED_SDK_API = 1

    @Volatile
    var isNativeLoaded: Boolean = false
        private set

    fun tryLoadLibrary(): Boolean {
        if (isNativeLoaded) return true
        return try {
            System.loadLibrary(LIBRARY_NAME)
            isNativeLoaded = true
            true
        } catch (_: UnsatisfiedLinkError) {
            isNativeLoaded = false
            false
        }
    }

    /**
     * JNI entrypoints exported by `sdk/pfs-sdk-jni` (`libpfs_sdk_ffi.so`).
     * Return JSON envelope `{"ok": <payload>}` or `{"error": <PfsError>}` with JVM-managed String ownership.
     * (When switching to a raw C ABI / JNA bridge, release native allocations using `pfs_ffi_free_string`.)
     */
    @JvmStatic
    external fun pfsSdkInit(dbPath: String, spaceId: String, deviceId: String): String

    @JvmStatic
    external fun pfsSdkClose(): String

    @JvmStatic
    external fun pfsFfiInvoke(methodName: String, requestJson: String): String
}

/**
 * Scaffold adapter forwarding [PfsCoreBridge] calls to `libpfs_sdk_ffi.so` via UniFFI / C ABI.
 *
 * Fails loudly with [ErrorCode.FEATURE_DISABLED] if the native binary is not yet bundled in the APK,
 * and throws [PfsCoreException] whenever the Core envelope returns a structured [PfsError].
 */
class UniFFiPfsCoreBridge(
    private val json: Json = Json { ignoreUnknownKeys = true; encodeDefaults = true },
) : PfsCoreBridge {

    private fun ensureLoaded() {
        if (!UniFFiNativeSymbols.isNativeLoaded && !UniFFiNativeSymbols.tryLoadLibrary()) {
            throw PfsCoreException(
                PfsError(
                    code = ErrorCode.FEATURE_DISABLED,
                    message = "Native library lib${UniFFiNativeSymbols.LIBRARY_NAME}.so is not bundled yet.",
                    retryable = false,
                    nextStep = "Build sdk/bindings for Android ABI or use InMemoryPfsCoreBridge for M0 preview.",
                )
            )
        }
    }

    private inline fun <reified T> call(method: String, payloadJson: String = "{}"): T {
        ensureLoaded()
        val responseJson = UniFFiNativeSymbols.pfsFfiInvoke(method, payloadJson)
        val obj = json.parseToJsonElement(responseJson) as? kotlinx.serialization.json.JsonObject
            ?: throw PfsCoreException(
                PfsError(ErrorCode.INTERNAL_ERROR, "Malformed FFI response envelope for $method.", false, "Check sdk/bindings version.")
            )
        obj["error"]?.let { errElem ->
            val err = json.decodeFromJsonElement(PfsError.serializer(), errElem)
            throw PfsCoreException(err)
        }
        val okElem = obj["ok"] ?: throw PfsCoreException(
            PfsError(ErrorCode.INTERNAL_ERROR, "Missing 'ok' or 'error' field in FFI envelope for $method.", false, "Check sdk/bindings version.")
        )
        return json.decodeFromJsonElement(kotlinx.serialization.serializer<T>(), okElem)
    }

    override fun describe(): VersionsAndFeatures = call("sdk.describe")

    override fun listStoragePlugins(): List<PluginDescriptor> = call("storage.list_plugins")

    override fun listStorageInstances(): List<StorageInstanceState> = call("storage.list_instances")

    override fun probeStorage(instanceId: String, allowWriteTest: Boolean): CapabilityReport =
        call(
            "storage.probe",
            buildJsonObject {
                put("instance_id", instanceId)
                put("allow_write_test", allowWriteTest)
            }.toString(),
        )

    override fun attachSource(grant: SourceGrant, options: ScanOptions): JobRecord =
        call(
            "catalog.attach_source",
            buildJsonObject {
                put("grant", json.encodeToJsonElement(grant))
                put("options", json.encodeToJsonElement(options))
            }.toString(),
        )

    override fun syncSourceObservation(
        grant: SourceGrant,
        observations: List<SourceObservation>,
    ): SourceSyncResult = call(
        "catalog.sync_source_observation",
        buildJsonObject {
            put("grant", json.encodeToJsonElement(grant))
            put("observations", json.encodeToJsonElement(observations))
        }.toString(),
    )

    override fun listTrackedObservations(sourceId: String?): List<SourceObservation> =
        call(
            "catalog.list_tracked_observations",
            buildJsonObject {
                if (sourceId != null) put("source_id", sourceId) else put("source_id", JsonNull)
            }.toString(),
        )

    override fun listChildren(nodeId: String, cursor: String?, pageSize: Int): Page<NodeItem> =
        call(
            "catalog.list_children",
            buildJsonObject {
                put("node_id", nodeId)
                if (cursor != null) put("cursor", cursor) else put("cursor", JsonNull)
                put("page_size", pageSize)
            }.toString(),
        )

    override fun query(rule: QueryRule, anchor: QueryAnchor?, cursor: String?): Page<AssetSummary> =
        call(
            "catalog.query",
            buildJsonObject {
                put("rule", json.encodeToJsonElement(rule))
                if (anchor != null) put("anchor", json.encodeToJsonElement(anchor)) else put("anchor", JsonNull)
                if (cursor != null) put("cursor", cursor) else put("cursor", JsonNull)
            }.toString(),
        )

    override fun facets(rule: QueryRule, dimension: String, cursor: String?): Page<Bucket> =
        call(
            "catalog.facets",
            buildJsonObject {
                put("rule", json.encodeToJsonElement(rule))
                put("dimension", dimension)
                if (cursor != null) put("cursor", cursor) else put("cursor", JsonNull)
            }.toString(),
        )

    override fun explain(viewId: String?, assetId: String, anchor: QueryAnchor): ExplainResult =
        call(
            "catalog.explain",
            buildJsonObject {
                if (viewId != null) put("view_id", viewId) else put("view_id", JsonNull)
                put("asset_id", assetId)
                put("anchor", json.encodeToJsonElement(anchor))
            }.toString(),
        )

    override fun locations(assetId: String): OriginsAndProtection =
        call("catalog.locations", buildJsonObject { put("asset_id", assetId) }.toString())

    override fun previewCommand(command: OperationCommand): CommandPlan =
        call("commands.preview", json.encodeToString(command))

    override fun commitCommand(planId: String, opId: String): OperationReceipt =
        call(
            "commands.commit",
            buildJsonObject {
                put("plan_id", planId)
                put("op_id", opId)
            }.toString(),
        )

    override fun getOperationReceipt(opId: String): OperationReceiptRecord? =
        call("commands.get_receipt", buildJsonObject { put("op_id", opId) }.toString())

    override fun listReceipts(spaceId: String?): List<OperationReceiptRecord> =
        call(
            "commands.list_receipts",
            buildJsonObject {
                if (spaceId != null) put("space_id", spaceId) else put("space_id", JsonNull)
            }.toString(),
        )

    override fun applyPublisherTerminalReceipt(receipt: OperationReceipt): OperationReceiptRecord =
        call("commands.apply_terminal_receipt", json.encodeToString(receipt))

    override fun reconcileOperationAfterRestart(opId: String): OperationReceiptRecord? =
        call("commands.reconcile_after_restart", buildJsonObject { put("op_id", opId) }.toString())

    override fun openContent(assetId: String, revId: String?, purpose: ReadPurpose): ReadHandle =
        call(
            "content.open",
            buildJsonObject {
                put("asset_id", assetId)
                if (revId != null) put("rev_id", revId) else put("rev_id", JsonNull)
                put("purpose", purpose.name.lowercase())
            }.toString(),
        )

    override fun readAt(
        handle: ReadHandle,
        offset: Long,
        length: Int,
        allowFullDownload: Boolean,
        cancelToken: CancelToken,
    ): RangeReadResponse {
        if (cancelToken.isCancelled) {
            throw PfsCoreException(
                PfsError(ErrorCode.RETRY_LATER, "Read cancelled by caller.", true, "Retry read when ready.")
            )
        }
        return call(
            "content.read_at",
            buildJsonObject {
                put("handle_id", handle.handleId)
                put("offset", offset)
                put("length", length)
                put("allow_full_download", allowFullDownload)
            }.toString(),
        )
    }

    override fun closeHandle(handle: ReadHandle) {
        if (UniFFiNativeSymbols.isNativeLoaded) {
            UniFFiNativeSymbols.pfsFfiInvoke(
                "content.close",
                buildJsonObject { put("handle_id", handle.handleId) }.toString(),
            )
        }
    }

    override fun evictCache(targetId: String?): EvictResult =
        call(
            "cache.evict",
            buildJsonObject {
                if (targetId != null) put("target_id", targetId) else put("target_id", JsonNull)
            }.toString(),
        )

    override fun enqueueCollectJob(request: CollectJobRequest): JobRecord =
        call("jobs.enqueue_collect", json.encodeToString(request))

    override fun claimNextRunnableJob(workerTag: String, allowedKinds: Set<JobKind>): JobRecord? =
        call(
            "jobs.claim_next",
            buildJsonObject {
                put("worker_tag", workerTag)
                put("allowed_kinds", json.encodeToJsonElement(allowedKinds))
            }.toString(),
        )

    override fun advanceJobCheckpoint(jobId: String, claimToken: String, checkpoint: JobCheckpoint): JobRecord =
        call(
            "jobs.advance_checkpoint",
            buildJsonObject {
                put("job_id", jobId)
                put("claim_token", claimToken)
                put("checkpoint", json.encodeToJsonElement(checkpoint))
            }.toString(),
        )

    override fun pauseJob(jobId: String, reason: JobPauseReason, error: PfsError?): JobRecord =
        call(
            "jobs.pause",
            buildJsonObject {
                put("job_id", jobId)
                put("reason", reason.name.lowercase())
                if (error != null) put("error", json.encodeToJsonElement(error)) else put("error", JsonNull)
            }.toString(),
        )

    override fun markJobNeedsReview(jobId: String, error: PfsError): JobRecord =
        call(
            "jobs.needs_review",
            buildJsonObject {
                put("job_id", jobId)
                put("error", json.encodeToJsonElement(error))
            }.toString(),
        )

    override fun completeJob(jobId: String, claimToken: String, receipt: OperationReceipt): JobRecord =
        call(
            "jobs.complete",
            buildJsonObject {
                put("job_id", jobId)
                put("claim_token", claimToken)
                put("receipt", json.encodeToJsonElement(receipt))
            }.toString(),
        )

    override fun resumeJob(jobId: String): JobRecord =
        call("jobs.resume", buildJsonObject { put("job_id", jobId) }.toString())

    override fun resumeJobsForSource(sourceId: String): List<JobRecord> =
        call("jobs.resume_for_source", buildJsonObject { put("source_id", sourceId) }.toString())

    override fun cancelJob(jobId: String): JobRecord =
        call("jobs.cancel", buildJsonObject { put("job_id", jobId) }.toString())

    override fun listJobs(states: Set<JobState>?): List<JobRecord> =
        call(
            "jobs.list",
            buildJsonObject {
                if (states != null) put("states", json.encodeToJsonElement(states)) else put("states", JsonNull)
            }.toString(),
        )
}
