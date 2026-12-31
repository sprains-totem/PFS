package org.pfs.mobile

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.Intent
import android.database.ContentObserver
import android.net.Uri
import android.os.Bundle
import android.os.CancellationSignal
import android.os.Handler
import android.os.Looper
import android.os.OperationCanceledException
import android.view.View
import android.view.WindowInsets
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.Spinner
import android.widget.TextView
import android.text.Editable
import android.text.TextWatcher
import org.json.JSONObject
import java.util.concurrent.Executors

class MainActivity : Activity() {
    private lateinit var grants: AuthorizedSources
    private val prefs by lazy { getSharedPreferences("scope", MODE_PRIVATE) }
    private val worker = Executors.newSingleThreadExecutor()
    private val canceller = Executors.newSingleThreadExecutor()
    private val main = Handler(Looper.getMainLooper())
    private var scope: Scope? = null
    private val parents = ArrayDeque<Scope.Tree>()
    private var active = false
    private var watching = false
    private var generation = 0L
    private var ticket = 0L
    private var cancellation: CancellationSignal? = null
    private var observedGrant: GrantSnapshot? = null
    // Only the executor may read or replace the native handle.
    private var nativeIndex = 0L
    private var indexGeneration = 0L

    private lateinit var status: TextView
    private lateinit var sourceLabel: TextView
    private lateinit var list: ListView
    private lateinit var search: EditText
    private lateinit var filter: Spinner
    private lateinit var stop: Button
    private lateinit var previous: Button
    private lateinit var next: Button
    private lateinit var up: Button
    private lateinit var forget: Button
    private var result = emptyList<Row>()
    private var offset = 0
    private var nextOffset: Int? = null
    private var ready = false

    private val sourceChanged = Runnable { if (active) reload() }
    private val searchChanged = Runnable { if (ready && active) renderPage(0) }
    private val observer = object : ContentObserver(main) {
        override fun onChange(selfChange: Boolean) {
            if (!active) return
            reset("来源已变化，正在重新读取")
            main.removeCallbacks(sourceChanged)
            main.postDelayed(sourceChanged, 250)
        }
    }

