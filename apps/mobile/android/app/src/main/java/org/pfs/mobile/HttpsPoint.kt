package org.pfs.mobile

import android.os.OperationCanceledException
import android.os.SystemClock
import android.util.Base64
import org.json.JSONObject
import java.io.IOException
import java.net.Proxy
import java.net.URI
import java.nio.charset.StandardCharsets.UTF_8
import java.security.MessageDigest
import java.time.Instant
import java.time.ZoneOffset
import java.time.format.DateTimeFormatter
import java.util.Locale
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import javax.crypto.Mac
import javax.crypto.spec.SecretKeySpec
import javax.net.ssl.HttpsURLConnection
import javax.net.ssl.SSLException

/** Read-only, bounded requests to the exact host in a verified pin. */
internal class HttpsPoint(
    val pin: Pin,
    private val username: String,
    secret: ByteArray,
    private val wholeBudget: Long,
) : AutoCloseable {
    class Pin(val bytes: ByteArray, val code: String) {
        private val json = JSONObject(OnlineCore.pin(bytes, code))
        val point: String = json.getString("point")
        val plugin: String = json.getString("plugin")
        val region: String = json.getString("region")
        val endpoint: URI = URI(json.getString("endpoint")).also {
            check(it.scheme == "https" && it.host != null && it.rawUserInfo == null &&
                it.rawQuery == null && it.rawFragment == null && (it.port == -1 || it.port in 1..65535) &&
                it.rawAuthority == it.host + if (it.port == -1) "" else ":${it.port}") { "UNSAFE_ENDPOINT" }
            check(it.rawPath == "/" || (it.rawPath.startsWith('/') && it.rawPath.endsWith('/') &&
                validKey(it.rawPath.removePrefix("/").removeSuffix("/")))) { "UNSAFE_ENDPOINT" }
        }
    }

    private val secret: ByteArray
    private val mutex = Any()
    private var closed = false
    private val current = mutableMapOf<HttpsURLConnection, RemoteFile?>()
    private var spent = 0L

    init {
        check(username.length <= 256 && username.all { it.code in 33..126 && it != ':' } &&
            secret.size <= 1024 && (username.isNotEmpty() == secret.isNotEmpty()) &&
            (pin.plugin != "s3" || username.all { it.isLetterOrDigit() || it in "_.-" }) &&
            wholeBudget in 0..WHOLE_MAX) { "INVALID_CREDENTIAL" }
        this.secret = secret.copyOf()
    }

    private fun checkOpen(owner: RemoteFile? = null) = synchronized(mutex) {
        if (closed || owner?.canceled?.get() == true) throw OperationCanceledException()
    }

    override fun close() {
        val connections = synchronized(mutex) {
            if (closed) return
            closed = true
            secret.fill(0)
            current.keys.toList()
        }
        connections.forEach { conn -> closer.execute { conn.disconnect() } }
    }

    fun open(key: ByteArray): Long {
        val h = request("GET", "vault.meta.json", 4096, null, null, null).bytes
        val m = request("GET", "points/${pin.point}.bin", MANIFEST_MAX, null, null, null).bytes
        checkOpen()
        return OnlineCore.open(pin.bytes, pin.code, h, m, key)
    }

    fun file(handle: Long, asset: String): RemoteFile {
        val desc = JSONObject(OnlineCore.descriptor(handle, asset))
        return RemoteFile(handle, asset, "objects/${desc.getString("generation")}.bin", desc.getLong("bytes"))
    }

    inner class RemoteFile(private val handle: Long, private val asset: String,
                           private val objectKey: String, val cipherSize: Long) : AutoCloseable {
        // Network I/O is serialized by this object's decoder. The client
        // disconnects in-flight work from another thread when the view locks.
        private var whole: ByteArray? = null
        private var version: String? = null
        private var observed = false
        internal val canceled = AtomicBoolean()

        override fun close() {
            if (!canceled.compareAndSet(false, true)) return
            val connections = synchronized(mutex) { current.filterValues { it === this }.keys.toList() }
            connections.forEach { conn -> closer.execute { conn.disconnect() } }
        }

        // This full response is explicitly requested for durable offline use.
        // The caller checks its full digest against the authenticated manifest.
        @Synchronized
        fun downloadCiphertext(copy: (ByteArray, Int) -> Unit) {
            checkOpen(this)
            check(cipherSize in 1..OfflineCore.maxBundleBytes()) { "OFFLINE_BUNDLE_LIMIT" }
            request("GET", objectKey, cipherSize.toInt(), null, null, cipherSize, this, copy)
        }

        @Synchronized
        fun read(offset: Long, len: Int): ByteArray {
            checkOpen(this)
            whole?.let { contents ->
                // Only retained after the full SHA-256 and requested blocks
                // have been verified. Reuse this private immutable buffer.
                return OnlineCore.read(handle, asset, offset, len) { off, count ->
                    checkOpen(this)
                    contents.copyOfRange(off.toInt(), off.toInt() + count)
                }
            }
            if (!observed) {
                val head = request("HEAD", objectKey, 0, null, null, cipherSize, this)
                version = head.etag
                observed = true
            }
            val tag = version
            try {
                check(tag != null) { "RANGE_VERSION_UNAVAILABLE" }
                return OnlineCore.read(handle, asset, offset, len) { off, count ->
                    request("GET", objectKey, count, tag, off, cipherSize, this).bytes
                }
            } catch (e: IllegalStateException) {
                if (e.message !in setOf("RANGE_UNSUPPORTED", "RANGE_VERSION_UNAVAILABLE") || wholeBudget == 0L) throw e
            }
            // Charge the full proposed download, including failures. A broken
            // server must not trigger repeat whole responses within one unlock.
            synchronized(mutex) {
                checkOpen(this)
                check(cipherSize <= wholeBudget - spent) { "WHOLE_OBJECT_LIMIT" }
                spent += cipherSize
            }
            val contents = request("GET", objectKey, cipherSize.toInt(), tag, null, cipherSize, this).bytes
            val verified = OnlineCore.readWhole(handle, asset, offset, len, wholeBudget, contents)
            whole = contents
            return verified
        }
    }

    private data class Reply(val etag: String?, val bytes: ByteArray)

    private fun request(method: String, key: String, cap: Int, tag: String?, off: Long?, total: Long?,
                        owner: RemoteFile? = null, copy: ((ByteArray, Int) -> Unit)? = null): Reply {
        check(validKey(key)) { "INVALID_OBJECT" }
        if (off != null) {
            check(total != null && tag != null && cap > 0 && off in 0..<total && cap.toLong() <= total - off) {
                "INVALID_RANGE"
            }
        }
        val url = pin.endpoint.resolve(key).toURL()
        val conn = url.openConnection(Proxy.NO_PROXY) as HttpsURLConnection
        val end = if (off == null) null else off + cap - 1
        val wait = if (copy == null) DEADLINE_MS else DOWNLOAD_DEADLINE_MS
        val deadline = SystemClock.elapsedRealtime() + wait
        val timedOut = AtomicBoolean()
        val timer = deadlines.schedule({
            timedOut.set(true)
            closer.execute { conn.disconnect() }
        }, wait, TimeUnit.MILLISECONDS)
        fun checkRequest() {
            checkOpen(owner)
            check(!timedOut.get() && SystemClock.elapsedRealtime() < deadline) { "RETRY_LATER" }
        }
        try {
            synchronized(mutex) {
                checkRequest()
                check(current.size < 3) { "ONLINE_BUSY" }
                current[conn] = owner
                conn.instanceFollowRedirects = false
                conn.useCaches = false
                conn.connectTimeout = 4000
                conn.readTimeout = 4000
                conn.requestMethod = method
                conn.setRequestProperty("Accept-Encoding", "identity")
                conn.setRequestProperty("Cache-Control", "no-cache")
                if (tag != null) conn.setRequestProperty("If-Match", tag)
                if (off != null) conn.setRequestProperty("Range", "bytes=$off-$end")
                authorize(conn, method, url.path)
            }
            val status = conn.responseCode
            checkRequest()
            when (status) {
                401, 403 -> error("PERMISSION_REQUIRED")
                404 -> error("NOT_FOUND")
                412 -> error("PRECONDITION_FAILED")
                416 -> error("INVALID_RANGE_RESPONSE")
                in 300..399 -> error("UNSAFE_REDIRECT")
                429 -> error("RATE_LIMITED")
            }
            if (off != null && status == 200) {
                // The body is deliberately unopened. A reissued whole GET is
                // possible only with explicit consent and within the budget.
                if (unique(conn, "ETag") != tag) error("VERSION_CHANGED")
                error("RANGE_UNSUPPORTED")
            }
            check(status == if (off == null) 200 else 206) { "INVALID_RESPONSE" }
            check(unique(conn, "Content-Encoding")?.equals("identity", true) != false) { "INVALID_RESPONSE" }
            val responseTag = unique(conn, "ETag")
            if (tag != null) check(tag == responseTag) { "VERSION_CHANGED" }
            val range = unique(conn, "Content-Range")
            val lengthHeader = unique(conn, "Content-Length")
            val length = lengthHeader?.toLongOrNull()
            check(lengthHeader == null || (length != null && length >= 0)) { "INVALID_RESPONSE" }
            val strong = responseTag?.takeIf { strongTag(it) }
            if (method == "HEAD") {
                check(range == null && length == total) { "INVALID_LENGTH" }
                return Reply(strong, ByteArray(0))
            }
            if (off != null) {
                check(range == "bytes $off-$end/$total" && (length == null || length == cap.toLong())) {
                    "INVALID_RANGE_RESPONSE"
                }
            } else {
                check(range == null && (total == null || length == null || length == total)) { "INVALID_RESPONSE" }
                check(length == null || length <= cap) { "BODY_TOO_LARGE" }
            }
            val expected = if (off != null) cap else (total ?: length)?.toInt() ?: cap
            val bytes = ByteArray(if (copy == null) expected else minOf(expected, 128 * 1024))
            conn.inputStream.use { input ->
                var pos = 0
                while (pos < expected) {
                    checkRequest()
                    val got = input.read(bytes, if (copy == null) pos else 0, minOf(expected - pos, 65536))
                    if (got < 0) break
                    check(got > 0) { "INVALID_RESPONSE" }
                    copy?.invoke(bytes, got)
                    pos += got
                }
                val code = if (off != null) "INVALID_RANGE_RESPONSE" else "SHORT_READ"
                check((length == null && total == null && off == null) || pos == expected) { code }
                check(input.read() < 0) { if (off != null) code else "BODY_TOO_LARGE" }
                checkRequest()
                return Reply(strong, if (copy != null) ByteArray(0) else if (pos == expected) bytes else bytes.copyOf(pos))
            }
        } catch (_: SSLException) {
            checkRequest()
            error("HTTPS_UNTRUSTED")
        } catch (_: IOException) {
            checkOpen(owner)
            error("RETRY_LATER")
        } finally {
            timer.cancel(false)
            synchronized(mutex) { current.remove(conn) }
            conn.disconnect()
        }
    }

    private fun authorize(conn: HttpsURLConnection, method: String, path: String) {
        if (username.isEmpty()) return
        if (pin.plugin == "webdav") {
            val login = "$username:".toByteArray(UTF_8) + secret
            try { conn.setRequestProperty("Authorization", "Basic " + Base64.encodeToString(login, Base64.NO_WRAP)) }
            finally { login.fill(0) }
            return
        }
        // AWS Signature Version 4 for payload-free object HEAD and GET.
        val stamp = AWS_TIME.format(Instant.now())
        val date = stamp.substring(0, 8)
        val scope = "$date/${pin.region}/s3/aws4_request"
        val names = "host;x-amz-content-sha256;x-amz-date"
        val host = pin.endpoint.rawAuthority.lowercase(Locale.ROOT)
            .removeSuffix(if (pin.endpoint.port == 443) ":443" else "")
        val headers = "host:$host\nx-amz-content-sha256:$EMPTY_HASH\nx-amz-date:$stamp\n"
        val canonical = "$method\n$path\n\n$headers\n$names\n$EMPTY_HASH"
        val hash = hex(MessageDigest.getInstance("SHA-256").digest(canonical.toByteArray(UTF_8)))
        val parts = listOf(date, pin.region, "s3", "aws4_request")
        var signingKey = "AWS4".toByteArray(UTF_8) + secret
        try {
            for (part in parts) {
                val next = hmac(signingKey, part)
                signingKey.fill(0)
                signingKey = next
            }
            val signed = hmac(signingKey, "AWS4-HMAC-SHA256\n$stamp\n$scope\n$hash")
            try {
                conn.setRequestProperty("x-amz-date", stamp)
                conn.setRequestProperty("x-amz-content-sha256", EMPTY_HASH)
                conn.setRequestProperty("Authorization", "AWS4-HMAC-SHA256 Credential=$username/$scope, SignedHeaders=$names, Signature=${hex(signed)}")
            } finally { signed.fill(0) }
        } finally { signingKey.fill(0) }
    }

    companion object {
        const val WHOLE_MAX = 8L * 1024 * 1024
        private const val MANIFEST_MAX = 8 * 1024 * 1024
        private const val EMPTY_HASH = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        private const val DEADLINE_MS = 15_000L
        private const val DOWNLOAD_DEADLINE_MS = 5 * 60_000L
        private val AWS_TIME = DateTimeFormatter.ofPattern("uuuuMMdd'T'HHmmss'Z'", Locale.ROOT).withZone(ZoneOffset.UTC)
        private val closer = Executors.newFixedThreadPool(3)
        private val deadlines = java.util.concurrent.ScheduledThreadPoolExecutor(1).apply { removeOnCancelPolicy = true }
        private val component = Regex("[A-Za-z0-9_.-]+")
        private fun validKey(key: String) = key.length in 1..2048 && key.split('/').all {
            it != "." && it != ".." && component.matches(it)
        }
        private fun unique(conn: HttpsURLConnection, name: String): String? {
            val values = conn.headerFields.entries.filter { it.key.equals(name, true) }.flatMap { it.value }
            check(values.size <= 1) { "INVALID_RESPONSE" }
            return values.singleOrNull()?.trim()
        }
        private fun strongTag(tag: String) = tag.length in 2..256 && tag.startsWith('"') &&
            tag.endsWith('"') && tag.substring(1, tag.length - 1).all { it == '!' || it.code in 35..126 }
        private fun hmac(key: ByteArray, text: String): ByteArray = Mac.getInstance("HmacSHA256").run {
            init(SecretKeySpec(key, "HmacSHA256"))
            doFinal(text.toByteArray(UTF_8))
        }
        private fun hex(bytes: ByteArray) = bytes.joinToString("") { "%02x".format(Locale.ROOT, it.toInt() and 255) }
    }
}
