package org.pfs.mobile

import android.content.Context
import android.net.Uri
import android.os.CancellationSignal
import android.os.OperationCanceledException
import android.os.StatFs
import android.system.Os
import android.system.OsConstants
import java.io.File
import java.io.FileOutputStream
import java.nio.file.Files
import java.nio.file.StandardCopyOption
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
                fd.createInputStream().use { input ->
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
            job.check()
            OfflineCore.verify(stage.path, code, job.signal)
            val target = File(dir, "$code.pfsbundle")
            job.commit {
                check(!target.exists()) { "OFFLINE_ALREADY_PINNED" }
                Files.move(stage.toPath(), target.toPath(), StandardCopyOption.ATOMIC_MOVE)
                syncDirectory()
            }
            return Pin(target, code)
        } finally {
            Files.deleteIfExists(stage.toPath())
        }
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
                fd.createInputStream().use { input ->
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

    fun evict(expected: Pin) {
        check(pinned() == expected) { "OFFLINE_PIN_CHANGED" }
        Files.delete(expected.file.toPath())
        syncDirectory()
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
        val queue = Executors.newSingleThreadExecutor()
        private val cancellation = Executors.newCachedThreadPool()
    }
}
