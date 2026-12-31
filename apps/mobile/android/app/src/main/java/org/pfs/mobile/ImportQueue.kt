package org.pfs.mobile

import android.content.Context
import android.net.Uri
import android.os.StatFs
import android.provider.OpenableColumns
import android.system.Os
import android.system.OsConstants
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.io.InputStream
import java.io.OutputStream
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.StandardCopyOption
import java.security.MessageDigest
import java.util.UUID
import java.util.concurrent.Executors
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream

/** Local handoff queue. Only a complete, synced job directory is visible to the UI. */
internal class ImportQueue(context: Context) {
    private val app = context.applicationContext
    private val resolver = app.contentResolver
    private val provider = OfflineCache(app)
    private val root = File(app.noBackupFilesDir, "imports-v1")
    private val staging = File(root, ".freezing")

    data class Job(
        val id: String, val sourceId: String, val name: String, val sha256: String,
        val size: Long, val sourceKey: String
    ) {
        fun request(): ByteArray = JSONObject().put("op_id", id).put("source_id", sourceId)
            .put("name", name).put("sha256", sha256).put("size", size).toString().toByteArray()
    }

    private fun sync(folder: File) {
        val fd = Os.open(folder.path, OsConstants.O_RDONLY, 0)
        try { Os.fsync(fd) } finally { Os.close(fd) }
    }

    private fun clearStage() {
        if (!staging.exists()) return
        check(Files.isDirectory(staging.toPath(), LinkOption.NOFOLLOW_LINKS))
        // Never follow unknown paths or remove a published job, even after a crash.
        for (name in listOf("payload.bin", "request.json", "source.key")) {
            Files.deleteIfExists(File(staging, name).toPath())
        }
        Files.delete(staging.toPath())
    }

    private fun validateName(name: String) {
        val prefix = name.substringBefore('.').trimEnd().uppercase(java.util.Locale.ROOT)
        check(name.isNotEmpty() && name.toByteArray().size <= 255 &&
            !name.endsWith('.') && !name.endsWith(' ') &&
            name.none { it.isISOControl() || it in "<>:\"/\\|?*" } &&
            prefix !in setOf("CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$") &&
            !Regex("(COM|LPT)[1-9¹²³]").matches(prefix)) { "INVALID_IMPORT_NAME" }
    }

    private fun readJob(dir: File): Job {
        check(UUID.fromString(dir.name).toString() == dir.name &&
            Files.isDirectory(dir.toPath(), LinkOption.NOFOLLOW_LINKS))
        fun member(name: String, limit: Long): File {
            val file = File(dir, name)
            check(Files.isRegularFile(file.toPath(), LinkOption.NOFOLLOW_LINKS) && file.length() <= limit)
            return file
        }
        val raw = member("request.json", 4096).readBytes()
        val spec = JSONObject(raw.toString(Charsets.UTF_8))
        val job = Job(spec.getString("op_id"), spec.getString("source_id"), spec.getString("name"),
            spec.getString("sha256"), spec.getLong("size"), member("source.key", 64).readText())
        validateName(job.name)
        check(job.id == dir.name && UUID.fromString(job.sourceId).toString() == job.sourceId &&
            hash.matches(job.sha256) && hash.matches(job.sourceKey) &&
            member("payload.bin", MAX_BYTES).length() == job.size && raw.contentEquals(job.request())) {
            "INVALID_IMPORT_JOB"
        }
        return job
    }

    fun list(): List<Job> {
        check(root.mkdirs() || root.isDirectory)
        clearStage()
        return checkNotNull(root.listFiles()).sortedByDescending { it.lastModified() }.map { readJob(it) }
    }

    private fun hex(bytes: ByteArray) = buildString(bytes.size * 2) {
        val digits = "0123456789abcdef"
        for (value in bytes) {
            val i = value.toInt() and 255
            append(digits[i ushr 4])
            append(digits[i and 15])
        }
    }

    private fun digest(input: InputStream, output: OutputStream?, signal: OfflineCache.Job,
                       checkSpace: Boolean = false): Pair<Long, String> {
        val md = MessageDigest.getInstance("SHA-256")
        val bytes = ByteArray(128 * 1024)
        var size = 0L
        try {
            while (true) {
                signal.check()
                val count = input.read(bytes)
                if (count < 0) break
                check(count > 0) { "SOURCE_UNAVAILABLE" }
                size += count
                check(size <= MAX_BYTES) { "IMPORT_TOO_LARGE" }
                if (checkSpace) check(StatFs(root.path).availableBytes >= RESERVE + count) { "NO_SPACE" }
                md.update(bytes, 0, count)
                output?.write(bytes, 0, count)
            }
            signal.check()
            return size to hex(md.digest())
        } finally { bytes.fill(0) }
    }

