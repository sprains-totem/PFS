package dev.pfs.mobile.sources

import dev.pfs.mobile.core.MediaAccessLevel
import dev.pfs.mobile.core.ObservationStatus
import dev.pfs.mobile.core.PfsCoreBridge
import dev.pfs.mobile.core.SourceGrant
import dev.pfs.mobile.core.SourceKind
import dev.pfs.mobile.core.SourceObservation
import dev.pfs.mobile.core.SourceSyncResult

/**
 * Pure read-only source grant tracker enforcing TDD v2.5 M01 invariants:
 * - Partial media access (`READ_MEDIA_VISUAL_USER_SELECTED`) or revoked SAF URI permissions
 *   MUST mark ungranted items as [ObservationStatus.HIDDEN_UNGRANTED] or
 *   [ObservationStatus.PAUSED_PERMISSION_REQUIRED] — NEVER deleted.
 * - Overlapping observations across MediaStore/SAF reuse the same `(originId, incarnation)` identity.
 * - No write/delete operations are ever dispatched to source directories.
 */
class SourceGrantTracker(
    private val core: PfsCoreBridge,
    private val clockMs: () -> Long = { System.currentTimeMillis() },
) {
    private val activeGrants = linkedMapOf<String, SourceGrant>()

    fun recordGrant(
        sourceId: String,
        kind: SourceKind,
        displayName: String,
        treeUriOrBucket: String,
        accessLevel: MediaAccessLevel,
        grantedOriginIds: Set<String> = emptySet(),
    ): SourceGrant {
        val prev = activeGrants[sourceId]
        val updated = SourceGrant(
            sourceId = sourceId,
            kind = kind,
            displayName = displayName,
            treeUriOrBucket = treeUriOrBucket,
            accessLevel = accessLevel,
            grantedOriginIds = grantedOriginIds,
            isReadOnly = true, // strictly enforced in mobile v1
            scanRev = (prev?.scanRev ?: 0L) + 1L,
            lastVerifiedAtMs = clockMs(),
        )
        activeGrants[sourceId] = updated
        return updated
    }

    fun getGrant(sourceId: String): SourceGrant? = activeGrants[sourceId]

    fun hasActiveReadPermission(sourceId: String, originId: String? = null): Boolean {
        val grant = activeGrants[sourceId] ?: return false
        return when (grant.accessLevel) {
            MediaAccessLevel.FULL -> true
            MediaAccessLevel.PARTIAL -> originId != null && originId in grant.grantedOriginIds
            MediaAccessLevel.DENIED, MediaAccessLevel.REVOKED -> false
        }
    }

    /**
     * Reports a read-only observation batch to Core.
     * Guarantees [SourceSyncResult.deletedCount] == 0 for partial/revoked grants (M01).
     */
    fun ingestBatch(grant: SourceGrant, batch: List<SourceObservation>): SourceSyncResult {
        val readOnlyGrant = grant.copy(isReadOnly = true)
        activeGrants[readOnlyGrant.sourceId] = readOnlyGrant
        return core.syncSourceObservation(readOnlyGrant, batch)
    }

    /**
     * Marks a source grant as revoked (e.g., user revoked SAF tree permission in system settings
     * or `SecurityException` was thrown during read). Pauses dependent Core jobs without deleting items.
     */
    fun markRevoked(sourceId: String, reason: String = "System permission revoked"): SourceSyncResult {
        val existing = activeGrants[sourceId] ?: SourceGrant(
            sourceId = sourceId,
            kind = SourceKind.SAF_TREE,
            displayName = sourceId,
            treeUriOrBucket = "",
            accessLevel = MediaAccessLevel.REVOKED,
            isReadOnly = true,
            scanRev = 1L,
            lastVerifiedAtMs = clockMs(),
        )
        val revoked = existing.copy(
            accessLevel = MediaAccessLevel.REVOKED,
            grantedOriginIds = emptySet(),
            isReadOnly = true,
            scanRev = existing.scanRev + 1L,
            lastVerifiedAtMs = clockMs(),
        )
        activeGrants[sourceId] = revoked
        val result = core.syncSourceObservation(revoked, emptyList())
        return result.copy(warnings = result.warnings + reason)
    }

    /**
     * Re-authorizes a previously revoked/partial source and resumes jobs paused for PERMISSION_REQUIRED.
     */
    fun reauthorize(
        sourceId: String,
        newAccessLevel: MediaAccessLevel,
        grantedOriginIds: Set<String> = emptySet(),
    ): SourceGrant {
        val existing = activeGrants[sourceId]
            ?: error("Cannot reauthorize unknown source: $sourceId")
        val updated = existing.copy(
            accessLevel = newAccessLevel,
            grantedOriginIds = grantedOriginIds,
            isReadOnly = true,
            scanRev = existing.scanRev + 1L,
            lastVerifiedAtMs = clockMs(),
        )
        activeGrants[sourceId] = updated
        if (newAccessLevel == MediaAccessLevel.FULL || newAccessLevel == MediaAccessLevel.PARTIAL) {
            val tracked = core.listTrackedObservations(sourceId)
            core.syncSourceObservation(updated, tracked)
            core.resumeJobsForSource(sourceId)
        }
        return updated
    }
}
