package org.pfs.mobile

import android.app.Activity
import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.media.MediaPlayer
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.OperationCanceledException
import android.text.Editable
import android.text.InputFilter
import android.text.TextWatcher
import android.text.format.Formatter
import android.view.Gravity
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowInsets
import android.view.WindowManager
import android.view.inputmethod.InputMethodManager
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.Spinner
import android.widget.TextView
import org.json.JSONObject
import java.nio.CharBuffer

class OfflineActivity : Activity() {
    private data class Row(val asset: String, val name: String, val kind: String, val size: Long, val cached: Boolean)
    private data class Pick(val kind: Int, val uri: Uri, val code: String?)
    private lateinit var cache: OfflineCache
    private val main = Handler(Looper.getMainLooper())
    private var pin: OfflineCache.Pin? = null
    private var online = false
    private var endpoint: HttpsPoint.Pin? = null
    private var client: HttpsPoint? = null
    private var connecting: HttpsPoint? = null
    private var login: AlertDialog? = null
    private var job: OfflineCache.Job? = null
    private var pending: Pick? = null
    private var pickerCode: String? = null
    private var active = false
    private var busy = true
    private var epoch = 0L
    private var handle = 0L
    private var summary = ""
    private var preview: AlertDialog? = null
    private var pinConfirmation: AlertDialog? = null
    private var cancelPreview: (() -> Unit)? = null
    private var rows = emptyList<Row>()
    private var start = 0
    private var next: Int? = null
    private var pageTicket = 0L
    private var pageLoading = false
    private val kinds = arrayOf("全部类型", "图片", "视频", "音频", "文档", "压缩包", "其他")