    private fun readSource(uri: Uri, signal: OfflineCache.Job, output: OutputStream?): Pair<Long, String> {
        val fd = resolver.openAssetFileDescriptor(uri, "r", signal.signal) ?: error("SOURCE_UNAVAILABLE")
        fd.use {
            check(it.length <= MAX_BYTES) { "IMPORT_TOO_LARGE" }
            val result = provider.input(it, signal).use { input -> digest(input, output, signal, output != null) }
            check(it.declaredLength < 0 || it.declaredLength == result.first) { "SOURCE_CHANGED" }
            return result
        }
    }

    fun freeze(uri: Uri, signal: OfflineCache.Job): Job {
        require(uri.scheme == "content")
        val existing = list()
        val projection = arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
        val meta = resolver.query(uri, projection, null, signal.signal)?.use {
            check(it.moveToFirst()) { "SOURCE_UNAVAILABLE" }
            it.getString(0) to if (it.isNull(1)) -1L else it.getLong(1)
        } ?: error("SOURCE_UNAVAILABLE")
        val name = checkNotNull(meta.first) { "INVALID_IMPORT_NAME" }
        validateName(name)
        check(meta.second <= MAX_BYTES) { "IMPORT_TOO_LARGE" }
        check(StatFs(root.path).availableBytes >= RESERVE + meta.second.coerceAtLeast(0)) { "NO_SPACE" }
        val source = hex(MessageDigest.getInstance("SHA-256").digest(uri.toString().toByteArray()))
        check(staging.mkdir())
        try {
            val frozen = File(staging, "payload.bin")
            val observed = FileOutputStream(frozen).use { out ->
                readSource(uri, signal, out).also { out.fd.sync() }
            }
            check((meta.second < 0 || meta.second == observed.first) &&
                readSource(uri, signal, null) == observed) { "SOURCE_CHANGED" }
            check(frozen.inputStream().use { digest(it, null, signal) } == observed) { "INVALID_IMPORT_JOB" }
            val prior = existing.filter { it.sourceKey == source }
            prior.firstOrNull { it.name == name && it.size == observed.first && it.sha256 == observed.second }?.let {
                verify(it, signal)
                return it
            }
            check(existing.size < MAX_JOBS) { "QUEUE_FULL" }
            val newJob = Job(UUID.randomUUID().toString(), prior.firstOrNull()?.sourceId ?: UUID.randomUUID().toString(),
                name, observed.second, observed.first, source)
            fun write(name: String, data: ByteArray) = FileOutputStream(File(staging, name)).use {
                it.write(data)
                it.fd.sync()
            }
            write("request.json", newJob.request())
            write("source.key", source.toByteArray())
            sync(staging)
            check(StatFs(root.path).availableBytes >= RESERVE) { "NO_SPACE" }
            signal.check()
            val dest = File(root, newJob.id)
            check(!dest.exists())
            signal.commit {
                Files.move(staging.toPath(), dest.toPath(), StandardCopyOption.ATOMIC_MOVE)
            }
            sync(root)
            return newJob
        } finally {
            clearStage()
        }
    }

    fun verify(job: Job, signal: OfflineCache.Job) {
        val dir = File(root, job.id)
        check(readJob(dir) == job) { "INVALID_IMPORT_JOB" }
        check(File(dir, "payload.bin").inputStream().use { digest(it, null, signal) } ==
            (job.size to job.sha256)) { "INVALID_IMPORT_JOB" }
    }

    // Only the two public CLI inputs are exported. No local source URI, key or job metadata.
    fun export(job: Job, uri: Uri, signal: OfflineCache.Job) {
        require(uri.scheme == "content")
        verify(job, signal)
        val outputKey = hex(MessageDigest.getInstance("SHA-256").digest(uri.toString().toByteArray()))
        check(list().none { it.sourceKey == outputKey }) { "SOURCE_OVERWRITE" }
        signal.check()
        val fd = resolver.openFileDescriptor(uri, "wt", signal.signal) ?: error("EXPORT_UNAVAILABLE")
        android.os.ParcelFileDescriptor.AutoCloseOutputStream(fd).use { output ->
            ZipOutputStream(output).use { zip ->
                zip.setLevel(0)
                zip.putNextEntry(ZipEntry("payload.bin"))
                val copied = File(root, "${job.id}/payload.bin").inputStream().use { digest(it, zip, signal) }
                check(copied == (job.size to job.sha256)) { "INVALID_IMPORT_JOB" }
                zip.closeEntry()
                zip.putNextEntry(ZipEntry("request.json"))
                zip.write(job.request())
                zip.closeEntry()
                zip.finish()
            }
        }
        signal.check()
    }

    companion object {
        val executor = Executors.newSingleThreadExecutor()
        private val hash = Regex("[0-9a-f]{64}")
        private const val MAX_BYTES = 256L * 1024 * 1024
        private const val MAX_JOBS = 128
        private const val RESERVE = 32L * 1024 * 1024
    }
}
