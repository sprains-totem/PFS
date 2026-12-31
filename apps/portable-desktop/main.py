"""PFS desktop browser for Windows and Linux."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from datetime import date as Date
import json
import os
from pathlib import Path
from queue import Empty, SimpleQueue
import subprocess
import sys

try:
    import tkinter as tk
    from tkinter import filedialog, messagebox, simpledialog, ttk
except ImportError:  # --self-test must work on a headless Python installation.
    tk = filedialog = messagebox = simpledialog = ttk = None

from engine import Engine, EngineError, self_test


ALL = "全部"
NO_SET = "（选择手动集合）"
DIMENSIONS = {"kind": "文件类型", "year": "年份", "place": "地点"}
ERRORS = {
    "SPACE_BUSY": "目录册正由另一进程使用，请稍后重试。",
    "CURSOR_EXPIRED": "目录册已变化，请刷新后重新浏览。",
    "ROOT_CHANGED": "来源身份已变化，请核对原目录。",
    "SOURCE_OVERLAP": "来源与其他受管路径重叠。请选择独立目录。",
    "SOURCE_OFFLINE": "来源已离线，请重新连接后扫描。",
    "PERMISSION_REQUIRED": "系统未授予访问权限。",
    "SOURCE_UNAVAILABLE_OR_PROTECTED": "文件当前不可打开，请重新扫描核对。",
    "STALE_PLAN": "文件或路径已变化，请重新扫描。",
    "READ_ONLY_VIEW": "当前操作需要一个本机集合或已授权的归档目标。",
    "UNSUPPORTED_ARCHIVE_LINKS": "当前平台未启用安全的本地硬链接归档。",
    "INVALID_VALUE": "输入内容无效，请核对日期格式和文字长度。",
    "INVALID_NAME": "集合名称不能为空，且不能超过 200 个 UTF-8 字节。",
    "UNKNOWN_SET": "集合已不存在，请刷新后重试。",
    "UNCONFIRMED_RESULT": "无法确认操作结果。请重新读取目录册并核对，勿重复提交。",
    "INVALID_ENGINE_RESPONSE": "核心返回的数据不完整，请核对应用版本。",
    "NOT_EMPTY": "首次归档请选择独立的空目录。",
    "NEEDS_REVIEW": "归档未完成，请核对已有入口。应用不会自动重试。",
    "CROSS_VOLUME": "工作来源和分类目标必须在同一卷上。",
    "SHARING_BOUNDARY_CHANGED": "工作来源与分类目录的所有者或共享权限不匹配。",
    "UNSUPPORTED_ACL": "此路径具有其他访问控制规则，已停止创建链接。",
    "UNSUPPORTED_FILESYSTEM": "此文件系统无法确认支持安全的本地硬链接归档。",
    "SOURCE_ROOT_CHANGED": "工作来源已被替换，请核对原目录。",
    "ARCHIVE_TASK_CHANGED": "归档待办已变化，请刷新后再核对。",
    "ARCHIVE_OVERLAP": "分类目录不能作为新的扫描来源。",
    "RULE_UNAVAILABLE": "规则所需的属性、集合或来源暂时不可用。",
    "BUCKET_CHANGED": "分类目录已被移动或替换，已暂停写入。",
    "ENTRY_NOT_CONFIRMED": "上次建链结果尚未确认，请核对目标目录。",
    "AUTOMATIC_ARCHIVE_TARGET": "该目录已用于增量归档，请选择其他目标。",
}
FACETS = (("kind", "类型"), ("year", "年份"), ("month", "月份"), ("place", "地点"))


def configure_style(window):
    """Keep native Windows controls while giving Linux a higher-contrast palette."""
    style = ttk.Style(window)
    if os.name != "nt" and "clam" in style.theme_names():
        style.theme_use("clam")
        bg, ink, muted, accent = "#f4f7f8", "#193137", "#506873", "#006e65"
        window.configure(background=bg)
        style.configure(".", background=bg, foreground=ink, bordercolor="#cad7dc",
                        lightcolor="#ffffff", darkcolor="#cad7dc", focuscolor=accent)
        style.configure("TButton", background="#ffffff", padding=(7, 4))
        style.map("TButton", background=[("disabled", bg), ("pressed", "#d0e9e5"), ("active", "#e7f4f3")],
                  foreground=[("disabled", "#819298")])
        style.configure("Primary.TButton", background=accent, foreground="#ffffff", bordercolor=accent,
                        lightcolor=accent, darkcolor=accent)
        style.map("Primary.TButton", background=[("disabled", "#6a8484"), ("active", "#00564e")],
                  foreground=[("disabled", "#f7fbfb")])
        style.configure("TMenubutton", background="#ffffff", padding=(7, 4))
        style.configure("TEntry", padding=(5, 3), fieldbackground="#ffffff")
        style.configure("TCombobox", padding=(4, 2), arrowcolor=muted)
        style.map("TCombobox", fieldbackground=[("readonly", "#ffffff")],
                  selectbackground=[("readonly", "#ffffff")], selectforeground=[("readonly", ink)])
        style.configure("Treeview", background="#ffffff", foreground=ink, fieldbackground="#ffffff")
        style.map("Treeview", background=[("selected", "#cdebe7")], foreground=[("selected", "#004e46")])
        style.configure("Treeview.Heading", foreground=muted, background="#e8eff1",
                        padding=(4, 5), font="TkHeadingFont")
        style.configure("Muted.TLabel", foreground=muted)
        style.configure("Section.TLabel", foreground=accent)
    height = int(window.tk.call("font", "metrics", "TkDefaultFont", "-linespace"))
    style.configure("Treeview", rowheight=height + 12)
    style.configure("Section.TLabel", font="TkHeadingFont")


def display_size(size):
    for unit in ("B", "KB", "MB", "GB", "TB"):
        if size < 1000 or unit == "TB":
            return f"{size:,} B" if unit == "B" else f"{size:.1f} {unit}"
        size /= 1000


def form(parent, title, fields, hint):
    """Native modal form. Tuples are read-only choices, strings are editable."""
    class Form(simpledialog.Dialog):
        def body(self, frame):
            self.inputs = {}
            frame.columnconfigure(1, weight=1)
            for i, (name, label, initial) in enumerate(fields):
                ttk.Label(frame, text=label).grid(column=0, row=i, padx=8, pady=5, sticky="w")
                if isinstance(initial, tuple):
                    entry = ttk.Combobox(frame, values=initial, state="readonly", width=28)
                    entry.current(0)
                else:
                    entry = ttk.Entry(frame, width=30)
                    entry.insert(0, initial)
                entry.grid(column=1, row=i, padx=8, pady=5, sticky="ew")
                self.inputs[name] = entry
            ttk.Label(frame, text=hint, wraplength=360).grid(column=0, row=len(fields), columnspan=2,
                                                              padx=8, pady=(8, 0), sticky="w")
            return next(iter(self.inputs.values()))

        def buttonbox(self):
            bar = ttk.Frame(self, padding=8)
            bar.pack(fill="x")
            ttk.Button(bar, text="下一步", command=self.ok).pack(side=tk.RIGHT)
            ttk.Button(bar, text="取消", command=self.cancel).pack(side=tk.RIGHT, padx=6)
            self.bind("<Return>", self.ok)
            self.bind("<Escape>", self.cancel)

        def validate(self):
            values = {key: item.get().strip() for key, item in self.inputs.items()}
            if "name" in values and not 0 < len(values["name"].encode("utf-8")) <= 200:
                messagebox.showerror("PFS", ERRORS["INVALID_NAME"], parent=self)
                return False
            if values.get("date"):
                try:
                    if Date.fromisoformat(values["date"]).isoformat() != values["date"]:
                        raise ValueError
                except ValueError:
                    messagebox.showerror("PFS", "请使用 YYYY-MM-DD 格式输入有效日期。", parent=self)
                    return False
            self.result = values
            return True

    return Form(parent, title).result


class Browser:
    def __init__(self, window, engine):
        self.window, self.engine = window, engine
        self.pool = ThreadPoolExecutor(max_workers=1, thread_name_prefix="pfs-core")
        self.results = SimpleQueue()
        self.pending = False
        self.modal = False
        self.closing = False
        self.active = {}
        self.cursor = None
        self.page = 1
        self.sources = {}
        self.roots = {}
        self.rows = {}
        self.mutable_controls = []
        self.report = None
        self.history = []
        self.sets = {}
        self.archives = []
        self.revision = None
        configure_style(window)
        window.title("PFS 个人数据空间")
        window.geometry("1080x690")
        window.minsize(760, 450)
        window.protocol("WM_DELETE_WINDOW", self.close)
        window.columnconfigure(0, weight=1)
        window.rowconfigure(2, weight=1)
        bar = ttk.Frame(window, padding=(12, 12, 12, 6))
        bar.grid(sticky="ew")
        ttk.Label(bar, text="PFS", font=("TkDefaultFont", 16, "bold"), style="Section.TLabel").grid(
            row=0, column=0, padx=(0, 14), sticky="w")
        ttk.Label(bar, text="本机目录册", style="Muted.TLabel").grid(row=1, column=0, padx=(0, 14), sticky="w")
        for i, (title, action) in enumerate((("添加工作来源…", self.add_source),
                 ("添加备份来源…", lambda: self.add_source(True)),
                 ("扫描已授权来源", self.scan), ("按来源查重", self.duplicates))):
            button = self.button(bar, title, action)
            if i == 0:
                button.configure(style="Primary.TButton")
            if i == 3:
                self.duplicates_button = button
            button.grid(row=0, column=i + 1, sticky="ew", padx=(0, 6))
        self.stop = self.button(bar, "停止索引", self.disable)
        self.stop.grid(row=0, column=5, sticky="ew")
        self.collection_button = self.button(bar, "新建集合…", self.save_collection)
        self.collection_button.grid(row=1, column=1, sticky="ew", padx=(0, 6), pady=(5, 0))
        self.forget_button = self.button(bar, "移除当前集合…", self.forget_collection)
        self.forget_button.grid(row=1, column=2, sticky="ew", padx=(0, 6), pady=(5, 0))
        self.archive_button = self.button(bar, "预览分类入口…", self.archive_preview)
        self.archive_button.grid(row=1, column=3, sticky="ew", padx=(0, 6), pady=(5, 0))
        self.automation = ttk.Menubutton(bar, text="增量归档")
        self.rule_menu = tk.Menu(self.automation, tearoff=False)
        self.automation.configure(menu=self.rule_menu)
        if self.supports("archive_queue"):
            self.automation.grid(row=1, column=4, columnspan=2, sticky="w", pady=(5, 0))
        elif not self.supports("archive"):
            ttk.Label(bar, text="此平台未开放硬链接归档").grid(row=1, column=4, columnspan=2, sticky="w", pady=(5, 0))
        search = ttk.Frame(window, padding=(12, 2, 12, 10))
        search.grid(sticky="ew")
        for column in (1, 3, 5, 7):
            search.columnconfigure(column, weight=1)
        self.inputs = {}
        self.boxes = {}
        for field, label, x, y in (
            ("root", "来源", 0, 0), ("view", "集合", 4, 0),
            *((field, label, 2*i, 1) for i, (field, label) in enumerate(FACETS)),
        ):
            ttk.Label(search, text=label).grid(column=x, row=y, padx=(0, 4), sticky="w")
            var = tk.StringVar(value=ALL)
            box = ttk.Combobox(search, textvariable=var, values=(ALL,), state="readonly",
                               width=11 if field == "view" else 7)
            box.grid(column=x+1, row=y, columnspan=3 if field == "root" else 1,
                     padx=(0, 8), pady=(4, 0), sticky="ew")
            box.bind("<<ComboboxSelected>>", lambda event: self.refresh())
            self.inputs[field], self.boxes[field] = var, box
        self.pinned_only = tk.BooleanVar(value=False)
        self.pin_filter = ttk.Checkbutton(search, text="仅保留标记", variable=self.pinned_only, command=self.refresh)
        self.pin_filter.grid(column=6, columnspan=2, row=0, sticky="w")
        self.text = tk.StringVar()
        query = self.query = ttk.Entry(search, textvariable=self.text)
        self.mutable_controls.append(query)
        ttk.Label(search, text="搜索").grid(column=0, row=2, sticky="w", pady=(6, 0))
        query.grid(column=1, row=2, columnspan=4, sticky="ew", pady=(6, 0), padx=(0, 8))
        query.bind("<Return>", lambda event: self.refresh())
        self.button(search, "搜索 / 刷新", self.refresh).grid(column=5, row=2, sticky="ew", padx=(0, 8), pady=(6, 0))
        self.reset = self.button(search, "清除筛选", self.clear_filters)
        self.reset.grid(column=6, columnspan=2, row=2, sticky="ew", padx=(0, 8), pady=(6, 0))
        panel = ttk.Panedwindow(window, orient=tk.HORIZONTAL)
        panel.grid(sticky="nsew", padx=12)
        table = ttk.Frame(panel)
        inspector = ttk.Frame(panel, padding=(10, 0, 0, 0))
        panel.add(table, weight=4)
        panel.add(inspector, weight=2)
        table.rowconfigure(0, weight=1)
        table.columnconfigure(0, weight=1)
        self.items = ttk.Treeview(table, columns=("kind", "date", "size"), selectmode="browse")
        self.items.heading("#0", text="文件名", anchor="w")
        self.items.tag_configure("pinned", foreground="#11695b")
        self.items.column("#0", minwidth=100, width=230)
        for key, label, width in (("kind", "类型", 68), ("date", "日期", 90), ("size", "大小", 82)):
            anchor = "e" if key == "size" else "center"
            self.items.heading(key, text=label, anchor=anchor)
            self.items.column(key, minwidth=55, width=width, stretch=False, anchor=anchor)
        yscroll = ttk.Scrollbar(table, orient=tk.VERTICAL, command=self.items.yview)
        self.items.configure(yscrollcommand=yscroll.set)
        self.items.grid(row=0, column=0, sticky="nsew")
        yscroll.grid(row=0, column=1, sticky="ns")
        self.items.bind("<<TreeviewSelect>>", self.selection)
        self.items.bind("<Double-Button-1>", lambda event: self.open_original() if self.items.identify_row(event.y) else None)
        self.items.bind("<Return>", lambda event: self.inspect())
        inspector.rowconfigure(1, weight=1)
        inspector.columnconfigure(0, weight=1)
        ttk.Label(inspector, text="文件信息", style="Section.TLabel").grid(column=0, row=0, sticky="w")
        self.details = tk.Text(inspector, wrap="char", width=22, height=4, state="disabled", padx=8, pady=8,
                               font="TkDefaultFont", spacing3=3, borderwidth=0, highlightthickness=1,
                               highlightbackground="#cad7dc")
        scroll = ttk.Scrollbar(inspector, command=self.details.yview)
        self.details.configure(yscrollcommand=scroll.set)
        self.details.grid(column=0, row=1, sticky="nsew", pady=(5, 6))
        scroll.grid(column=1, row=1, sticky="ns", pady=(5, 6))
        actions = ttk.Frame(inspector)
        actions.grid(column=0, row=2, columnspan=2, sticky="ew")
        actions.columnconfigure((0, 1), weight=1)
        self.inspect_button = self.button(actions, "核对已知入口", self.inspect)
        self.inspect_button.grid(row=0, column=0, sticky="ew", padx=(0, 4))
        self.open_button = self.button(actions, "打开原件", self.open_original)
        self.open_button.grid(row=0, column=1, sticky="ew")
        self.pin_button = self.button(actions, "标记保留", self.toggle_pin)
        self.pin_button.grid(row=1, column=0, sticky="ew", pady=(4, 0), padx=(0, 4))
        self.edit_button = self.button(actions, "纠正资料…", self.edit_asset)
        self.edit_button.grid(row=1, column=1, sticky="ew", pady=(4, 0))
        collections = ttk.Frame(inspector)
        collections.grid(column=0, row=3, columnspan=2, sticky="ew", pady=(6, 0))
        collections.columnconfigure(0, weight=1)
        self.collection_box = ttk.Combobox(collections, state="readonly", width=8, values=(NO_SET,))
        self.collection_box.set(NO_SET)
        self.collection_box.grid(column=0, row=0, sticky="ew", padx=(0, 4))
        self.collection_box.bind("<<ComboboxSelected>>", lambda event: self.controls())
        self.membership_button = self.button(collections, "加入或移出…", self.toggle_collection)
        self.membership_button.grid(column=1, row=0, sticky="ew")
        foot = ttk.Frame(window, padding=(12, 8, 12, 12))
        foot.grid(sticky="ew")
        self.status = tk.StringVar(value="就绪")
        self.page_status = tk.StringVar()
        ttk.Label(foot, textvariable=self.status, style="Section.TLabel").grid(column=0, row=0, columnspan=4, sticky="w")
        ttk.Label(foot, textvariable=self.page_status).grid(column=0, row=1, sticky="w")
        foot.columnconfigure(0, weight=1)
        self.next = self.button(foot, "下一页", self.next_page)
        self.next.grid(column=3, row=1)
        self.previous = self.button(foot, "上一页", self.previous_page)
        self.previous.grid(column=2, row=1, padx=6)
        self.text.trace_add("write", lambda *_: self.controls())
        self.button(foot, "回到第一页", self.refresh).grid(column=1, row=1)
        window.bind("<Control-f>", lambda event: self.query.focus_set())
        window.bind("<F5>", lambda event: self.refresh())
        self.timer = window.after(45, self.poll)
        self.refresh()

    def button(self, parent, title, command):
        element = ttk.Button(parent, text=title, command=command, width=0)
        self.mutable_controls.append(element)
        return element

    def supports(self, feature):
        return feature in self.engine.capabilities.get("features", [])

    def close(self):
        if self.closing:
            return
        self.closing = True
        self.window.after_cancel(self.timer)
        self.pool.shutdown(wait=False, cancel_futures=True)
        self.window.destroy()

    def submit(self, label, work, done):
        if self.pending or self.modal or self.closing:
            return
        if self.report is not None:
            self.report.destroy()
            self.report = None
        self.pending = True
        self.status.set(label)
        self.controls()
        future = self.pool.submit(work)
        future.add_done_callback(lambda item: self.results.put((item, done)))

    def poll(self):
        if self.closing:
            return
        try:
            task, done = self.results.get_nowait()
        except Empty:
            pass
        else:
            self.pending = False
            try:
                done(task.result())
            except (EngineError, OSError, ValueError, KeyError, TypeError) as exc:
                if getattr(exc, "code", "") in {"PERMISSION_REQUIRED", "CURSOR_EXPIRED", "SOURCE_OFFLINE", "STALE_PLAN"}:
                    self.clear_results()
                self.status.set("操作未完成")
                messagebox.showerror("PFS", ERRORS.get(getattr(exc, "code", ""), str(exc)), parent=self.window)
            finally:
                self.controls()
        if not self.closing:
            self.timer = self.window.after(45, self.poll)

    def controls(self):
        if self.closing:
            return
        locked = self.pending or self.modal
        for control in self.mutable_controls:
            control.state(["disabled" if locked else "!disabled"])
        for box in self.boxes.values():
            box.configure(state="disabled" if locked else "readonly")
        dynamic = self.sets.get(self.inputs["view"].get(), {}).get("rule") is not None
        if dynamic:
            for field, box in self.boxes.items():
                if field != "view":
                    box.configure(state="disabled")
            self.query.state(["disabled"])
        self.pin_filter.state(["disabled" if locked or dynamic else "!disabled"])
        changed = self.make_filter() != self.active
        if self.cursor is None or changed:
            self.next.state(["disabled"])
        if self.page == 1 or changed:
            self.previous.state(["disabled"])
        if self.inputs["root"].get() not in self.sources or self.revision is None or dynamic:
            self.stop.state(["disabled"])
        self.automation.state(["disabled" if locked or self.revision is None or changed else "!disabled"])
        if self.revision is None or self.active.get("root") != self.sources.get(self.inputs["root"].get()):
            self.duplicates_button.state(["disabled"])
            self.reset.state(["disabled"])
        row = self.chosen()
        if not row or changed:
            self.inspect_button.state(["disabled"])
        if not row or changed or not row["online"]:
            self.open_button.state(["disabled"])
        self.pin_button.configure(text="取消保留标记" if row and row["pinned"] else "标记保留")
        if not row or changed:
            self.edit_button.state(["disabled"])
        if not row or changed or row["protected"]:
            self.pin_button.state(["disabled"])
        if not self.supports("archive") or self.revision is None or changed:
            self.archive_button.state(["disabled"])
        collection_ready = self.supports("collections") and self.revision is not None and not changed
        if not collection_ready:
            self.collection_button.state(["disabled"])
        if not collection_ready or self.inputs["view"].get() not in self.sets:
            self.forget_button.state(["disabled"])
        self.collection_box.configure(state="readonly" if row and collection_ready and not locked else "disabled")
        if not row or not collection_ready or self.collection_box.get() not in self.sets:
            self.membership_button.state(["disabled"])

    def make_filter(self):
        root = self.sources.get(self.inputs["root"].get())
        saved = self.sets.get(self.inputs["view"].get())
        # Use the entire saved query, including predicates without a widget.
        if saved and saved.get("rule") is not None:
            return saved["rule"].copy()
        out = {"text": self.text.get().strip()}
        if saved:
            out["set"] = saved["id"]
        if root:
            out["root"] = root
        if self.pinned_only.get():
            out["pinned"] = True
        out.update({field: self.inputs[field].get() for field, _ in FACETS
                    if self.inputs[field].get() != ALL})
        return out

    def clear_results(self):
        self.items.delete(*self.items.get_children())
        self.rows.clear()
        self.cursor = None
        self.revision = None
        self.page = 1
        self.history.clear()
        self.page_status.set("")
        self.write_details("选择文件查看位置和保护状态。")

    def refresh(self, feedback=None, select=None):
        if self.pending or self.modal or self.closing:
            return
        # Clear the old scope before the next query, including if it fails.
        self.clear_results()
        self.load(self.make_filter(), None, 1, feedback, select)

    def clear_filters(self):
        # Clearing a query must never silently widen a selected source.
        if self.revision is None or self.active.get("root") != self.sources.get(self.inputs["root"].get()):
            return
        self.inputs["view"].set(ALL)
        self.text.set("")
        self.pinned_only.set(False)
        for key, _ in FACETS:
            self.inputs[key].set(ALL)
        self.refresh()

    def next_page(self):
        if self.cursor and self.make_filter() == self.active:
            self.load(self.active.copy(), self.cursor, self.page + 1)

    def previous_page(self):
        if self.page > 1 and self.make_filter() == self.active:
            self.load(self.active.copy(), self.history[self.page - 2], self.page - 1)

    def load(self, criteria, cursor, number, feedback=None, select=None):
        self.submit("正在读取目录册…",
                    lambda: self.engine.request("list", filter=criteria, cursor=cursor),
                    lambda result: self.render(result, criteria, number, cursor, feedback, select))

    def render(self, result, criteria, number, cursor, feedback=None, select=None):
        self.history[number - 1:] = [cursor]
        self.active = criteria
        self.page = number
        page = result["page"]
        self.cursor = page.get("cursor")
        self.revision = page["revision"]
        roots = {}
        for root in result["roots"]:
            if root["status"] != "disabled":
                label = root["path"]
                if root["role"] == "backup":
                    label += "（备份）"
                if root["status"] == "offline":
                    label += "（离线）"
                elif root["status"] == "denied":
                    label += "（无权读取）"
                while label in roots:
                    label += " ·"
                roots[label] = root["id"]
        selected = next((label for label, root in roots.items() if root == criteria.get("root")), ALL)
        self.sources = roots
        self.roots = {source["id"]: source for source in result["roots"]}
        former_view = self.sets.get(self.inputs["view"].get(), {}).get("id")
        former_edit = self.sets.get(self.collection_box.get(), {}).get("id")
        self.sets = {}
        for item in result.get("sets", []):
            name = item["name"] + ("（规则）" if item.get("rule") is not None else "（手动）")
            self.sets[name] = item
        self.boxes["view"].configure(values=[ALL, *self.sets])
        self.inputs["view"].set(next((label for label, item in self.sets.items() if item["id"] == former_view), ALL))
        self.collection_box.configure(values=[NO_SET, *(label for label, item in self.sets.items() if item.get("rule") is None)])
        self.collection_box.set(next((label for label, item in self.sets.items() if item["id"] == former_edit), NO_SET))
        self.archives = result.get("archives", [])
        self.boxes["root"].configure(values=[ALL, *roots])
        self.inputs["root"].set(selected)
        if self.supports("archive_queue"):
            self.rebuild_rule_menu()
        self.text.set(criteria.get("text", ""))
        self.pinned_only.set(bool(criteria.get("pinned")))
        summary = result["summary"]["facets"]
        for field, _ in FACETS:
            selected = criteria.get(field) or ALL
            values = {value for value in summary.get(field, {}) if value}
            if selected != ALL:
                values.add(selected)
            self.boxes[field].configure(values=[ALL, *sorted(values)])
            self.inputs[field].set(selected)
        self.items.delete(*self.items.get_children())
        self.rows.clear()
        for row in page["items"]:
            self.rows[row["id"]] = row
            self.items.insert("", "end", iid=row["id"], text=row["name"],
                              values=(row["kind"], row["date"], display_size(row["size"])),
                              tags=("pinned",) if row["pinned"] else ())
        self.write_details("选择文件查看位置和保护状态。")
        if select in self.rows:
            self.items.selection_set(select)
            self.items.see(select)
        self.page_status.set(f'第 {number} 页 · 显示 {len(self.rows)} 项 · 共 {result["summary"]["total"]:,} 项')
        rule = self.sets.get(self.inputs["view"].get(), {}).get("rule")
        tip = "正在浏览动态规则 · 选择“全部”后可修改筛选" if rule is not None else "已读取目录册"
        self.status.set(feedback or (tip if self.rows or rule is not None else "当前筛选没有文件"))

    def chosen(self):
        current = self.items.selection()
        return self.rows.get(current[0]) if current else None

    def write_details(self, content):
        self.details.configure(state="normal")
        self.details.delete("1.0", tk.END)
        self.details.insert("1.0", content)
        self.details.configure(state="disabled")

    def selection(self, _):
        self.controls()
        row = self.chosen()
        if not row:
            self.write_details("选择文件查看位置和保护状态。")
            return
        text = [row["name"], row["path"], "", f"{row['kind']} · {row['size']:,} B",
                f"{row['date_source']} {row['date']}",
                f"{row['known']} 个已知入口 / {row['links']} 个文件系统链接",
                "在线" if row["online"] else "离线"]
        if row["protected"]:
            text.append("受备份保护")
        if row["pinned"]:
            text.append("当前版本已标记保留")
        if row.get("note"):
            text.append("备注 " + row["note"])
        if row.get("place"):
            text.append("地点 " + row["place"])
        self.write_details("\n".join(text))

    def inspect(self):
        row = self.chosen()
        if not row or self.make_filter() != self.active:
            return
        criteria = self.active.copy()
        def show(result):
            if self.chosen() is not row:
                self.status.set("已切换选择")
                return
            lines = [row["name"], f'{result["known"]} 个已知入口 / {result["links"]} 个文件系统链接',
                     "", *result["paths"]]
            membership = set(result["sets"])
            names = [item["name"] for item in self.sets.values() if item["id"] in membership]
            if names:
                lines.extend(["", "手动集合", *names])
            self.write_details("\n".join(lines))
            self.status.set("已读取入口")
        self.submit("正在读取入口…",
                    lambda: self.engine.request("details", asset=row["id"], filter=criteria), show)

    def open_original(self):
        row = self.chosen()
        if not row or not row["online"] or self.make_filter() != self.active:
            return
        criteria = self.active.copy()
        def open_path(result):
            if self.chosen() is not row:
                self.status.set("已切换选择，取消打开")
                return
            path = Path(result["path"])
            if not path.is_absolute():
                raise EngineError("INVALID_PATH")
            if os.name == "nt":
                if path.suffix.lower() in {".exe", ".com", ".cmd", ".bat", ".ps1", ".scr",
                                           ".lnk", ".url", ".vbs", ".js", ".msi", ".reg",
                                           ".hta", ".pif", ".cpl", ".msc", ".wsf", ".jar"}:
                    raise EngineError("UNSAFE_ORIGINAL", "此文件可能运行程序，请在系统文件管理器中核对。")
                os.startfile(str(path))
            else:
                if path.suffix.lower() == ".desktop" or os.access(path, os.X_OK):
                    raise EngineError("UNSAFE_ORIGINAL", "此文件可能运行程序，请在系统文件管理器中核对。")
                opener = "open" if sys.platform == "darwin" else "xdg-open"
                env = os.environ.copy()
                if getattr(sys, "frozen", False):
                    if "LD_LIBRARY_PATH_ORIG" in env:
                        env["LD_LIBRARY_PATH"] = env["LD_LIBRARY_PATH_ORIG"]
                    else:
                        env.pop("LD_LIBRARY_PATH", None)
                subprocess.Popen([opener, str(path)], stdin=subprocess.DEVNULL, env=env,
                                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            self.status.set("已交给系统打开")
        self.submit("正在核对原件…",
                    lambda: self.engine.request("original", asset=row["id"], filter=criteria), open_path)

    def scan_report(self, result):
        counts = result.get("scan", result)
        detail = f"收录 {counts.get('entries', 0)} 项，跳过 {counts.get('skipped', 0)} 项"
        if counts.get("errors", 0) or counts.get("denied", 0):
            detail += f"，错误 {counts.get('errors', 0)}，无权 {counts.get('denied', 0)}"
        for field, label in (("offline", "离线来源"), ("missing", "缺失"), ("stale", "待复查")):
            if counts.get(field):
                detail += f"，{label} {counts[field]}"
        if counts.get("archive_queue"):
            detail += "\n" + self.queue_summary(counts["archive_queue"])
        messagebox.showinfo("扫描完成", detail, parent=self.window)
        self.refresh()

    def approve_scan(self):
        active = [rule["target"] for rule in self.archives if rule.get("enabled")]
        return not active or messagebox.askyesno(
            "扫描并处理增量归档？",
            "此次扫描覆盖全部已授权来源。已启用的规则可能在以下目录创建共享文件内容的硬链接。\n\n"
            + "\n".join(active), parent=self.window, default="no")

    def add_source(self, backup=False):
        path = filedialog.askdirectory(parent=self.window, mustexist=True, title="选择只读扫描来源")
        if path and self.approve_scan():
            self.submit("正在扫描所选目录…",
                        lambda: self.engine.call("add", path, *(["--backup"] if backup else [])), self.scan_report)

    def scan(self):
        if self.approve_scan():
            self.submit("正在扫描授权来源…", lambda: self.engine.call("scan"), self.scan_report)

    def disable(self):
        label = self.inputs["root"].get()
        root = self.sources.get(label)
        if root and messagebox.askyesno("停止索引", f"从目录册停用此来源？\n{label}\n原件会保留。",
                                        parent=self.window):
            def refresh(_):
                self.inputs["root"].set(ALL)
                self.refresh()
            self.submit("正在停用来源…", lambda: self.engine.call("disable", root), refresh)

    def commit_preview(self, title, intent, confirm_text, feedback, *, row=None, membership=None):
        """Apply exactly the reviewed catalog revision and selection, or do nothing."""
        revision = self.revision
        criteria = self.active.copy()
        if self.pending or self.modal or revision is None or self.make_filter() != criteria:
            self.status.set("请先刷新目录册，再预览操作")
            return

        def current():
            return (self.revision == revision and self.make_filter() == criteria
                    and (row is None or self.chosen() is row)
                    and (membership is None or self.collection_box.get() == membership))

        def apply(result):
            plan = result.get("plan")
            effects = result.get("effects", {})
            count = effects.get("count")
            if not isinstance(plan, str) or not plan or type(count) is not int or count < 0:
                raise EngineError("INVALID_ENGINE_RESPONSE")
            if not current():
                self.status.set("已切换选择，操作已取消")
                return
            if result.get("revision") != revision:
                raise EngineError("STALE_PLAN")
            text = confirm_text
            op = intent["op"]
            if op == "archive":
                sample, skipped = effects.get("sample"), effects.get("skipped")
                if (type(skipped) is not int or skipped < 0 or not isinstance(sample, list)
                        or len(sample) != min(count, 5) or any(not isinstance(path, str) for path in sample)):
                    raise EngineError("INVALID_ENGINE_RESPONSE")
                text += f"\n当前筛选共 {count + skipped:,} 项，创建 {count:,} 个入口，跳过 {skipped:,} 项。"
                if not count:
                    messagebox.showinfo("无需创建入口", text, parent=self.window)
                    self.status.set(f"没有可创建的入口 · 跳过 {skipped:,} 项")
                    return
                text += "\n\n目标路径样例\n" + "\n".join(sample)
            elif op == "save" and "filter" in intent:
                text += f"\n当前筛选共命中 {count:,} 项，包含其他页。"
            self.modal = True
            self.controls()
            try:
                accepted = messagebox.askyesno(title, text, default="no", parent=self.window)
            finally:
                self.modal = False
            if not accepted or not current():
                self.status.set("已取消，未写入")
                return

            def committed(receipt):
                if (not isinstance(receipt, dict) or receipt.get("plan") != plan
                        or receipt.get("state") != "committed_local"):
                    raise EngineError("UNCONFIRMED_RESULT")
                message = feedback
                if op == "archive":
                    if receipt.get("count") != count:
                        raise EngineError("UNCONFIRMED_RESULT")
                    message = f"已创建 {count:,} 个分类入口 · 预览跳过 {skipped:,} 项"
                elif op == "save":
                    if not receipt.get("id"):
                        raise EngineError("UNCONFIRMED_RESULT")
                elif op == "archive-enable":
                    if not receipt.get("archive_rule") or receipt.get("archive_state") != "enabled":
                        raise EngineError("UNCONFIRMED_RESULT")
                elif receipt.get("ok") is not True:
                    raise EngineError("UNCONFIRMED_RESULT")
                if op == "forget":
                    self.inputs["view"].set(ALL)
                self.refresh(message, row["id"] if row is not None and self.chosen() is row else None)

            self.submit("正在应用已确认操作…",
                        lambda: self.engine.request("commit", plan=plan), committed)

        self.submit("正在生成预览…",
                    lambda: self.engine.request("preview", intent=intent), apply)

    def toggle_pin(self):
        row = self.chosen()
        if not row or row["protected"]:
            return
        label = "取消保留标记" if row["pinned"] else "标记保留"
        self.commit_preview(label, {"op": "pin", "asset": row["id"], "value": not row["pinned"]},
                            f"{row['path']}\n\n为当前内容版本{label}？文件内容发生变化后，标记不会自动延续。",
                            "已取消保留标记" if row["pinned"] else "已标记保留当前版本", row=row)

    def edit_asset(self):
        row = self.chosen()
        if not row:
            return
        current = {"date": row["date"] if row["date_source"] == "人工更正" else "",
                   "place": row.get("place") or "", "note": row.get("note") or ""}
        values = form(self.window, "纠正资料", (
            ("date", "日期（YYYY-MM-DD）", current["date"]),
            ("place", "地点", current["place"]), ("note", "备注", current["note"])),
            "日期留空恢复自动日期，其他字段留空可清除。只修改本机目录册。")
        if values is None or self.chosen() is not row:
            return
        change = {key: value or None for key, value in values.items() if value != current[key]}
        if not change:
            self.status.set("资料没有变化")
            return
        fields = {"date": "日期", "place": "地点", "note": "备注"}
        lines = [row["path"], "", *(fields[key] + " · " + (value or ("自动" if key == "date" else "清除"))
                                   for key, value in change.items())]
        if self.archives and {"date", "place"} & change.keys():
            lines.append("已启用的增量归档可能会在后续处理时创建新的分类入口。")
        self.commit_preview("确认保存资料", {"op": "edit", "asset": row["id"], **change},
                            "\n".join(lines), "已保存资料，来源文件未修改", row=row)

    def save_collection(self):
        choices = ("当前结果", "动态规则", "空白集合")
        values = form(self.window, "新建集合", (("name", "集合名称", ""), ("mode", "保存方式", choices)),
                      "当前结果保存所有命中的文件关系，动态规则在每次打开时重新计算。")
        if values is None:
            return
        name, mode = values["name"], values["mode"]
        if any(saved["name"] == name for saved in self.sets.values()):
            messagebox.showerror("PFS", "已有同名集合，请换一个名称。", parent=self.window)
            return
        intent = {"op": "save", "name": name, "dynamic": mode == choices[1]}
        if mode != choices[2]:
            intent["filter"] = self.active.copy()
        self.commit_preview("确认保存集合", intent, f"集合 · {name}\n保存方式 · {mode}\n只保存目录册关系，不复制或移动原件。",
                            "已保存集合")

    def forget_collection(self):
        label = self.inputs["view"].get()
        target = self.sets.get(label)
        if target:
            self.commit_preview("确认移除集合", {"op": "forget", "set": target["id"]},
                                f"移除“{label}”及其全部成员关系或规则？\n\n原件和其他集合保留。依赖本集合的动态规则可能失效。",
                                "已移除集合，原件保留")

    def toggle_collection(self):
        row = self.chosen()
        label = self.collection_box.get()
        target = self.sets.get(label)
        if not row or not target or target.get("rule") is not None or self.make_filter() != self.active:
            return
        criteria = self.active.copy()

        def decide(details):
            if self.chosen() is not row or self.collection_box.get() != label or self.make_filter() != criteria:
                self.status.set("已切换选择，操作已取消")
                return
            if not isinstance(details.get("sets"), list):
                raise EngineError("INVALID_ENGINE_RESPONSE")
            joined = target["id"] in details["sets"]
            action = "移出" if joined else "加入"
            self.commit_preview(f"确认{action}集合",
                                {"op": "leave" if joined else "join", "asset": row["id"], "set": target["id"]},
                                f"{row['path']}\n\n{action}“{label}”？只改变本机集合关系，不修改原件。",
                                f"已{action}集合", row=row, membership=label)
        # Membership must be queried even if the user never opened the inspector.
        self.submit("正在核对集合成员…",
                    lambda: self.engine.request("details", asset=row["id"], filter=criteria), decide)

    def archive_preview(self):
        if not self.supports("archive"):
            messagebox.showinfo("暂不可用", ERRORS["UNSUPPORTED_ARCHIVE_LINKS"], parent=self.window)
            return
        if self.active != self.make_filter():
            self.status.set("请应用当前筛选后重试")
            return
        answer = form(self.window, "预览分类入口", (("by", "分类依据", tuple(DIMENSIONS.values())),),
                      "将处理当前筛选的全部页面。请选择同一卷上的独立空文件夹或上次归档的目标。")
        if not answer:
            return
        target = filedialog.askdirectory(parent=self.window, mustexist=True, title="选择分类目录")
        if not target:
            return
        by = next(k for k, label in DIMENSIONS.items() if label == answer["by"])
        self.commit_preview("确认生成分类入口",
                            {"op": "archive", "target": target, "by": by, "filter": self.active.copy()},
                            f"目标 · {target}\n分类依据 · {answer['by']}\n\n原件不会移动。硬链接共享文件内容，编辑任一入口会影响其他入口，不能作为独立备份。\n",
                            "已生成分类入口")

    def rebuild_rule_menu(self):
        menu = self.rule_menu
        menu.delete(0, tk.END)
        for child in menu.winfo_children():
            child.destroy()
        root = self.roots.get(self.active.get("root"), {})
        can_enable = root.get("role") == "work" and root.get("status") == "online"
        menu.add_command(label="为当前工作来源启用…" if can_enable else "请先选择在线工作来源",
                         command=self.enable_archive, state="normal" if can_enable else "disabled")
        menu.add_command(label="核对并处理所有待办…", command=self.run_archive,
                         state="normal" if any(item.get("enabled") for item in self.archives) else "disabled")
        if self.archives:
            menu.add_separator()
        states = {"ready": "已启用", "queued": "待处理", "needs_review": "待核对", "paused": "已暂停"}
        blocked = 0
        for rule in self.archives:
            state = rule["state"]
            blocked += state == "needs_review"
            source = self.roots.get(rule["source"], {}).get("path", "未知来源")
            actions = tk.Menu(menu, tearoff=False)
            menu.add_cascade(label=f"{states.get(state, state)} · {rule['target']}", menu=actions)
            actions.add_command(label="工作来源 · " + source, state="disabled")
            actions.add_command(label=f"按{DIMENSIONS.get(rule['by'], rule['by'])} · 已确认事件 {rule['cursor']} / {rule['tip']}",
                                state="disabled")
            if rule.get("error"):
                actions.add_command(label=ERRORS.get(rule["error"], rule["error"]), state="disabled")
            actions.add_separator()
            action = "archive-resume" if state == "paused" else "archive-pause"
            actions.add_command(label="恢复规则…" if state == "paused" else "暂停规则…",
                                command=lambda r=rule, a=action: self.modify_rule(r, a))
            if rule.get("task") is not None:
                actions.add_command(label="略过该待办…", command=lambda r=rule: self.modify_rule(r, "archive-skip"))
        self.automation.configure(text=f"增量归档 · {blocked} 条待核对" if blocked else "增量归档")

    def enable_archive(self):
        root = self.roots.get(self.active.get("root"), {})
        if (not self.supports("archive_queue") or root.get("role") != "work"
                or root.get("status") != "online"):
            return
        answer = form(self.window, "启用增量归档", (("by", "分类依据", tuple(DIMENSIONS.values())),),
                      "增量归档针对整个工作来源，忽略其他筛选。请选择同一卷上的独立空文件夹。")
        if not answer:
            return
        target = filedialog.askdirectory(parent=self.window, mustexist=True, title="选择增量归档目录")
        if not target:
            return
        by = next(k for k, label in DIMENSIONS.items() if label == answer["by"])
        self.commit_preview("确认启用增量归档",
                            {"op": "archive-enable", "source": root["id"], "target": target, "by": by},
                            f"工作来源 · {root['path']}\n目标 · {target}\n分类依据 · {answer['by']}\n\n"
                            "规则作用于整个工作来源。此后扫描或处理待办时可能为新增内容或分类创建硬链接，已有内容不会补建。"
                            "硬链接共享文件内容，编辑任一入口都会影响其他入口，不能作为独立备份。",
                            "已启用增量归档，已有文件不补建")

    @staticmethod
    def queue_summary(queue):
        created = sum(item.get("created", 0) for item in queue)
        blocked = sum(item["state"] == "needs_review" for item in queue)
        return f"增量归档新建 {created:,} 个入口 · {blocked:,} 条规则待核对"

    def run_archive(self):
        targets = [item["target"] for item in self.archives if item.get("enabled")]
        if not targets or not messagebox.askyesno(
                "处理全部增量归档待办？", "PFS 将核对已启用的全部规则，可能在下列目标创建共享内容的硬链接。\n\n"
                + "\n".join(targets), parent=self.window, default="no"):
            return
        self.submit("正在核对增量归档…", lambda: self.engine.request("archive-run"),
                    lambda reply: self.refresh(self.queue_summary(reply["archive_queue"])))

    def modify_rule(self, rule, action):
        choices = {
            "archive-pause": ("暂停规则", "暂停期间的新增内容将记入基线，恢复后不会补建。", "paused", "已暂停增量归档"),
            "archive-resume": ("恢复规则", "将重新扫描并记录基线，恢复后继续处理已登记的待办。", "enabled", "已恢复增量归档"),
            "archive-skip": ("略过待办", "保留这条分类基线。此操作不创建、恢复或删除文件。", "skipped", "已略过待办"),
        }
        title, detail, expected, message = choices[action]
        body = {"rule": rule["rule"]}
        if action == "archive-skip":
            body.update(seq=rule["seq"], task=rule["task"])
            detail += f"\n事件 {rule['seq']} · 待办 {rule['task']}"
        if not messagebox.askyesno(title, f"目标 · {rule['target']}\n\n{detail}",
                                   parent=self.window, default="no"):
            return

        def done(reply):
            if reply.get("state") != expected or reply.get("rule") != rule["rule"]:
                raise EngineError("UNCONFIRMED_RESULT")
            self.refresh(message)
        self.submit("正在更新增量归档规则…", lambda: self.engine.request(action, **body), done)

    def duplicates(self):
        label = self.inputs["root"].get()
        criteria = {"root": self.sources.get(label)}

        def show(report):
            window = self.report = tk.Toplevel(self.window)
            window.title("精确重复报告")
            window.geometry("780x480")
            text = tk.Text(window, wrap="word", padx=14, pady=12)
            scroll = ttk.Scrollbar(window, command=text.yview)
            text.configure(yscrollcommand=scroll.set)
            scroll.pack(side=tk.RIGHT, fill="y")
            text.pack(fill="both", expand=True)
            text.insert(tk.END, duplicate_summary(label, report))
            text.configure(state="disabled")
            self.status.set("查重完成")
        self.submit("正在核对完整摘要…",
                    lambda: self.engine.request("duplicates", filter=criteria), show)


def duplicate_summary(source, report):
    def size(value):
        return "未知" if value is None else f"{value:,} B"

    lines = [
        f"来源 · {source}（仅按来源查重，不使用搜索词和属性筛选）",
        f"已核对 {report['entries']:,} 个入口 · {report['records']:,} 份文件记录 · 受保护 {report['protected']:,} 份",
        f"空文件 {report['empty']:,} 份 · 待核验 {report['pending']:,} 份 · 已变化或不可读 {report['skipped_changed']:,} 个入口",
        f"逻辑重复 {size(report['logical_bytes'])} · 预计可释放 {size(report['estimated_free'])} · 实际可用空间变化 {size(report['actual_free'])}",
        f"共 {len(report['groups']):,} 个精确重复组 · 不会清理文件",
    ]
    for index, group in enumerate(report["groups"], 1):
        lines.extend(["", f"第 {index} 组 · 每份 {size(group['size'])} · 逻辑重复 {size(group['logical_bytes'])}"])
        for counter, record in enumerate(group["records"], 1):
            markers = [f"记录 {counter} · 已知入口 {len(record['paths'])} / 系统链接 {record['links']}"]
            if record["protected"]:
                markers.append("备份保护")
            if record["pinned"]:
                markers.append("已标记保留")
            if not record["complete"]:
                markers.append("入口未核全")
            lines.append(" · ".join(markers))
            lines.extend("    " + path for path in record["paths"])
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engine", type=Path)
    parser.add_argument("--home", type=Path)
    parser.add_argument("--self-test", action="store_true", help="Check the bundled engine without opening a window")
    args = parser.parse_args()
    if args.self_test:
        # PyInstaller's Windows GUI bootloader has no stdout/stderr and
        # displays a blocking dialog for unhandled exceptions. Always return
        # a process status so CI can check the packaged app unattended.
        try:
            capabilities = self_test(args.engine)
        except Exception as exc:
            if sys.stderr is not None:
                print(json.dumps({"code": getattr(exc, "code", "SELF_TEST_FAILED")}), file=sys.stderr)
            raise SystemExit(1) from None
        if sys.stdout is not None:
            print(json.dumps(capabilities))
        return
    if tk is None:
        raise SystemExit("请安装带 Tk 的 Python 环境。")
    root = tk.Tk()
    try:
        engine = Engine(args.engine, args.home)
    except (EngineError, OSError, ValueError) as exc:
        root.withdraw()
        messagebox.showerror("PFS", str(exc), parent=root)
        root.destroy()
        raise SystemExit(1) from exc
    Browser(root, engine)
    root.mainloop()


if __name__ == "__main__":
    main()
