package org.pfs.mobile

import android.content.Context
import android.content.res.AssetFileDescriptor
import android.net.Uri
import android.os.CancellationSignal
import android.os.OperationCanceledException
import android.os.StatFs
import android.os.SystemClock
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.system.StructPollfd
import java.io.File
import java.io.FileOutputStream
import java.io.InputStream
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.security.MessageDigest
import java.util.concurrent.Executors

/** One pinned bundle. All storage operations are serialized across Activity instances. */
internal class OfflineCache(context: Context) {
    private val app = context.applicationContext
    private val dir = File(app.noBackupFilesDir, "offline-preview-v1")
    private val stage = File(dir, ".import-part")
    private val codePattern = Regex("[0-9a-f]{64}")

    data class Pin(val file: File, val code: String)

    fun pinned(): Pin? {
        check(dir.mkdirs() || dir.isDirectory) { "OFFLINE_STORAGE_UNAVAILABLE" }
        val listing = dir.listFiles() ?: error("OFFLINE_STORAGE_UNAVAILABLE")
        val packs = listing.filter { it.name.endsWith(".pfsbundle") }
        check(packs.size <= 1) { "OFFLINE_STORAGE_UNAVAILABLE" }
        return packs.singleOrNull()?.let {
            val code = it.name.removeSuffix(".pfsbundle")
            check(codePattern.matches(code) && Files.isRegularFile(it.toPath(), java.nio.file.LinkOption.NOFOLLOW_LINKS)) {
                "OFFLINE_STORAGE_UNAVAILABLE"
            }
            Pin(it, code)
        }
    }

    fun recover() {
        // Only the app's reserved, never-published staging name can be removed implicitly.
        Files.deleteIfExists(stage.toPath())
    }

    fun import(uri: Uri, code: String, job: Job): Pin {
        check(uri.scheme == "content") { "OFFLINE_PICKER_REQUIRED" }
        check(codePattern.matches(code)) { "INVALID_OFFLINE_CODE" }
        check(pinned() == null) { "OFFLINE_ALREADY_PINNED" }
        job.check()
        recover()
        val limit = OfflineCore.maxBundleBytes()
        try {
            val fd = app.contentResolver.openAssetFileDescriptor(uri, "r", job.signal)
                ?: error("OFFLINE_INPUT_UNAVAILABLE")
            fd.use {
                check(fd.length <= limit) { "OFFLINE_BUNDLE_LIMIT" }
                val initialSpace = StatFs(dir.path).availableBytes
                val allowance = (initialSpace - RESERVE).coerceIn(0, limit)
                check(allowance > 0 && fd.length <= allowance) { "OFFLINE_FREE_SPACE" }
                input(fd, job).use { input ->
                    FileOutputStream(stage).use { output ->
                        val bytes = ByteArray(128 * 1024)
                        var total = 0L
                        var spaceCheck = 0L
                        while (true) {
                            job.check()
                            val next = input.read(bytes)
                            if (next < 0) break
                            check(next != 0) { "OFFLINE_INPUT_UNAVAILABLE" }
                            check(total + next <= limit) { "OFFLINE_BUNDLE_LIMIT" }
                            check(total + next <= allowance) { "OFFLINE_FREE_SPACE" }
                            if (total >= spaceCheck) {
                                check(StatFs(dir.path).availableBytes >= RESERVE + next) { "OFFLINE_FREE_SPACE" }
                                spaceCheck = total + 1024 * 1024
                            }
                            output.write(bytes, 0, next)
                            total += next
                        }
                        check(fd.length < 0 || total == fd.length) { "OFFLINE_BUNDLE_LENGTH_MISMATCH" }
                        output.fd.sync()
                    }
                }
            }
            return verifyAndPublish(code, job)
        } finally {
            Files.deleteIfExists(stage.toPath())
        }
    }

    fun pinRemote(descriptor: ByteArray, remote: HttpsPoint.RemoteFile, job: Job,
                  progress: (Long, Long) -> Unit): Pin {
        check(pinned() == null) { "OFFLINE_ALREADY_PINNED" }
        job.check()
        val limit = OfflineCore.maxBundleBytes()
        val bytes = remote.cipherSize
        check(bytes in 1..(limit - descriptor.size)) { "OFFLINE_BUNDLE_LIMIT" }
        val total = descriptor.size + bytes
        check(StatFs(dir.path).availableBytes >= RESERVE + total) { "OFFLINE_FREE_SPACE" }
        recover()
        try {
            FileOutputStream(stage).use { output ->
                output.write(descriptor)
                var copied = 0L
                var nextReport = 0L
                remote.downloadCiphertext { data, count ->
                    job.check()
                    check(count > 0 && count <= bytes - copied) { "OFFLINE_BUNDLE_LENGTH_MISMATCH" }
                    if (copied >= nextReport) {
                        check(StatFs(dir.path).availableBytes >= RESERVE + count) { "OFFLINE_FREE_SPACE" }
                        progress(copied, bytes)
                        nextReport = copied + 1024 * 1024
                    }
                    output.write(data, 0, count)
                    copied += count
                }
                check(copied == bytes) { "OFFLINE_BUNDLE_LENGTH_MISMATCH" }
                check(StatFs(dir.path).availableBytes >= RESERVE) { "OFFLINE_FREE_SPACE" }
                job.check()
                output.fd.sync()
            }
            progress(bytes, bytes)
            val digest = MessageDigest.getInstance("SHA-256").digest(descriptor)
            val code = buildString(digest.size * 2) {
                for (byte in digest) {
                    val unsigned = byte.toInt() and 255
                    append("0123456789abcdef"[unsigned ushr 4])
                    append("0123456789abcdef"[unsigned and 15])
                }
            }
            return verifyAndPublish(code, job)
        } finally {
            Files.deleteIfExists(stage.toPath())
        }
    }

