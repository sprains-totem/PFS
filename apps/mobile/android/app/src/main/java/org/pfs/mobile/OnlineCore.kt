package org.pfs.mobile

internal object OnlineCore {
    init { System.loadLibrary("pfs_android") }
    @JvmStatic external fun pin(bytes: ByteArray, code: String): String
    @JvmStatic external fun open(bytes: ByteArray, code: String, header: ByteArray, manifest: ByteArray, key: ByteArray): Long
    @JvmStatic external fun summary(handle: Long): String
    @JvmStatic external fun page(handle: Long, search: String, kind: String, offset: Int, limit: Int): String
    @JvmStatic external fun descriptor(handle: Long, asset: String): String
    @JvmStatic external fun offlineDescriptor(handle: Long, asset: String): ByteArray
    @JvmStatic external fun read(handle: Long, asset: String, offset: Long, len: Int, source: CipherRange): ByteArray
    @JvmStatic external fun readWhole(handle: Long, asset: String, offset: Long, len: Int, limit: Long, whole: ByteArray): ByteArray
    @JvmStatic external fun close(handle: Long)
}

internal fun interface CipherRange {
    // Called by JNI for the exact ciphertext spans required by the core.
    fun range(off: Long, len: Int): ByteArray
}
