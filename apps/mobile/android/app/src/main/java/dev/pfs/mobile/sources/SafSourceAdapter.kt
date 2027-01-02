package dev.pfs.mobile.sources

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import androidx.documentfile.provider.DocumentFile
import dev.pfs.mobile.core.CancelToken
import dev.pfs.mobile.core.MediaAccessLevel
import dev.pfs.mobile.core.ObservationStatus
import dev.pfs.mobile.core.SourceObservation
import java.io.InputStream
import java.security.MessageDigest

/**
 * Read-only Storage Access Framework (SAF) tree adapter (TDD v2.5 §11.2, §11.6, M01).
 *
 * Important boundary notes:
 * - SAF document IDs are NOT filesystem inodes; hardlink enumeration/rewrite is not supported.
 * - Strictly read-only: NEVER calls `createFile`, `createDirectory`, `renameTo`, or `delete`.
 * - Revoked persisted URI permissions return [SafScanResult.PermissionRevoked] so Core pauses
 *   dependent tasks without treating existing items as deleted.
 */
class SafSourceAdapter(
    private val context: Context,
) {
    /**
     * Persists read-only access for a user-picked SAF tree URI (never requests write flags).
     */
    fun takeReadOnlyPersistablePermission(treeUri: Uri) {
        val readFlags = Intent.FLAG_GRANT_READ_URI_PERMISSION
        context.contentResolver.takePersistableUriPermission(treeUri, readFlags)
    }

    fun hasPersistedReadPermission(treeUri: Uri): Boolean {
        return context.contentResolver.persistedUriPermissions.any { perm ->
            perm.uri == treeUri && perm.isReadPermission
        }
    }

    fun scanTreeReadOnly(
        sourceId: String,
        treeUri: Uri,
        scanRev: Long,
        maxItems: Int = 500,
        cancelToken: CancelToken = CancelToken(),
    ): SafScanResult {
        if (!hasPersistedReadPermission(treeUri)) {
            return SafScanResult.PermissionRevoked(
                sourceId = sourceId,
                treeUri = treeUri.toString(),
                reason = "SAF 持久化读取授权已失效或被系统撤销；已暂停相关任务，未删除任何索引项。",
            )
        }

        val root = DocumentFile.fromTreeUri(context, treeUri)
            ?: return SafScanResult.PermissionRevoked(
                sourceId = sourceId,
                treeUri = treeUri.toString(),
                reason = "无法打开所选 SAF 目录根。",
            )

        val observations = mutableListOf<SourceObservation>()
        val grantedIds = linkedSetOf<String>()
        val warnings = mutableListOf<String>()
        val visitedUris = mutableSetOf<String>()

        return try {
            walkReadOnly(
                sourceId = sourceId,
                dir = root,
                scanRev = scanRev,
                maxItems = maxItems,
                cancelToken = cancelToken,
                visitedUris = visitedUris,
                out = observations,
                grantedIds = grantedIds,
                warnings = warnings,
            )
            SafScanResult.Success(
                accessLevel = MediaAccessLevel.FULL,
                observations = observations,
                grantedOriginIds = grantedIds,
                isCompleteWithinGrant = !cancelToken.isCancelled && observations.size < maxItems,
                warnings = warnings,
            )
        } catch (_: SecurityException) {
            SafScanResult.PermissionRevoked(
                sourceId = sourceId,
                treeUri = treeUri.toString(),
                reason = "读取 SAF 目录时收到 SecurityException；任务将暂停并等待重新授权。",
            )
        }
    }

    /** Strictly read-only stream opener; callers must close the returned stream. */
    fun openReadOnlyStream(documentUri: Uri): InputStream? =
        context.contentResolver.openInputStream(documentUri)

    private fun walkReadOnly(
        sourceId: String,
        dir: DocumentFile,
        scanRev: Long,
        maxItems: Int,
        cancelToken: CancelToken,
        visitedUris: MutableSet<String>,
        out: MutableList<SourceObservation>,
        grantedIds: MutableSet<String>,
        warnings: MutableList<String>,
    ) {
        if (cancelToken.isCancelled || out.size >= maxItems) return
        val dirKey = dir.uri.toString()
        if (!visitedUris.add(dirKey)) return // cycle guard

        val children = try {
            dir.listFiles()
        } catch (_: SecurityException) {
            throw SecurityException("SAF read permission revoked during directory traversal")
        }

        for (child in children) {
            if (cancelToken.isCancelled || out.size >= maxItems) return
            if (child.isDirectory) {
                walkReadOnly(sourceId, child, scanRev, maxItems, cancelToken, visitedUris, out, grantedIds, warnings)
            } else if (child.isFile) {
                val uriStr = child.uri.toString()
                val originId = stableSafOriginId(child.uri, uriStr)
                val mime = child.type ?: "application/octet-stream"
                val kind = when {
                    mime.startsWith("image/") -> "photo"
                    mime.startsWith("video/") -> "video"
                    else -> "document"
                }
                grantedIds += originId
                out += SourceObservation(
                    sourceId = sourceId,
                    originId = originId,
                    incarnation = "saf-v1",
                    name = child.name ?: "unnamed",
                    mimeType = mime,
                    kind = kind,
                    sizeBytes = child.length().coerceAtLeast(0L),
                    mtimeMs = child.lastModified().coerceAtLeast(0L),
                    contentUri = uriStr,
                    status = ObservationStatus.VISIBLE,
                    observedScanRev = scanRev,
                )
            }
        }
    }
}

sealed interface SafScanResult {
    data class Success(
        val accessLevel: MediaAccessLevel,
        val observations: List<SourceObservation>,
        val grantedOriginIds: Set<String>,
        val isCompleteWithinGrant: Boolean,
        val warnings: List<String>,
    ) : SafScanResult

    data class PermissionRevoked(
        val sourceId: String,
        val treeUri: String,
        val reason: String,
    ) : SafScanResult
}

internal fun stableSafOriginId(uri: Uri, uriString: String): String {
    val docId = try {
        DocumentsContract.getDocumentId(uri)
    } catch (_: IllegalArgumentException) {
        null
    }
    val material = if (!docId.isNullOrBlank()) "${uri.authority}:$docId" else uriString
    val digest = MessageDigest.getInstance("SHA-256").digest(material.toByteArray(Charsets.UTF_8))
    val hex128 = digest.take(16).joinToString("") { "%02x".format(it) }
    return "saf-$hex128"
}
