package org.pfs.mobile

import android.media.MediaDataSource
import java.io.IOException
import java.io.InputStream

/** A short-lived buffer feeding the platform decoder without staging plaintext. */
internal class OfflineMedia(
    private val handle: Long,
    private val asset: String,
    private val size: Long,
) : MediaDataSource() {
    private var start = -1L
    private var buffer = ByteArray(0)
    private var closed = false

    @Synchronized
    override fun readAt(position: Long, dest: ByteArray, offset: Int, count: Int): Int {
        if (closed) throw IOException("OFFLINE_LOCKED")
        if (position < 0 || offset < 0 || count < 0 || count > dest.size - offset) {
            throw IOException("INVALID_RANGE")
        }
        if (count == 0) return 0
        if (position >= size) return -1
        if (position < start || position >= start + buffer.size) {
            buffer.fill(0)
            start = (position / BLOCK) * BLOCK
            buffer = try {
                OfflineCore.read(handle, asset, start, BUFFER)
            } catch (e: Exception) {
                close()
                throw IOException("INTEGRITY_FAILED", e)
            }
        }
        val inner = (position - start).toInt()
        val available = minOf(count, buffer.size - inner)
        if (available <= 0) throw IOException("INTEGRITY_FAILED")
        buffer.copyInto(dest, offset, inner, inner + available)
        return available
    }

    override fun getSize(): Long = size

    @Synchronized
    override fun close() {
        closed = true
        buffer.fill(0)
        buffer = ByteArray(0)
    }

    fun stream(): InputStream = object : InputStream() {
        private var position = 0L
        private val one = ByteArray(1)
        override fun read(): Int {
            val n = read(one, 0, 1)
            val value = one[0].toInt() and 255
            one[0] = 0
            return if (n < 0) -1 else value
        }
        override fun read(b: ByteArray, off: Int, len: Int): Int {
            val n = readAt(position, b, off, len)
            if (n > 0) position += n
            return n
        }
    }

    companion object {
        private const val BLOCK = 65536
        private const val BUFFER = 4 * BLOCK
    }
}
