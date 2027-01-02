package dev.pfs.mobile.sources

import android.Manifest
import android.content.ContentUris
import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.provider.MediaStore
import androidx.core.content.ContextCompat
import dev.pfs.mobile.core.CancelToken
import dev.pfs.mobile.core.MediaAccessLevel
import dev.pfs.mobile.core.ObservationStatus
import dev.pfs.mobile.core.SourceKind
import dev.pfs.mobile.core.SourceObservation
import java.io.InputStream

/**
 * Read-only MediaStore source adapter (TDD v2.5 §11.2, M01).
 *
 * - Aware of Android 14 (API 34+) partial photo/video access (`READ_MEDIA_VISUAL_USER_SELECTED`).
 * - Never writes, renames, moves, or deletes any item in MediaStore.
 * - Never infers deletion for items absent under partial or revoked access.
 */
class MediaStoreSourceAdapter(
    private val context: Context,
    private val sourceId: String = "src-mediastore",
) {
    /**
     * Evaluates current scoped media permission level without requesting `MANAGE_EXTERNAL_STORAGE`.
     */
    fun checkAccessLevel(): MediaAccessLevel {
        return when {
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE -> {
                val hasImages = hasPermission(Manifest.permission.READ_MEDIA_IMAGES)
                val hasVideos = hasPermission(Manifest.permission.READ_MEDIA_VIDEO)
                val hasSelected = hasPermission(Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED)
                when {
                    hasImages && hasVideos -> MediaAccessLevel.FULL
                    hasImages || hasVideos || hasSelected -> MediaAccessLevel.PARTIAL
                    else -> MediaAccessLevel.DENIED
                }
            }
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU -> {
                val hasImages = hasPermission(Manifest.permission.READ_MEDIA_IMAGES)
                val hasVideos = hasPermission(Manifest.permission.READ_MEDIA_VIDEO)
                when {
                    hasImages && hasVideos -> MediaAccessLevel.FULL
                    hasImages || hasVideos -> MediaAccessLevel.PARTIAL
                    else -> MediaAccessLevel.DENIED
                }
            }
            else -> {
                if (hasPermission(Manifest.permission.READ_EXTERNAL_STORAGE)) {
                    MediaAccessLevel.FULL
                } else {
                    MediaAccessLevel.DENIED
                }
            }
        }
    }

    /**
     * Queries MediaStore read-only for images and videos visible under current system grant.
     * Supports cancellation propagation and pagination via [limit].
     */
    fun scanVisibleMedia(
        scanRev: Long,
        limit: Int = 200,
        cancelToken: CancelToken = CancelToken(),
    ): MediaStoreScanBatch {
        val accessLevel = checkAccessLevel()
        if (accessLevel == MediaAccessLevel.DENIED) {
            return MediaStoreScanBatch(
                accessLevel = accessLevel,
                observations = emptyList(),
                grantedOriginIds = emptySet(),
                isCompleteWithinGrant = false,
                warnings = listOf("未授予相册读取权限；不会把已有索引项视为删除。"),
            )
        }

        val observations = mutableListOf<SourceObservation>()
        val grantedIds = linkedSetOf<String>()
        val warnings = mutableListOf<String>()

        val hasMoreImages = queryCollection(
            collectionUri = MediaStore.Images.Media.EXTERNAL_CONTENT_URI,
            kind = "photo",
            scanRev = scanRev,
            remaining = limit,
            cancelToken = cancelToken,
            out = observations,
            grantedIds = grantedIds,
            warnings = warnings,
        )
        var hasMoreVideos = false
        if (!cancelToken.isCancelled && observations.size < limit) {
            hasMoreVideos = queryCollection(
                collectionUri = MediaStore.Video.Media.EXTERNAL_CONTENT_URI,
                kind = "video",
                scanRev = scanRev,
                remaining = limit - observations.size,
                cancelToken = cancelToken,
                out = observations,
                grantedIds = grantedIds,
                warnings = warnings,
            )
        } else if (observations.size >= limit) {
            hasMoreVideos = true
        }

        if (accessLevel == MediaAccessLevel.PARTIAL) {
            warnings += "当前为系统部分媒体授权：未选中的照片/视频将被隐藏，不会被标记为删除。"
        }
        val truncated = hasMoreImages || hasMoreVideos
        if (truncated) {
            warnings += "本次扫描达到分页上限 ($limit)，授权范围内仍有未扫描项。"
        }

        return MediaStoreScanBatch(
            accessLevel = accessLevel,
            observations = observations,
            grantedOriginIds = grantedIds,
            isCompleteWithinGrant = !cancelToken.isCancelled && !truncated,
            warnings = warnings,
        )
    }

    /** Strictly read-only stream opener; callers must close the returned stream. */
    fun openReadOnlyStream(contentUri: Uri): InputStream? =
        context.contentResolver.openInputStream(contentUri)

    private fun queryCollection(
        collectionUri: Uri,
        kind: String,
        scanRev: Long,
        remaining: Int,
        cancelToken: CancelToken,
        out: MutableList<SourceObservation>,
        grantedIds: MutableSet<String>,
        warnings: MutableList<String>,
    ): Boolean {
        val projection = arrayOf(
            MediaStore.MediaColumns._ID,
            MediaStore.MediaColumns.DISPLAY_NAME,
            MediaStore.MediaColumns.MIME_TYPE,
            MediaStore.MediaColumns.SIZE,
            MediaStore.MediaColumns.DATE_MODIFIED,
        )
        val sortOrder = "${MediaStore.MediaColumns.DATE_MODIFIED} DESC"
        var hasMore = false
        try {
            context.contentResolver.query(collectionUri, projection, null, null, sortOrder)?.use { cursor ->
                val idCol = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns._ID)
                val nameCol = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.DISPLAY_NAME)
                val mimeCol = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.MIME_TYPE)
                val sizeCol = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.SIZE)
                val modCol = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.DATE_MODIFIED)

                var count = 0
                while (cursor.moveToNext()) {
                    if (cancelToken.isCancelled) return false
                    if (count >= remaining) {
                        hasMore = true
                        break
                    }
                    val mediaId = cursor.getLong(idCol)
                    val originId = "ms-$kind-$mediaId"
                    val name = cursor.getString(nameCol) ?: "unknown_$mediaId"
                    val mime = cursor.getString(mimeCol) ?: "application/octet-stream"
                    val size = cursor.getLong(sizeCol).coerceAtLeast(0L)
                    val mtimeMs = cursor.getLong(modCol).coerceAtLeast(0L) * 1000L
                    val itemUri = ContentUris.withAppendedId(collectionUri, mediaId)

                    grantedIds += originId
                    out += SourceObservation(
                        sourceId = sourceId,
                        originId = originId,
                        incarnation = "ms-v1",
                        name = name,
                        mimeType = mime,
                        kind = kind,
                        sizeBytes = size,
                        mtimeMs = mtimeMs,
                        contentUri = itemUri.toString(),
                        status = ObservationStatus.VISIBLE,
                        observedScanRev = scanRev,
                    )
                    count++
                }
            }
        } catch (se: SecurityException) {
            warnings += "MediaStore 查询权限不足: ${se.javaClass.simpleName}"
            hasMore = true
        }
        return hasMore
    }

    private fun hasPermission(permission: String): Boolean =
        ContextCompat.checkSelfPermission(context, permission) == PackageManager.PERMISSION_GRANTED
}

data class MediaStoreScanBatch(
    val accessLevel: MediaAccessLevel,
    val observations: List<SourceObservation>,
    val grantedOriginIds: Set<String>,
    val isCompleteWithinGrant: Boolean,
    val warnings: List<String>,
) {
    val sourceKind: SourceKind = SourceKind.MEDIA_STORE
}
