package org.pfs.mobile

import android.Manifest
import android.content.ContentResolver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.database.Cursor
import android.net.Uri
import android.os.Build
import android.os.CancellationSignal
import android.provider.DocumentsContract as Documents
import android.provider.DocumentsContract.Document as Doc
import android.provider.MediaStore

internal sealed interface Scope {
    data class Tree(val root: Uri, val folder: Uri, val title: String) : Scope
    data object Media : Scope
}
internal enum class MediaAccess { NONE, PARTIAL, FULL }
internal data class GrantSnapshot(val images: Boolean, val videos: Boolean, val selected: Boolean) {
    val access: MediaAccess get() = when {
        images && videos -> MediaAccess.FULL
        images || videos || selected -> MediaAccess.PARTIAL
        else -> MediaAccess.NONE
    }
}

internal class AuthorizedSources(private val context: Context) {
    private val resolver: ContentResolver get() = context.contentResolver
    private fun allowed(permission: String) =
        context.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED
    private fun mediaGrant(): GrantSnapshot = if (Build.VERSION.SDK_INT < 33) {
        val full = allowed(Manifest.permission.READ_EXTERNAL_STORAGE)
        GrantSnapshot(full, full, false)
    } else {
        GrantSnapshot(
            allowed(Manifest.permission.READ_MEDIA_IMAGES),
            allowed(Manifest.permission.READ_MEDIA_VIDEO),
            Build.VERSION.SDK_INT >= 34 && allowed(Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED),
        )
    }

    fun mediaAccess(): MediaAccess = mediaGrant().access
    fun mediaPermissions(): Array<String> = when {
        Build.VERSION.SDK_INT >= 34 -> arrayOf(
            Manifest.permission.READ_MEDIA_IMAGES,
            Manifest.permission.READ_MEDIA_VIDEO,
            Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED,
        )
        Build.VERSION.SDK_INT >= 33 -> arrayOf(Manifest.permission.READ_MEDIA_IMAGES, Manifest.permission.READ_MEDIA_VIDEO)
        else -> arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE)
    }

    fun snapshot(scope: Scope): GrantSnapshot? = when (scope) {
        is Scope.Tree -> if (resolver.persistedUriPermissions.any { it.uri == scope.root && it.isReadPermission })
            TREE_READ else null
        Scope.Media -> mediaGrant().takeUnless { it.access == MediaAccess.NONE }
    }

    fun remember(uri: Uri): Scope.Tree {
        require(uri.scheme == ContentResolver.SCHEME_CONTENT && Documents.isTreeUri(uri))
        val folder = Documents.buildDocumentUriUsingTree(uri, Documents.getTreeDocumentId(uri))
        resolver.takePersistableUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        return Scope.Tree(uri, folder, "已授权文件夹")
    }

    fun restore(uri: Uri): Scope.Tree {
        require(uri.scheme == ContentResolver.SCHEME_CONTENT && Documents.isTreeUri(uri))
        val folder = Documents.buildDocumentUriUsingTree(uri, Documents.getTreeDocumentId(uri))
        return Scope.Tree(uri, folder, "已授权文件夹")
    }

    fun forget(uri: Uri) {
        if (resolver.persistedUriPermissions.any { it.uri == uri && it.isReadPermission }) {
            resolver.releasePersistableUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
    }

    fun watchUris(scope: Scope): List<Uri> = when (scope) {
        is Scope.Tree -> listOf(
            Documents.buildChildDocumentsUriUsingTree(scope.root, Documents.getDocumentId(scope.folder))
        )
        Scope.Media -> listOf(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, MediaStore.Video.Media.EXTERNAL_CONTENT_URI)
    }

    fun read(scope: Scope, grant: GrantSnapshot, handle: Long, cancel: CancellationSignal) {
        cancel.throwIfCanceled()
        if (snapshot(scope) != grant) error("GRANT_CHANGED")
        when (scope) {
            is Scope.Tree -> tree(scope, handle, cancel)
            Scope.Media -> {
                if (grant.images || grant.selected) media(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, handle, cancel)
                if (grant.videos || grant.selected) media(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, handle, cancel)
            }
        }
        cancel.throwIfCanceled()
        if (snapshot(scope) != grant) error("GRANT_CHANGED")
    }

    private fun rows(uri: Uri, projection: Array<String>, cancel: CancellationSignal, item: (Cursor) -> Unit) {
        val cursor = resolver.query(uri, projection, null, cancel) ?: error("SOURCE_UNAVAILABLE")
        cursor.use {
            if (it.extras.getBoolean(Documents.EXTRA_LOADING, false)) error("SOURCE_LOADING")
            if (it.extras.containsKey(Documents.EXTRA_ERROR)) error("SOURCE_UNAVAILABLE")
            while (true) {
                cancel.throwIfCanceled()
                if (!it.moveToNext()) break
                item(it)
            }
        }
    }

    private fun tree(scope: Scope.Tree, handle: Long, cancel: CancellationSignal) {
        val children = Documents.buildChildDocumentsUriUsingTree(scope.root, Documents.getDocumentId(scope.folder))
        rows(children, arrayOf(Doc.COLUMN_DOCUMENT_ID, Doc.COLUMN_DISPLAY_NAME, Doc.COLUMN_MIME_TYPE, Doc.COLUMN_SIZE), cancel) {
            val rawId = it.getString(0) ?: error("SOURCE_UNAVAILABLE")
            val uri = Documents.buildDocumentUriUsingTree(scope.root, rawId)
            val name = it.getString(1) ?: "未命名"
            val mime = it.getString(2).orEmpty()
            Core.append(handle, uri.toString(), name, mime, if (it.isNull(3)) -1 else it.getLong(3), mime == Doc.MIME_TYPE_DIR)
        }
    }

    private fun media(collection: Uri, handle: Long, cancel: CancellationSignal) {
        rows(collection, arrayOf("_id", MediaStore.MediaColumns.DISPLAY_NAME, MediaStore.MediaColumns.MIME_TYPE, MediaStore.MediaColumns.SIZE), cancel) {
            val uri = android.content.ContentUris.withAppendedId(collection, it.getLong(0))
            Core.append(handle, uri.toString(), it.getString(1) ?: "未命名", it.getString(2).orEmpty(), if (it.isNull(3)) -1 else it.getLong(3), false)
        }
    }

    private companion object {
        val TREE_READ = GrantSnapshot(false, false, false)
    }
}
