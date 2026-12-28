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
import android.widget.EditText
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.ScrollView
import android.widget.SeekBar
import android.widget.Spinner
import android.widget.TextView
import org.json.JSONObject

class OfflineActivity : Activity() {
    private data class Row(val asset: String, val name: String, val kind: String, val size: Long, val cached: Boolean)
    private data class Pick(val kind: Int, val uri: Uri, val code: String?)
    private lateinit var cache: OfflineCache
    private val main = Handler(Looper.getMainLooper())
    private var pin: OfflineCache.Pin? = null
    private var job: OfflineCache.Job? = null
    private var pending: Pick? = null
    private var pickerCode: String? = null
    private var active = false
    private var busy = true
    private var epoch = 0L
    private var handle = 0L
    private var summary = ""
    private var preview: AlertDialog? = null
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
        header.addView(TextView(this).apply { text = "离线恢复点"; textSize = 22f }, LinearLayout.LayoutParams(0, -2, 2f))
        button(header, "关闭") { finish() }
        stateLabel = TextView(this)
        content.addView(stateLabel)
        val importLine = line(content)
        codeField = field("桌面校验码", 64).apply {
            inputType = android.text.InputType.TYPE_CLASS_TEXT or android.text.InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        }
        importLine.addView(codeField, LinearLayout.LayoutParams(0, -2, 2f))
        importButton = button(importLine, "导入并保留") {
            val code = codeField.text.toString().trim().lowercase(java.util.Locale.ROOT)
            if (!Regex("[0-9a-f]{64}").matches(code)) {
                status.text = "请输入可信桌面单独给出的 64 位校验码"
            } else {
                hideKeyboard(codeField)
                choose(BUNDLE, code)
            }
        }
        val controls = line(content)
        unlock = button(controls, "选择密钥") { choose(KEY, null) }
        lock = button(controls, "锁定") {
            invalidateWork()
            busy = false
            status.text = "已锁定。重新查看需要密钥"
            update()
        }
        release = button(controls, "释放缓存") { confirmRelease() }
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
            contentDescription = "离线文件类型"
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
            pin != null -> "离线缓存已固定 · 已锁定"
            else -> "从系统文件选择器导入一个加密包"
        }
        importButton.isEnabled = !busy && pin == null
        codeField.isEnabled = importButton.isEnabled
        unlock.isEnabled = !busy && pin != null && !unlocked
        lock.isEnabled = unlocked
        release.isEnabled = !busy && pin != null
        cancel.isEnabled = job != null
        search.isEnabled = unlocked
        filter.isEnabled = unlocked
        previous.isEnabled = unlocked && !pageLoading && start > 0
        following.isEnabled = unlocked && !pageLoading && next != null
    }

    private fun invalidateWork() {
        ++epoch
        ++pageTicket
        main.removeCallbacks(searchChanged)
        job?.cancel()
        job = null
        val old = handle
        handle = 0L
        preview?.dismiss()
        preview = null
        if (old != 0L) OfflineCore.close(old)
        summary = ""
        search.text.clear()
        filter.setSelection(0)
        clearPage()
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
        if (requestCode != BUNDLE && requestCode != KEY) return
        val code = pickerCode
        pickerCode = null
        val uri = intent?.data
        if (resultCode != RESULT_OK || uri == null) return
        if (requestCode == BUNDLE && code == null) {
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

    private fun finishFailure(current: Long, e: Exception) {
        main.post {
            if (!active || epoch != current) return@post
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
            "UNSUPPORTED_SDK_API" -> "此安装包的核心版本不兼容"
            "GRANT_SCOPE_TOO_LARGE", "INVALID_GRANTED_ITEM" -> "恢复点文件名或数量超出预览上限"
            "INTEGRITY_FAILED", "STALE_PLAN", "INVALID_HEADER", "MANIFEST_AUTH_FAILED" -> "完整性检查失败。请重新导出可信包"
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
                val data = JSONObject(OfflineCore.page(session, text, kind, offset, PAGE))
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
                        val availability = if (it.cached) "已缓存" else "未缓存"
                        "${it.name}\n${it.kind} · $availability · ${Formatter.formatShortFileSize(this, it.size)}"
                    })
                    status.text = if (rows.isEmpty()) "没有匹配项" else "第 ${start + 1}–${start + rows.size} 项 · 离线只读"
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
            .setMessage("会删除这台设备的加密缓存。来源文件和恢复库保持原样。再次离线查看需要重新导入。")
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

    private fun showFile(row: Row) {
        if (!row.cached) {
            status.text = "这个文件未缓存，离线不可读"
            return
        }
        val session = handle
        if (session == 0L) return
        val ext = row.name.substringAfterLast('.', "").lowercase(java.util.Locale.ROOT)
        when {
            row.kind == "视频" || row.kind == "音频" -> showMedia(row, session)
            ext in setOf("txt", "md", "csv", "log") || row.kind == "图片" -> showInline(row, session, row.kind == "图片")
            else -> status.text = "该格式暂无应用内预览。可从桌面恢复工具另存"
        }
    }

    private fun dialog(row: Row, content: View): AlertDialog {
        val dialog = AlertDialog.Builder(this).setTitle(row.name)
            .setView(content).setNegativeButton("关闭", null).create()
        dialog.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        preview = dialog
        dialog.show()
        return dialog
    }

    private fun showInline(row: Row, session: Long, image: Boolean) {
        val body = vertical()
        val label = TextView(this).apply { text = "正在验证并读取…"; setPadding(16, 8, 16, 8) }
        val picture = ImageView(this).apply { adjustViewBounds = true; contentDescription = "离线图片预览" }
        body.addView(label)
        if (image) body.addView(picture)
        val dialog = dialog(row, ScrollView(this).apply { addView(body) })
        var bitmap: Bitmap? = null
        dialog.setOnDismissListener {
            if (preview === dialog) preview = null
            picture.setImageDrawable(null)
            // The decoder and UI may still be drawing previously supplied pixels.
            bitmap = null
            label.text = ""
        }
        OfflineCache.queue.execute {
            var decoded: Bitmap? = null
            var content: String? = null
            var error: String? = null
            try {
                if (image) {
                    OfflineMedia(session, row.asset, row.size).use { source ->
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
                    val bytes = OfflineCore.read(session, row.asset, 0, TEXT_LIMIT)
                    try { content = bytes.toString(Charsets.UTF_8) } finally { bytes.fill(0) }
                }
            } catch (e: Exception) {
                error = if (e.message == "INVALID_IMAGE") "无法预览此图片" else errorText(e)
            }
            main.post {
                if (preview !== dialog || !active || handle != session) {
                    decoded?.recycle()
                    return@post
                }
                if (error != null) label.text = error
                else if (image) {
                    bitmap = decoded
                    picture.setImageBitmap(bitmap)
                    label.text = "已缓存 · 只读预览"
                } else {
                    label.text = (content ?: "") + if (row.size > TEXT_LIMIT) "\n\n仅显示前 32 KiB" else ""
                }
            }
        }
    }

    private fun showMedia(row: Row, session: Long) {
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
        val source = OfflineMedia(session, row.asset, row.size)
        val player = MediaPlayer()
        val play = button(controls, "播放") {
            runCatching {
                if (player.isPlaying) player.pause() else player.start()
            }.onFailure { status.text = "此媒体无法播放" }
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
        val dialog = dialog(row, body)
        val ticker = object : Runnable {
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
        fun failMedia() {
            failed = true
            ready = false
            seeker.isEnabled = false
            play.isEnabled = false
            source.close()
            label.text = "无法播放此媒体。可能是格式不支持或缓存校验失败"
            positionLabel.visibility = View.GONE
        }
        dialog.setOnDismissListener {
            failed = true
            main.removeCallbacks(ticker)
            runCatching { player.release() }
            source.close()
            if (preview === dialog) preview = null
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
                label.text = "已缓存 · 可播放"
                main.post(ticker)
            }
            player.setDataSource(source)
            player.prepareAsync()
        } catch (_: Exception) {
            failMedia()
        }
    }

    companion object {
        private const val BUNDLE = 201
        private const val KEY = 202
        private const val PAGE = 30
        private const val TEXT_LIMIT = 32 * 1024
    }
}