    private data class Row(val uri: Uri, val name: String, val mime: String,
                           val kind: String, val size: Long?, val folder: Boolean)
    private val kinds = arrayOf("全部类型", "文件夹", "图片", "视频", "音频", "文档", "压缩包", "其他")

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        if (android.os.Build.VERSION.SDK_INT >= 33) setRecentsScreenshotEnabled(false)
        grants = AuthorizedSources(applicationContext)
        scope = when (prefs.getString("selected", null)) {
            "media" -> Scope.Media
            else -> savedTree()
        }
        buildUi()
    }

    private fun savedTree(): Scope.Tree? = prefs.getString("tree", null)?.let {
        runCatching { grants.restore(Uri.parse(it)) }.getOrNull()
    }

    private fun buildUi() {
        val content = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        val pad = (12 * resources.displayMetrics.density).toInt()
        content.setPadding(pad, pad, pad, pad)
        content.setOnApplyWindowInsetsListener { view, insets ->
            if (android.os.Build.VERSION.SDK_INT >= 30) {
                val b = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
                view.setPadding(pad + b.left, pad + b.top, pad + b.right, pad + b.bottom)
            }
            insets
        }
        content.addView(TextView(this).apply { text = "PFS 个人数据空间"; textSize = 22f })
        sourceLabel = TextView(this).apply { textSize = 16f }
        content.addView(sourceLabel)
        val sourceButtons = line(content)
        button(sourceButtons, "选择文件夹") { selectFolder() }
        button(sourceButtons, "照片与视频") { selectMedia() }
        button(sourceButtons, "离线恢复点") { startActivity(Intent(this, OfflineActivity::class.java)) }
        button(sourceButtons, "导入队列") { startActivity(Intent(this, ImportActivity::class.java)) }
        val controls = line(content)
        button(controls, "云端直读") {
            startActivity(Intent(this, OfflineActivity::class.java).putExtra(OfflineActivity.ONLINE, true))
        }
        up = button(controls, "返回上层") { backFolder() }
        button(controls, "刷新") { reload() }
        stop = button(controls, "取消读取") {
            stopWatching()
            reset("已取消。点按刷新可重新读取")
        }
        forget = button(controls, "断开文件夹") { forgetTree() }
        val searchControls = line(content)
        search = EditText(this).apply {
            hint = "搜索文件名"
            contentDescription = "搜索文件名"
            isSingleLine = true
            filters = arrayOf(android.text.InputFilter.LengthFilter(240))
            addTextChangedListener(object : TextWatcher {
                override fun beforeTextChanged(s: CharSequence?, start: Int, count: Int, after: Int) {}
                override fun onTextChanged(s: CharSequence?, start: Int, before: Int, count: Int) { scheduleSearch() }
                override fun afterTextChanged(s: Editable?) {}
            })
        }
        searchControls.addView(search, LinearLayout.LayoutParams(0, -2, 2f))
        filter = Spinner(this).apply {
            contentDescription = "类型"
            adapter = ArrayAdapter(this@MainActivity, android.R.layout.simple_spinner_dropdown_item, kinds)
            onItemSelectedListener = object : android.widget.AdapterView.OnItemSelectedListener {
                override fun onNothingSelected(parent: android.widget.AdapterView<*>?) {}
                override fun onItemSelected(parent: android.widget.AdapterView<*>?, view: View?, position: Int, id: Long) {
                    scheduleSearch()
                }
            }
        }
        searchControls.addView(filter, LinearLayout.LayoutParams(0, -2, 1f))
        status = TextView(this).apply { accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE }
        content.addView(status)
        list = ListView(this).apply {
            setOnItemClickListener { _, _, position, _ -> result.getOrNull(position)?.let { open(it) } }
        }
        content.addView(list, LinearLayout.LayoutParams(-1, 0, 1f))
        val paging = line(content)
        previous = button(paging, "上一页") { renderPage((offset - PAGE).coerceAtLeast(0)) }
        next = button(paging, "下一页") { nextOffset?.let { renderPage(it) } }
        setContentView(content)
        clearRows()
    }

    private fun line(parent: LinearLayout) = LinearLayout(this).also {
        it.orientation = LinearLayout.HORIZONTAL
        parent.addView(it, LinearLayout.LayoutParams(-1, -2))
    }
    private fun button(parent: LinearLayout, title: String, action: () -> Unit) = Button(this).apply {
        text = title
        textSize = 13f
        setOnClickListener { action() }
        parent.addView(this, LinearLayout.LayoutParams(0, -2, 1f))
    }

    override fun onResume() {
        super.onResume()
        active = true
        reload()
    }
    override fun onPause() {
        active = false
        stopWatching()
        reset("")
        super.onPause()
    }
    override fun onDestroy() {
        main.removeCallbacksAndMessages(null)
        worker.shutdown()
        canceller.shutdown()
        super.onDestroy()
    }

    private fun selectFolder() {
        try {
            startActivityForResult(Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).apply {
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION)
            }, TREE_REQUEST)
        } catch (_: ActivityNotFoundException) {
            status.text = "设备未安装系统文件选择器"
        }
    }

    @Deprecated("Android system picker callback")
    override fun onActivityResult(request: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(request, resultCode, data)
        if (request != TREE_REQUEST || resultCode != RESULT_OK) return
        val uri = data?.data ?: return
        val old = savedTree()
        try {
            val tree = grants.remember(uri)
            if (!prefs.edit().putString("tree", uri.toString()).putString("selected", "tree").commit()) {
                if (old?.root != uri) grants.forget(uri)
                reset("无法保存文件夹授权")
                return
            }
            scope = tree
            parents.clear()
            if (old != null && old.root != uri) runCatching { grants.forget(old.root) }
            if (active) reload()
        } catch (_: SecurityException) {
            reset("系统未授予此文件夹的持续读取权限")
        } catch (_: IllegalArgumentException) {
            reset("系统未返回可读取的文件夹")
        }
    }

    private fun selectMedia() {
        scope = Scope.Media
        parents.clear()
        prefs.edit().putString("selected", "media").apply()
        if (grants.mediaAccess() != MediaAccess.FULL) {
            stopWatching()
            reset("等待系统媒体授权")
            requestPermissions(grants.mediaPermissions(), MEDIA_REQUEST)
        } else reload()
    }

    @Deprecated("Android permission callback")
    override fun onRequestPermissionsResult(request: Int, names: Array<out String>, results: IntArray) {
        super.onRequestPermissionsResult(request, names, results)
        if (request == MEDIA_REQUEST && active) reload()
    }

    private fun forgetTree() {
        val tree = savedTree() ?: return
        reset("正在断开文件夹")
        stopWatching()
        try {
            grants.forget(tree.root)
            if (!prefs.edit().remove("tree").commit()) {
                status.text = "授权已撤回，未能清除本机记录"
            }
        } catch (_: SecurityException) {
            // The provider may have removed the grant during the request.
            prefs.edit().remove("tree").apply()
        }
        if (scope is Scope.Tree) scope = null
        parents.clear()
        reload()
    }

    private fun stopWatching() {
        if (watching) contentResolver.unregisterContentObserver(observer)
        watching = false
    }

    private fun reset(message: String): Long {
        main.removeCallbacks(sourceChanged)
        main.removeCallbacks(searchChanged)
        generation += 1
        ticket += 1
        // Invalidation is immediate even if the provider is slow to acknowledge cancellation.
        cancellation?.let { signal -> canceller.execute { signal.cancel() } }
        cancellation = null
        observedGrant = null
        ready = false
        val epoch = generation
        worker.execute {
            if (nativeIndex != 0L) Core.close(nativeIndex)
            nativeIndex = 0L
            indexGeneration = epoch
        }
        clearRows()
        status.text = message
        stop.isEnabled = false
        return epoch
    }

    private fun reload() {
        if (!active) return
        stopWatching()
        val epoch = reset("正在读取已授权内容…")
        val current = scope
        up.isEnabled = parents.isNotEmpty()
        forget.isEnabled = savedTree() != null
        sourceLabel.text = when (current) {
            null -> "本机浏览 · 只读"
            is Scope.Tree -> current.title
            Scope.Media -> when (grants.mediaAccess()) {
                MediaAccess.NONE -> "照片与视频 · 未授权"
                MediaAccess.PARTIAL -> "照片与视频 · 仅系统允许的部分"
                MediaAccess.FULL -> "照片与视频 · 已授权"
            }
        }
        if (current == null) {
            status.text = "请选择文件夹，或授权查看照片与视频"
            return
        }
        val authorized = grants.snapshot(current)
        if (authorized == null) {
            status.text = permissionMessage(current)
            return
        }
        for (uri in grants.watchUris(current)) {
            runCatching { contentResolver.registerContentObserver(uri, true, observer) }
                .onSuccess { watching = true }
        }
        val cancel = CancellationSignal()
        cancellation = cancel
        observedGrant = authorized
        stop.isEnabled = true
        worker.execute {
            var handle = 0L
            try {
                cancel.throwIfCanceled()
                val description = JSONObject(Core.describe())
                check(description.getInt("sdk_api") == 1) { "UNSUPPORTED_SDK_API" }
                handle = Core.create()
                grants.read(current, authorized, handle, cancel)
                cancel.throwIfCanceled()
                nativeIndex = handle
                indexGeneration = epoch
                handle = 0L
                main.post {
                    if (generation != epoch || !active) return@post
                    stop.isEnabled = false
                    cancellation = null
                    ready = true
                    renderPage(0)
                }
            } catch (_: OperationCanceledException) {
                // reset() clears UI and advances the epoch before cancelling.
            } catch (e: Exception) {
                main.post {
                    if (generation == epoch && active) {
                        if (e.message == "GRANT_CHANGED") reload()
                        else reset(readFailure(e, current))
                    }
                }
            } catch (_: LinkageError) {
                main.post {
                    if (generation == epoch && active) reset("此安装包缺少兼容的 Rust 核心")
                }
            } finally {
                if (handle != 0L) Core.close(handle)
            }
        }
    }

    private fun permissionMessage(current: Scope) = when (current) {
        is Scope.Tree -> "文件夹已无读取权限。请重新选择文件夹"
        Scope.Media -> "媒体访问已暂停。请重新授权"
    }
    private fun readFailure(e: Exception, current: Scope): String = when {
        e is SecurityException -> permissionMessage(current)
        e.message == "GRANT_SCOPE_TOO_LARGE" -> "当前范围的文件数或名称过多。请选择较小的范围"
        e.message == "UNSUPPORTED_SDK_API" -> "此安装包的核心版本不兼容"
        e.message == "SOURCE_LOADING" -> "系统来源仍在准备内容。请稍后刷新"
        else -> "未能读取此范围。请检查权限、连接或重新选择来源"
    }

    private fun clearRows() {
        result = emptyList()
        list.adapter = null
        previous.isEnabled = false
        next.isEnabled = false
    }

    private fun scheduleSearch() {
        if (!ready) return
        ticket += 1
        clearRows()
        main.removeCallbacks(searchChanged)
        main.postDelayed(searchChanged, 200)
    }

    private fun renderPage(start: Int) {
        val current = scope ?: return
        if (!ready || !active) return
        val authorized = observedGrant ?: return
        if (grants.snapshot(current) != authorized) {
            reload()
            return
        }
        val epoch = generation
        val seq = ++ticket
        val text = search.text.toString()
        val kind = kinds.getOrNull(filter.selectedItemPosition)?.takeUnless { it == kinds[0] }.orEmpty()
        clearRows()
        worker.execute {
            try {
                if (indexGeneration != epoch || nativeIndex == 0L) return@execute
                val json = JSONObject(Core.page(nativeIndex, text, kind, start, PAGE))
                val items = json.getJSONArray("items")
                val rows = List(items.length()) { i ->
                    val it = items.getJSONObject(i)
                    Row(Uri.parse(it.getString("id")), it.getString("name"), it.getString("mime"),
                        it.getString("kind"), if (it.isNull("size")) null else it.getLong("size"),
                        it.getBoolean("directory"))
                }
                val more = if (json.isNull("next")) null else json.getInt("next")
                main.post {
                    if (generation != epoch || ticket != seq || !active) return@post
                    if (grants.snapshot(current) != authorized) {
                        reload()
                        return@post
                    }
                    result = rows
                    nextOffset = more
                    offset = start
                    list.adapter = ArrayAdapter(this, android.R.layout.simple_list_item_1, rows.map {
                        val size = it.size?.let { n -> android.text.format.Formatter.formatShortFileSize(this, n) }
                        "${it.name}\n${it.kind}" + if (size != null && !it.folder) " · $size" else ""
                    })
                    status.text = if (rows.isEmpty()) "当前授权范围内没有匹配项"
                        else "第 ${offset + 1}–${offset + rows.size} 项 · 只读"
                    previous.isEnabled = start > 0
                    next.isEnabled = more != null
                }
            } catch (e: Exception) {
                main.post {
                    if (generation == epoch && ticket == seq && active) reset(readFailure(e, current))
                }
            }
        }
    }

    private fun open(row: Row) {
        val current = scope ?: return
        val authorized = observedGrant ?: return
        if (grants.snapshot(current) != authorized) {
            reload()
            return
        }
        if (row.folder && current is Scope.Tree) {
            parents.addLast(current)
            scope = current.copy(folder = row.uri, title = row.name)
            search.setText("")
            filter.setSelection(0)
            reload()
            return
        }
        try {
            val mime = row.mime.takeIf { it.contains('/') } ?: "application/octet-stream"
            startActivity(Intent(Intent.ACTION_VIEW).apply {
                setDataAndType(row.uri, mime)
                clipData = ClipData.newRawUri("", row.uri)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            })
        } catch (_: ActivityNotFoundException) {
            status.text = "未安装可打开此格式的应用"
        } catch (_: SecurityException) {
            reload()
        }
    }

    private fun backFolder() {
        val parent = parents.removeLastOrNull() ?: return
        scope = parent
        search.setText("")
        filter.setSelection(0)
        reload()
    }

    companion object {
        private const val PAGE = 30
        private const val TREE_REQUEST = 100
        private const val MEDIA_REQUEST = 101
    }
}
