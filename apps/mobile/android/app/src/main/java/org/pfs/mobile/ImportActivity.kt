package org.pfs.mobile

import android.app.Activity
import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.os.OperationCanceledException
import android.view.View
import android.view.WindowInsets
import android.view.WindowManager
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.TextView

class ImportActivity : Activity() {
    private lateinit var queue: ImportQueue
    private lateinit var status: TextView
    private lateinit var list: ListView
    private lateinit var choose: Button
    private lateinit var cancel: Button
    private var jobs = emptyList<ImportQueue.Job>()
    private var pendingExport: String? = null
    private var work: OfflineCache.Job? = null
    private var dialog: AlertDialog? = null
    private var visible = false
    private var pick: Pair<Int, Uri>? = null

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        queue = ImportQueue(applicationContext)
        pendingExport = state?.getString(EXPORT_ID)
        val root = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        val pad = (12 * resources.displayMetrics.density).toInt()
        root.setPadding(pad, pad, pad, pad)
        root.setOnApplyWindowInsetsListener { v, insets ->
            if (android.os.Build.VERSION.SDK_INT >= 30) {
                val b = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
                v.setPadding(pad + b.left, pad + b.top, pad + b.right, pad + b.bottom)
            }
            insets
        }
        root.addView(TextView(this).apply { text = "导入队列"; textSize = 22f })
        root.addView(TextView(this).apply {
            text = "仅本机 · 选择文档会在应用私有目录保留原始副本，每份最多 256 MiB。不会上传或删除原件。点按记录核验并导出。"
        })
        val controls = LinearLayout(this)
        root.addView(controls)
        fun button(label: String, onClick: () -> Unit) = Button(this).apply {
            text = label
            setOnClickListener { onClick() }
            controls.addView(this, LinearLayout.LayoutParams(0, -2, 1f))
        }
        choose = button("选择文档") {
            launch(Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = "*/*"
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }, PICK)
        }
        cancel = button("取消") { work?.cancel() }
        button("关闭") { finish() }
        status = TextView(this).apply { accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE }
        root.addView(status)
        list = ListView(this).apply {
            setOnItemClickListener { _, _, index, _ ->
                jobs.getOrNull(index)?.let { offerExport(it) }
            }
        }
        root.addView(list, LinearLayout.LayoutParams(-1, 0, 1f))
        setContentView(root)
    }

    private fun launch(intent: Intent, code: Int) {
        try {
            startActivityForResult(intent, code)
        } catch (_: ActivityNotFoundException) {
            pendingExport = null
            status.text = "设备未安装系统文件选择器"
        }
    }

    private fun offerExport(entry: ImportQueue.Job) {
        if (work != null || !visible) return
        val alert = AlertDialog.Builder(this).setTitle("导出明文交接包？")
            .setMessage("${entry.name} · ${entry.size} 字节\n操作 ID\n${entry.id}\nSHA-256\n${entry.sha256}\n\nZIP 包含文件原文和请求，所选位置可读取内容。仅向可信设备传输。导出后仍为仅本机受理。")
            .setNegativeButton("取消", null)
            .setPositiveButton("确认导出") { _, _ ->
                pendingExport = entry.id
                launch(Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
                    type = "application/zip"
                    addCategory(Intent.CATEGORY_OPENABLE)
                    putExtra(Intent.EXTRA_TITLE, "PFS-${entry.id}.zip")
                }, EXPORT)
            }.create()
        dialog = alert
        alert.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        alert.show()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putString(EXPORT_ID, pendingExport)
        super.onSaveInstanceState(outState)
    }

    @Deprecated("Android system picker callback")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != PICK && requestCode != EXPORT) return
        val uri = data?.data
        if (resultCode == RESULT_OK && uri != null) {
            pick = requestCode to uri
            if (visible) refresh()
        } else pendingExport = null
    }

    override fun onResume() {
        super.onResume()
        visible = true
        refresh()
    }

    override fun onPause() {
        visible = false
        work?.cancel()
        work = null
        dialog?.dismiss()
        dialog = null
        jobs = emptyList()
        list.adapter = null
        super.onPause()
    }

    private fun refresh() {
        val request = pick
        pick = null
        val exportId = pendingExport
        pendingExport = null
        val signal = OfflineCache.Job()
        work?.cancel()
        work = signal
        status.text = when (request?.first) {
            PICK -> "正在复制并复核来源…"
            EXPORT -> "正在核验并导出…"
            else -> "正在读取队列…"
        }
        list.isEnabled = false
        choose.isEnabled = false
        cancel.isEnabled = request != null
        ImportQueue.executor.execute {
            var message: String? = null
            try {
                signal.check()
                when (request?.first) {
                    PICK -> {
                        queue.freeze(request.second, signal)
                        message = "已在本机受理 · accepted_local"
                    }
                    EXPORT -> {
                        val job = queue.list().single { it.id == exportId }
                        queue.export(job, request.second, signal)
                        message = "已导出交接包 · 尚未提交"
                    }
                }
            } catch (e: Exception) {
                message = when {
                    e is OperationCanceledException -> "已取消"
                    e is SecurityException -> "没有读取或保存权限，请重新选择"
                    e.message == "INVALID_IMPORT_NAME" -> "文件名不受支持，请选择可跨平台使用的文件名"
                    e.message == "IMPORT_TOO_LARGE" -> "单个文档不能超过 256 MiB"
                    e.message == "NO_SPACE" -> "空间不足，需留出至少 32 MiB"
                    e.message == "SOURCE_CHANGED" -> "来源已变化，请重新选择"
                    e.message == "QUEUE_FULL" -> "当前队列最多保留 128 个任务"
                    e.message == "INVALID_IMPORT_JOB" -> "私有副本校验失败，已停止操作"
                    e.message == "SOURCE_OVERWRITE" -> "请勿覆盖原件，请选择新的导出位置"
                    else -> "操作未完成，请检查文件、空间和权限"
                }
                if (request?.first == EXPORT) message += "。请勿使用未完成的输出文件"
            }
            val entries = runCatching { queue.list() }.getOrNull()
            runOnUiThread {
                if (!visible || work !== signal) return@runOnUiThread
                work = null
                cancel.isEnabled = false
                choose.isEnabled = entries != null
                list.isEnabled = entries != null
                jobs = entries.orEmpty()
                status.text = if (entries == null) "队列损坏或不可用，已保留原有记录"
                    else message ?: "共 ${jobs.size} 项 · 等待手动交接"
                list.adapter = ArrayAdapter(this, android.R.layout.simple_list_item_1, jobs.map {
                    "${it.name}\n仅本机受理 · accepted_local\n${it.id}"
                })
            }
        }
    }

    companion object {
        private const val PICK = 310
        private const val EXPORT = 311
        private const val EXPORT_ID = "export_id"
    }
}
