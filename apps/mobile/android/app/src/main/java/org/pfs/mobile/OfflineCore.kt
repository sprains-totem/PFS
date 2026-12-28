package org.pfs.mobile

import android.os.CancellationSignal

internal object OfflineCore {
    init { System.loadLibrary("pfs_android") }
    @JvmStatic external fun maxBundleBytes(): Long
    @JvmStatic external fun verify(path: String, code: String, signal: CancellationSignal)
    @JvmStatic external fun open(path: String, code: String, key: ByteArray): Long
    @JvmStatic external fun summary(handle: Long): String
    @JvmStatic external fun page(handle: Long, search: String, kind: String, offset: Int, limit: Int): String
    @JvmStatic external fun read(handle: Long, asset: String, offset: Long, count: Int): ByteArray
    @JvmStatic external fun close(handle: Long)
}