    private lateinit var stateLabel: TextView
    private lateinit var status: TextView
    private lateinit var codeField: EditText
    private lateinit var search: EditText
    private lateinit var filter: Spinner
    private lateinit var list: ListView
    private lateinit var importButton: Button
    private lateinit var unlock: Button
    private lateinit var lock: Button
    private lateinit var release: Button
    private lateinit var cancel: Button
    private lateinit var previous: Button
    private lateinit var following: Button

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        if (Build.VERSION.SDK_INT >= 33) setRecentsScreenshotEnabled(false)
        online = intent.getBooleanExtra(ONLINE, false)
        cache = OfflineCache(applicationContext)
        buildUi()
    }

    override fun onResume() {
        super.onResume()
        active = true
        val pick = pending
        pending = null
        refresh(pick)
    }

    override fun onPause() {
        active = false
        invalidateWork()
        codeField.text.clear()
        super.onPause()
    }

    private fun buildUi() {
        val content = vertical()
        val pad = (12 * resources.displayMetrics.density).toInt()
        content.setPadding(pad, pad, pad, pad)
        content.setOnApplyWindowInsetsListener { view, insets ->
            if (Build.VERSION.SDK_INT >= 30) {
                val b = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
                view.setPadding(pad + b.left, pad + b.top, pad + b.right, pad + b.bottom)
            }
            insets
        }
        val header = line(content)
        header.addView(TextView(this).apply { text = if (online) "云端直读" else "离线恢复点"; textSize = 22f }, LinearLayout.LayoutParams(0, -2, 2f))
        button(header, "关闭") { finish() }
        stateLabel = TextView(this)
        content.addView(stateLabel)
        val importLine = line(content)
        codeField = field("桌面校验码", 64).apply {
            inputType = android.text.InputType.TYPE_CLASS_TEXT or android.text.InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        }
        importLine.addView(codeField, LinearLayout.LayoutParams(0, -2, 2f))
        importButton = button(importLine, if (online) "选择直读描述" else "导入并保留") {
            val code = codeField.text.toString().trim().lowercase(java.util.Locale.ROOT)
            if (!Regex("[0-9a-f]{64}").matches(code)) {
                status.text = "请输入可信桌面单独给出的 64 位校验码"
            } else {
                hideKeyboard(codeField)
                choose(if (online) ENDPOINT else BUNDLE, code)
            }
        }
        val controls = line(content)
        unlock = button(controls, "选择密钥") { choose(KEY, null) }
        lock = button(controls, "锁定") {
            invalidateWork()
            busy = false
            status.text = if (online) "已断开。重新连接需要密钥和存储授权" else "已锁定。重新查看需要密钥"
            update()
        }
        release = button(controls, if (online) "清除连接" else "释放缓存") {
            if (online) {
                invalidateWork()
                endpoint = null
                busy = false
                status.text = ""
                update()
            } else confirmRelease()
        }
        cancel = button(controls, "取消") {
            val hadJob = job != null
            invalidateWork()
            refresh(null, if (hadJob) "已取消" else "")
        }
        status = TextView(this).apply { accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE }
        content.addView(status)
        val query = line(content)
        search = field("搜索路径", 240)
        search.addTextChangedListener(object : TextWatcher {
            override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
            override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) { schedulePage() }
            override fun afterTextChanged(s: Editable?) {}
        })
        query.addView(search, LinearLayout.LayoutParams(0, -2, 2f))
        filter = Spinner(this).apply {
            contentDescription = if (online) "云端文件类型" else "离线文件类型"
            adapter = ArrayAdapter(this@OfflineActivity, android.R.layout.simple_spinner_dropdown_item, kinds)
            onItemSelectedListener = object : android.widget.AdapterView.OnItemSelectedListener {
                override fun onNothingSelected(parent: android.widget.AdapterView<*>?) {}
                override fun onItemSelected(parent: android.widget.AdapterView<*>?, view: View?, position: Int, id: Long) {
                    schedulePage()
                }
            }
        }
        query.addView(filter, LinearLayout.LayoutParams(0, -2, 1f))
        list = ListView(this).apply {
            setOnItemClickListener { _, _, position, _ -> rows.getOrNull(position)?.let { showFile(it) } }
            if (online) setOnItemLongClickListener { _, _, position, _ ->
                val row = rows.getOrNull(position) ?: return@setOnItemLongClickListener false
                confirmPin(row)
                true
            }
        }
        content.addView(list, LinearLayout.LayoutParams(-1, 0, 1f))
        val paging = line(content)
        previous = button(paging, "上一页") { page((start - PAGE).coerceAtLeast(0)) }
        following = button(paging, "下一页") { next?.let { page(it) } }
        setContentView(content)
        update()
    }

    private fun vertical() = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
    private fun line(parent: LinearLayout) = LinearLayout(this).also {
        it.gravity = Gravity.CENTER_VERTICAL
        parent.addView(it, LinearLayout.LayoutParams(-1, -2))
    }
    private fun button(parent: LinearLayout, title: String, action: () -> Unit) = Button(this).apply {
        text = title
        textSize = 13f
        setOnClickListener { action() }
        parent.addView(this, LinearLayout.LayoutParams(0, -2, 1f))
    }
    private fun field(hintText: String, max: Int) = EditText(this).apply {
        hint = hintText
        contentDescription = hintText
        isSingleLine = true
        isSaveEnabled = false
        importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
        filters = arrayOf(InputFilter.LengthFilter(max))
    }
    private fun hideKeyboard(view: View) {
        getSystemService(InputMethodManager::class.java).hideSoftInputFromWindow(view.windowToken, 0)
        view.clearFocus()
    }

    private fun update() {
        val unlocked = handle != 0L
        stateLabel.text = when {
            unlocked -> summary
            online && endpoint != null -> "已核验直读描述\n${endpoint?.endpoint}"
            online -> "请输入桌面校验码，再选择可信直读描述"
            pin != null -> "离线缓存已固定 · 已锁定"
            else -> "从系统文件选择器导入一个加密包"
        }
        importButton.isEnabled = !busy && !unlocked && (online || pin == null)
        codeField.isEnabled = importButton.isEnabled
        unlock.isEnabled = !busy && (if (online) endpoint != null else pin != null) && !unlocked
        lock.isEnabled = unlocked
        release.isEnabled = !busy && (if (online) endpoint != null else pin != null)
        cancel.isEnabled = job != null
        list.isEnabled = unlocked && !busy
        search.isEnabled = unlocked && !busy
        filter.isEnabled = unlocked && !busy
        previous.isEnabled = unlocked && !busy && !pageLoading && start > 0
        following.isEnabled = unlocked && !busy && !pageLoading && next != null
    }

    private fun invalidateWork() {
        ++epoch
        ++pageTicket
        main.removeCallbacks(searchChanged)
        job?.cancel()
        job = null
        dismissPreview()
        pinConfirmation?.dismiss()
        pinConfirmation = null
        login?.dismiss()
        login = null
        connecting?.close()
        connecting = null
        client?.close()
        client = null
        val old = handle
        handle = 0L
        if (old != 0L) {
            if (online) OnlineCore.close(old) else OfflineCore.close(old)
        }
        summary = ""
        search.text.clear()
        filter.setSelection(0)
        clearPage()
    }

    private fun dismissPreview() {
        val dialog = preview
        val cancel = cancelPreview
        preview = null
        cancelPreview = null
        cancel?.invoke()
        dialog?.dismiss()
    }

    private fun clearPage() {
        rows = emptyList()
        start = 0
        next = null
        pageLoading = false
        list.adapter = null
    }

    private fun choose(kind: Int, code: String?) {
        if (busy) return
        pickerCode = code
        try {
            startActivityForResult(Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = "*/*"
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }, kind)
        } catch (_: ActivityNotFoundException) {
            pickerCode = null
            status.text = "设备未安装系统文件选择器"
        }
    }

    @Deprecated("Android system picker callback")
    override fun onActivityResult(requestCode: Int, resultCode: Int, intent: Intent?) {
        super.onActivityResult(requestCode, resultCode, intent)
        if (requestCode !in setOf(BUNDLE, KEY, ENDPOINT)) return
        val code = pickerCode
        pickerCode = null
        val uri = intent?.data
        if (resultCode != RESULT_OK || uri == null) return
        if (requestCode != KEY && code == null) {
            status.text = "导入已中断。请重新输入可信校验码"
            return
        }
        pending = Pick(requestCode, uri, code)
        if (active) {
            val pick = pending
            pending = null
            refresh(pick)
        }
    }

    private fun refresh(pick: Pick?, notice: String = "") {
        if (online) {
            busy = false
            status.text = notice
            update()
            if (pick != null) {
                if (pick.kind == ENDPOINT) loadEndpoint(pick) else credentials(pick)
            }
            return
        }
        val current = ++epoch
        busy = true
        status.text = "正在读取离线缓存…"
        update()
        OfflineCache.queue.execute {
            try {
                cache.recover()
                val saved = cache.pinned()
                main.post {
                    if (!active || epoch != current) return@post
                    pin = saved
                    busy = false
                    status.text = notice
                    update()
                    if (pick != null) processPick(pick)
                }
            } catch (e: Exception) {
                finishFailure(current, e)
            }
        }
    }

    private fun processPick(pick: Pick) {
        val current = ++epoch
        val operation = OfflineCache.Job()
        val saved = pin
        job = operation
        busy = true
        status.text = if (pick.kind == BUNDLE) "正在复制并核验密文…" else "正在解锁恢复点…"
        update()
        OfflineCache.queue.execute {
            var opened = 0L
            try {
                operation.check()
                if (pick.kind == BUNDLE) {
                    val imported = cache.import(pick.uri, checkNotNull(pick.code), operation)
                    main.post {
                        if (!active || epoch != current) return@post
                        pin = imported
                        busy = false
                        job = null
                        status.text = "已核验并保留加密包。请选择单独保存的恢复密钥"
                        update()
                    }
                } else {
                    checkNotNull(saved) { "OFFLINE_CONTENT_MISSING" }
                    val key = cache.getKey(pick.uri, operation)
                    try {
                        operation.check()
                        opened = OfflineCore.open(saved.file.path, saved.code, key)
                    } finally {
                        key.fill(0)
                    }
                    operation.check()
                    val data = JSONObject(OfflineCore.summary(opened))
                    val caption = "恢复点 ${data.getString("point").take(8)} · " +
                        "${data.getInt("available_assets")}/${data.getInt("assets")} 个文件已缓存 · " +
                        Formatter.formatShortFileSize(this, data.getLong("bytes"))
                    val received = opened
                    // This callback owns the handle once queued, including
                    // closing it if the Activity pauses or is destroyed.
                    if (main.post {
                        if (!active || epoch != current) {
                            OfflineCore.close(received)
                            return@post
                        }
                        handle = received
                        summary = caption
                        busy = false
                        job = null
                        update()
                        page(0)
                    }) opened = 0L
                }
            } catch (e: Exception) {
                finishFailure(current, e)
            } catch (_: LinkageError) {
                finishFailure(current, IllegalStateException("UNSUPPORTED_SDK_API"))
            } finally {
                if (opened != 0L) OfflineCore.close(opened)
            }
        }
    }

    private fun loadEndpoint(pick: Pick) {
        val current = ++epoch
        val operation = OfflineCache.Job()
        job = operation
        busy = true
        status.text = "正在核验直读描述…"
        update()
        OfflineCache.queue.execute {
            try {
                val verified = HttpsPoint.Pin(cache.getPin(pick.uri, operation), checkNotNull(pick.code))
                operation.check()
                main.post {
                    if (!active || epoch != current) return@post
                    endpoint = verified
                    job = null
                    busy = false
                    status.text = "请核对服务地址，再选择恢复密钥"
                    update()
                }
            } catch (e: Exception) {
                finishFailure(current, e)
            } catch (_: LinkageError) {
                finishFailure(current, IllegalStateException("UNSUPPORTED_SDK_API"))
            }
        }
    }

    private fun credentials(pick: Pick) {
        val selected = endpoint ?: return
        val s3 = selected.plugin == "s3"
        val body = vertical().apply { setPadding(24, 12, 24, 12) }
        body.addView(TextView(this).apply {
            text = "${selected.endpoint}\n请使用仅允许读取此路径的存储授权。匿名读取时留空。"
        })
        val username = field(if (s3) "访问密钥 ID" else "用户名", 256).apply {
            inputType = android.text.InputType.TYPE_CLASS_TEXT or android.text.InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        }
        val password = field(if (s3) "访问密钥" else "密码", 1024).apply {
            inputType = android.text.InputType.TYPE_CLASS_TEXT or android.text.InputType.TYPE_TEXT_VARIATION_PASSWORD
        }
        val fallback = CheckBox(this).apply { text = "区间读取不可用时，允许本次连接整件下载，累计最多 8 MiB" }
        val issue = TextView(this).apply { accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE }
        body.addView(username)
        body.addView(password)
        body.addView(fallback)
        body.addView(issue)
        val dialog = AlertDialog.Builder(this).setTitle("存储授权")
            .setView(ScrollView(this).apply { addView(body) })
            .setNegativeButton("取消", null).setPositiveButton("连接", null).create()
        dialog.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        login = dialog
        dialog.setOnDismissListener {
            password.text.clear()
            username.text.clear()
            if (login === dialog) login = null
        }
        dialog.show()
        dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener {
            val chars = CharArray(password.length())
            password.text.getChars(0, chars.size, chars, 0)
            val input = try { Charsets.UTF_8.encode(CharBuffer.wrap(chars)) } finally { chars.fill('\u0000') }
            val secret = ByteArray(input.remaining())
            input.get(secret)
            if (input.hasArray()) input.array().fill(0)
            val connection = try {
                HttpsPoint(selected, username.text.toString(), secret, if (fallback.isChecked) HttpsPoint.WHOLE_MAX else 0)
            } catch (e: Exception) {
                issue.text = errorText(e)
                return@setOnClickListener
            } finally {
                secret.fill(0)
            }
            password.text.clear()
            hideKeyboard(password)
            dialog.dismiss()
            connect(pick.uri, connection)
        }
    }

    private fun connect(keyUri: Uri, connection: HttpsPoint) {
        val current = ++epoch
        val operation = OfflineCache.Job()
        job = operation
        connecting = connection
        busy = true
        status.text = "正在验证 HTTPS 恢复点并解锁目录…"
        update()
        OfflineCache.queue.execute {
            var opened = 0L
            var handedOff = false
            try {
                val key = cache.getKey(keyUri, operation)
                try { opened = connection.open(key) } finally { key.fill(0) }
                operation.check()
                val data = JSONObject(OnlineCore.summary(opened))
                val caption = "恢复点 ${data.getString("point").take(8)} · ${data.getInt("assets")} 个文件 · 云端直读\n长按一个文件可保留供离线查看"
                val received = opened
                handedOff = main.post {
                    if (!active || epoch != current) {
                        connection.close()
                        OnlineCore.close(received)
                        return@post
                    }
                    connecting = null
                    client = connection
                    handle = received
                    summary = caption
                    busy = false
                    job = null
                    update()
                    page(0)
                }
            } catch (e: Exception) {
                finishFailure(current, e)
            } catch (_: LinkageError) {
                finishFailure(current, IllegalStateException("UNSUPPORTED_SDK_API"))
            } finally {
                if (!handedOff) {
                    connection.close()
                    if (opened != 0L) OnlineCore.close(opened)
                }
            }
        }
    }

    private fun finishFailure(current: Long, e: Exception) {
        main.post {
            if (!active || epoch != current) return@post
            connecting?.close()
            connecting = null
            busy = false
            job = null
            status.text = errorText(e)
            update()
        }
    }

    private fun errorText(e: Exception): String = when {
        e is OperationCanceledException -> "已取消"
        e is SecurityException -> "系统未授权读取此文件"
        else -> when (e.message) {
            "OFFLINE_CODE_MISMATCH" -> "校验码不匹配。未保留此包"
            "OFFLINE_BUNDLE_LIMIT" -> "离线包超出 256 MiB 上限"
            "OFFLINE_FREE_SPACE" -> "空间不足。导入后需留出至少 32 MiB"
            "OFFLINE_ALREADY_PINNED" -> "已有固定缓存。请先明确释放旧包"
            "INVALID_RECOVERY_KEY", "WRONG_RECOVERY_KEY" -> "恢复密钥格式不正确，或不属于此库"
            "OFFLINE_CONTENT_MISSING" -> "这个文件未缓存，离线不可读"
            "ONLINE_PIN_MISMATCH" -> "校验码不匹配。未采用此描述"
            "INVALID_ONLINE_PIN", "UNSAFE_ENDPOINT" -> "直读描述格式错误，或存储地址不符合 HTTPS 安全要求"
            "ONLINE_DESCRIPTOR_LIMIT", "BODY_TOO_LARGE" -> "云端响应超出读取上限"
            "ONLINE_PIN_CHANGED" -> "远端恢复点与可信描述不匹配。请重新核对"
            "INVALID_CREDENTIAL" -> "授权格式不正确。匿名读取时两项都留空"
            "PERMISSION_REQUIRED" -> "存储服务拒绝访问。请检查读取权限"
            "NOT_FOUND" -> "存储服务中没有所需的对象"
            "RANGE_UNSUPPORTED", "RANGE_VERSION_UNAVAILABLE" -> "服务未提供可验证的区间读取"
            "WHOLE_OBJECT_LIMIT" -> "整件下载超出本次连接的 8 MiB 上限"
            "HTTPS_UNTRUSTED" -> "无法验证 HTTPS 证书或安全连接"
            "UNSAFE_REDIRECT" -> "已拒绝服务重定向。请使用服务的直接 HTTPS 地址"
            "RETRY_LATER", "RATE_LIMITED" -> "存储服务暂不可达或超时。请检查网络后重试"
            "VERSION_CHANGED", "PRECONDITION_FAILED", "INVALID_RANGE_RESPONSE", "INVALID_LENGTH", "SHORT_READ", "INVALID_RESPONSE" ->
                "云端响应与预期不符。请核对恢复点和存储服务"
            "UNSUPPORTED_SDK_API" -> "此安装包的核心版本不兼容"
            "GRANT_SCOPE_TOO_LARGE", "INVALID_GRANTED_ITEM" -> "恢复点文件名或数量超出预览上限"
            "INTEGRITY_FAILED", "STALE_PLAN", "INVALID_HEADER", "INVALID_VAULT_HEADER", "MANIFEST_AUTH_FAILED" ->
                "完整性检查失败。请重新核对可信恢复点"
            else -> "无法完成操作。请检查文件、空间和权限"
        }
    }

    private val searchChanged = Runnable { page(0) }
    private fun schedulePage() {
        if (handle == 0L) return
        ++pageTicket
        main.removeCallbacks(searchChanged)
        clearPage()
        update()
        main.postDelayed(searchChanged, 200)
    }

    private fun page(offset: Int) {
        if (!active || handle == 0L) return
        val session = handle
        val seq = ++pageTicket
        val text = search.text.toString()
        val kind = kinds.getOrElse(filter.selectedItemPosition) { kinds[0] }.takeUnless { it == kinds[0] }.orEmpty()
        clearPage()
        pageLoading = true
        update()
        OfflineCache.queue.execute {
            try {
                val data = JSONObject(
                    if (online) OnlineCore.page(session, text, kind, offset, PAGE)
                    else OfflineCore.page(session, text, kind, offset, PAGE)
                )
                val items = data.getJSONArray("items")
                val page = List(items.length()) { i ->
                    val row = items.getJSONObject(i)
                    Row(row.getString("asset"), row.getString("name"), row.getString("kind"),
                        row.getLong("size"), row.getBoolean("cached"))
                }
                main.post {
                    if (!active || session != handle || seq != pageTicket) return@post
                    rows = page
                    next = if (data.isNull("next")) null else data.getInt("next")
                    start = offset
                    list.adapter = ArrayAdapter(this, android.R.layout.simple_list_item_1, rows.map {
                        val availability = if (online) "云端" else if (it.cached) "已缓存" else "未缓存"
                        "${it.name}\n${it.kind} · $availability · ${Formatter.formatShortFileSize(this, it.size)}"
                    })
                    val mode = if (online) "HTTPS 只读" else "离线只读"
                    status.text = if (rows.isEmpty()) "没有匹配项" else "第 ${start + 1}–${start + rows.size} 项 · $mode"
                    pageLoading = false
                    update()
                }
            } catch (e: Exception) {
                main.post {
                    if (!active || session != handle || seq != pageTicket) return@post
                    pageLoading = false
                    status.text = errorText(e)
                    update()
                }
            }
        }
    }

    private fun confirmRelease() {
        val saved = pin ?: return
        AlertDialog.Builder(this).setTitle("释放离线缓存？")
            .setMessage("会删除这台设备的加密缓存。来源文件和恢复库保持原样。再次离线查看需要从云端保留文件或导入加密包。")
            .setNegativeButton("取消", null)
            .setPositiveButton("释放") { _, _ ->
                invalidateWork()
                val current = epoch
                busy = true
                update()
                OfflineCache.queue.execute {
                    try {
                        cache.evict(saved)
                        main.post {
                            if (active && epoch == current) refresh(null, "已释放此设备的离线缓存")
                        }
                    } catch (e: Exception) { finishFailure(current, e) }
                }
            }.show()
    }

    private fun confirmPin(row: Row) {
        if (!online || !active || busy || handle == 0L) return
        dismissPreview()
        val current = handle
        val dialog = AlertDialog.Builder(this).setTitle("保留供离线查看？")
            .setMessage("${row.name}\n将下载整个文件的密文，并保留此恢复点的加密目录。仅占用此设备的一个离线缓存位置。已有缓存时，请先明确释放。")
            .setNegativeButton("取消", null)
            .setPositiveButton("下载并保留") { _, _ ->
                if (active && handle == current && !busy) pinFile(row)
            }.create()
        pinConfirmation = dialog
        dialog.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        dialog.setOnDismissListener { if (pinConfirmation === dialog) pinConfirmation = null }
        dialog.show()
    }

    private fun pinFile(row: Row) {
        val connection = client ?: return
        val session = handle.takeIf { it != 0L } ?: return
        val current = ++epoch
        val operation = OfflineCache.Job()
        ++pageTicket
        main.removeCallbacks(searchChanged)
        pageLoading = false
        job = operation
        busy = true
        status.text = "正在下载加密内容…"
        update()
        OfflineCache.queue.execute {
            try {
                operation.check()
                check(cache.pinned() == null) { "OFFLINE_ALREADY_PINNED" }
                val descriptor = OnlineCore.offlineDescriptor(session, row.asset)
                connection.file(session, row.asset).use { remote ->
                    cache.pinRemote(descriptor, remote, operation) { bytes, total ->
                        main.post {
                            if (!active || epoch != current) return@post
                            status.text = if (bytes == total) "正在核验加密缓存…"
                            else "正在下载加密内容 ${bytes * 100 / total}%"
                        }
                    }
                }
                main.post {
                    if (!active || epoch != current) return@post
                    busy = false
                    job = null
                    status.text = "已保留加密文件。返回主页面的「离线恢复点」可以解锁查看"
                    update()
                }
            } catch (e: Exception) {
                finishFailure(current, e)
            } catch (_: LinkageError) {
                finishFailure(current, IllegalStateException("UNSUPPORTED_SDK_API"))
            }
        }
    }

    private fun showFile(row: Row) {
        if (!online && !row.cached) {
            status.text = "这个文件未缓存，离线不可读"
            return
        }
        val session = handle
        if (session == 0L || busy) return
        val ext = row.name.substringAfterLast('.', "").lowercase(java.util.Locale.ROOT)
        val media = row.kind == "视频" || row.kind == "音频"
        val inline = ext in setOf("txt", "md", "csv", "log") || row.kind == "图片"
        if (!media && !inline) {
            status.text = if (online) "该格式暂无应用内预览。长按条目可保留加密缓存"
            else "该格式暂无应用内预览。可从桌面恢复工具另存"
            return
        }
        val remote = if (online) {
            try { checkNotNull(client).file(session, row.asset) } catch (e: Exception) {
                status.text = errorText(e)
                return
            }
        } else null
        val read: (Long, Int) -> ByteArray = if (remote != null) remote::read
            else { off, len -> OfflineCore.read(session, row.asset, off, len) }
        when {
            media -> showMedia(row, session, read, remote)
            inline -> showInline(row, session, row.kind == "图片", read, remote)
        }
    }

    private fun dialog(row: Row, content: View, cancel: () -> Unit): AlertDialog {
        dismissPreview()
        val builder = AlertDialog.Builder(this).setTitle(row.name)
            .setView(content).setNegativeButton("关闭", null)
        if (online) builder.setPositiveButton("离线保留") { _, _ -> confirmPin(row) }
        val dialog = builder.create()
        dialog.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        dialog.setOnDismissListener {
            cancel()
            if (preview === dialog) {
                preview = null
                cancelPreview = null
            }
        }
        preview = dialog
        cancelPreview = cancel
        dialog.show()
        return dialog
    }

    private fun showInline(row: Row, session: Long, image: Boolean,
                           read: (Long, Int) -> ByteArray, remote: HttpsPoint.RemoteFile?) {
        val body = vertical()
        val label = TextView(this).apply { text = "正在验证并读取…"; setPadding(16, 8, 16, 8) }
        val picture = ImageView(this).apply { adjustViewBounds = true; contentDescription = if (online) "云端图片预览" else "离线图片预览" }
        body.addView(label)
        if (image) body.addView(picture)
        val dialog = dialog(row, ScrollView(this).apply { addView(body) }) {
            remote?.close()
            picture.setImageDrawable(null)
            label.text = ""
        }
        OfflineCache.queue.execute {
            var decoded: Bitmap? = null
            var content: String? = null
            var error: String? = null
            try {
                if (image) {
                    OfflineMedia(row.size, read).use { source ->
                        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
                        BitmapFactory.decodeStream(source.stream(), null, bounds)
                        check(bounds.outWidth > 0 && bounds.outHeight > 0) { "INVALID_IMAGE" }
                        val opts = BitmapFactory.Options().apply {
                            var sample = 1
                            while (maxOf(bounds.outWidth, bounds.outHeight) / sample > 1600) sample *= 2
                            inSampleSize = sample
                        }
                        decoded = BitmapFactory.decodeStream(source.stream(), null, opts)
                            ?: error("INVALID_IMAGE")
                    }
                } else {
                    val bytes = read(0, TEXT_LIMIT)
                    try { content = bytes.toString(Charsets.UTF_8) } finally { bytes.fill(0) }
                }
            } catch (e: Exception) {
                val failure = (e.cause as? Exception) ?: e
                error = if (failure.message == "INVALID_IMAGE") "无法预览此图片" else errorText(failure)
            } finally {
                remote?.close()
            }
            main.post {
                if (preview !== dialog || !active || handle != session) {
                    decoded?.recycle()
                    return@post
                }
                if (error != null) label.text = error
                else if (image) {
                    picture.setImageBitmap(decoded)
                    label.text = if (online) "云端 · 只读预览" else "已缓存 · 只读预览"
                } else {
                    label.text = (content ?: "") + if (row.size > TEXT_LIMIT) "\n\n仅显示前 32 KiB" else ""
                }
            }
        }
    }

    private fun showMedia(row: Row, session: Long,
                          read: (Long, Int) -> ByteArray, remote: HttpsPoint.RemoteFile?) {
        val body = vertical()
        val label = TextView(this).apply { text = "正在准备播放器…" }
        val positionLabel = TextView(this).apply { visibility = View.GONE }
        val seeker = SeekBar(this).apply {
            contentDescription = "播放进度"
            max = 1000
            isEnabled = false
        }
        val controls = line(body)
        var ready = false
        var failed = false
        val source = OfflineMedia(row.size, read)
        val player = MediaPlayer()
        var ticker: Runnable? = null
        fun stopMedia() {
            if (failed) return
            failed = true
            ready = false
            source.cancel()
            remote?.close()
            ticker?.let(main::removeCallbacks)
            mediaCleanup.execute {
                try { player.release() } finally { source.close() }
            }
        }
        fun showMediaError() {
            label.text = source.failure?.let(::errorText)
                ?: "无法播放此媒体。请检查文件格式和完整性"
            positionLabel.visibility = View.GONE
            seeker.isEnabled = false
        }
        val play = button(controls, "播放") {
            runCatching {
                if (player.isPlaying) player.pause() else player.start()
            }.onFailure { stopMedia(); showMediaError() }
        }.apply { isEnabled = false }
        body.addView(label)
        if (row.kind == "视频") {
            val surface = SurfaceView(this)
            body.addView(surface, LinearLayout.LayoutParams(-1, (160 * resources.displayMetrics.density).toInt()))
            surface.holder.addCallback(object : SurfaceHolder.Callback {
                override fun surfaceCreated(holder: SurfaceHolder) { if (!failed) runCatching { player.setDisplay(holder) } }
                override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {}
                override fun surfaceDestroyed(holder: SurfaceHolder) {}
            })
        }
        body.addView(seeker)
        body.addView(positionLabel)
        val dialog = dialog(row, body, ::stopMedia)
        val updatePosition = object : Runnable {
            override fun run() {
                if (!ready || failed || preview !== dialog || handle != session) return
                runCatching {
                    val duration = player.duration
                    if (duration > 0 && !seeker.isPressed) {
                        val position = player.currentPosition
                        seeker.progress = (1000L * position / duration).toInt()
                        positionLabel.text = "播放位置：${position / 1000} 秒 / ${duration / 1000} 秒"
                    }
                    play.text = if (player.isPlaying) "暂停" else "播放"
                }
                main.postDelayed(this, 250)
            }
        }
        ticker = updatePosition
        fun failMedia() {
            if (failed) return
            stopMedia()
            play.isEnabled = false
            showMediaError()
        }
        seeker.setOnSeekBarChangeListener(object : SeekBar.OnSeekBarChangeListener {
            override fun onProgressChanged(view: SeekBar, progress: Int, fromUser: Boolean) {}
            override fun onStartTrackingTouch(view: SeekBar) {}
            override fun onStopTrackingTouch(view: SeekBar) {
                if (!ready || failed) return
                runCatching { player.seekTo(player.duration.toLong() * view.progress / 1000, MediaPlayer.SEEK_CLOSEST) }
                    .onFailure { failMedia() }
            }
        })
        try {
            player.setOnErrorListener { _, _, _ -> failMedia(); true }
            player.setOnPreparedListener {
                if (preview !== dialog || handle != session || failed) return@setOnPreparedListener
                ready = true
                play.isEnabled = true
                seeker.isEnabled = it.duration > 0
                positionLabel.visibility = if (it.duration > 0) View.VISIBLE else View.GONE
                label.text = if (online) "云端 · 可播放" else "已缓存 · 可播放"
                main.post(updatePosition)
            }
            player.setDataSource(source)
            player.prepareAsync()
        } catch (_: Exception) {
            failMedia()
        }
    }

    companion object {
        const val ONLINE = "pfs.HTTPS_POINT"
        private const val BUNDLE = 201
        private const val KEY = 202
        private const val ENDPOINT = 203
        private const val PAGE = 30
        private const val TEXT_LIMIT = 32 * 1024
        private val mediaCleanup = java.util.concurrent.Executors.newCachedThreadPool()
    }
}