    private fun verifyAndPublish(code: String, job: Job): Pin {
        job.check()
        OfflineCore.verify(stage.path, code, job.signal)
        val target = File(dir, "$code.pfsbundle")
        job.commit {
            check(!target.exists()) { "OFFLINE_ALREADY_PINNED" }
            Files.move(stage.toPath(), target.toPath(), StandardCopyOption.ATOMIC_MOVE)
            syncDirectory()
        }
        return Pin(target, code)
    }

    fun getKey(uri: Uri, job: Job): ByteArray {
        check(uri.scheme == "content") { "OFFLINE_PICKER_REQUIRED" }
        val material = ByteArray(130)
        var complete = false
        try {
            val fd = app.contentResolver.openAssetFileDescriptor(uri, "r", job.signal)
                ?: error("OFFLINE_INPUT_UNAVAILABLE")
            fd.use {
                check(fd.length < 0 || fd.length == material.size.toLong()) { "INVALID_RECOVERY_KEY" }
                input(fd, job).use { input ->
                    var offset = 0
                    while (offset < material.size) {
                        job.check()
                        val n = input.read(material, offset, material.size - offset)
                        check(n > 0) { "INVALID_RECOVERY_KEY" }
                        offset += n
                    }
                    check(input.read() < 0) { "INVALID_RECOVERY_KEY" }
                }
            }
            job.check()
            complete = true
            return material
        } finally {
            if (!complete) material.fill(0)
        }
    }

    fun getPin(uri: Uri, job: Job): ByteArray {
        check(uri.scheme == "content") { "OFFLINE_PICKER_REQUIRED" }
        val fd = app.contentResolver.openAssetFileDescriptor(uri, "r", job.signal)
            ?: error("OFFLINE_INPUT_UNAVAILABLE")
        fd.use {
            val max = 8192
            check(fd.length <= max) { "INVALID_ONLINE_PIN" }
            input(fd, job).use { input ->
                val bytes = ByteArray(max)
                var pos = 0
                while (pos < max) {
                    job.check()
                    val n = input.read(bytes, pos, max - pos)
                    if (n < 0) break
                    check(n > 0) { "OFFLINE_INPUT_UNAVAILABLE" }
                    pos += n
                }
                check(input.read() < 0) { "INVALID_ONLINE_PIN" }
                job.check()
                return bytes.copyOf(pos)
            }
        }
    }

    fun evict(expected: Pin) {
        check(pinned() == expected) { "OFFLINE_PIN_CHANGED" }
        Files.delete(expected.file.toPath())
        syncDirectory()
    }

    internal fun input(asset: AssetFileDescriptor, job: Job): InputStream {
        job.check()
        val fd = asset.fileDescriptor
        if (OsConstants.S_ISREG(Os.fstat(fd).st_mode)) return asset.createInputStream()

        // A provider can stream through a pipe. CancellationSignal covers
        // descriptor acquisition but does not interrupt InputStream.read().
        check(asset.startOffset == 0L) { "OFFLINE_INPUT_UNAVAILABLE" }
        val flags = Os.fcntlInt(fd, OsConstants.F_GETFL, 0)
        Os.fcntlInt(fd, OsConstants.F_SETFL, flags or OsConstants.O_NONBLOCK)
        return object : InputStream() {
            private var remaining = asset.declaredLength
            private val poll = arrayOf(StructPollfd().apply {
                this.fd = fd
                events = OsConstants.POLLIN.toShort()
            })

            override fun read(): Int {
                val one = ByteArray(1)
                return try { if (read(one, 0, 1) < 0) -1 else one[0].toInt() and 255 }
                finally { one.fill(0) }
            }

            override fun read(bytes: ByteArray, offset: Int, count: Int): Int {
                job.check()
                require(offset >= 0 && count >= 0 && count <= bytes.size - offset)
                if (count == 0) return 0
                if (remaining == 0L) return -1
                val length = if (remaining < 0) count else minOf(remaining, count.toLong()).toInt()
                val deadline = SystemClock.elapsedRealtime() + INPUT_IDLE_MS
                while (true) {
                    job.check()
                    val wait = deadline - SystemClock.elapsedRealtime()
                    check(wait > 0) { "OFFLINE_INPUT_UNAVAILABLE" }
                    try {
                        if (Os.poll(poll, minOf(wait, INPUT_POLL_MS).toInt()) == 0) continue
                        job.check()
                        val read = Os.read(fd, bytes, offset, length)
                        job.check()
                        if (read == 0) return -1
                        if (remaining > 0) remaining -= read
                        return read
                    } catch (e: ErrnoException) {
                        if (e.errno != OsConstants.EINTR && e.errno != OsConstants.EAGAIN) throw e
                    }
                }
            }
        }
    }

    private fun syncDirectory() {
        val fd = Os.open(dir.path, OsConstants.O_RDONLY, 0)
        try { Os.fsync(fd) } finally { Os.close(fd) }
    }

    class Job {
        val signal = CancellationSignal()
        @Volatile private var canceled = false
        fun check() {
            if (canceled) throw OperationCanceledException()
        }
        // Linearize a fast rename with foreground cancellation. Never call a provider here.
        fun commit(action: () -> Unit) = synchronized(this) {
            check()
            action()
        }
        fun cancel() {
            synchronized(this) { canceled = true }
            cancellation.execute { signal.cancel() }
        }
    }

    companion object {
        private const val RESERVE = 32L * 1024 * 1024
        private const val INPUT_IDLE_MS = 15_000L
        private const val INPUT_POLL_MS = 100L
        val queue = Executors.newSingleThreadExecutor()
        private val cancellation = Executors.newCachedThreadPool()
    }
}
