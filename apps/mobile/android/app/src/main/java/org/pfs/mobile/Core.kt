package org.pfs.mobile

internal object Core {
    init { System.loadLibrary("pfs_android") }
    @JvmStatic external fun describe(): String
    @JvmStatic external fun create(): Long
    @JvmStatic external fun append(
        handle: Long, uri: String, name: String, mime: String, size: Long, directory: Boolean
    )
    @JvmStatic external fun page(handle: Long, search: String, kind: String, offset: Int, limit: Int): String
    @JvmStatic external fun close(handle: Long)
}
