"""PFS desktop browser for Windows and Linux."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
from queue import Empty, SimpleQueue
import subprocess
import sys

try:
    import tkinter as tk
    from tkinter import filedialog, messagebox, ttk
except ImportError:  # --self-test must work on a headless Python installation.
    tk = filedialog = messagebox = ttk = None

from engine import Engine, EngineError, self_test


ALL = "全部"
ERRORS = {
    "SPACE_BUSY": "目录册正由另一进程使用，请稍后重试。",
    "CURSOR_EXPIRED": "目录册已变化，请刷新后重新浏览。",
    "ROOT_CHANGED": "来源身份已变化，请核对原目录。",
    "SOURCE_OVERLAP": "来源与其他受管路径重叠。请选择独立目录。",
    "SOURCE_OFFLINE": "来源已离线，请重新连接后扫描。",
    "PERMISSION_REQUIRED": "系统未授予访问权限。",
    "SOURCE_UNAVAILABLE_OR_PROTECTED": "文件当前不可打开，请重新扫描核对。",
    "STALE_PLAN": "文件或路径已变化，请重新扫描。",
}
FACETS = (("kind", "类型"), ("year", "年份"), ("month", "月份"), ("place", "地点"))


class Browser:
    def __init__(self, window, engine):
        self.window, self.engine = window, engine
        self.pool = ThreadPoolExecutor(max_workers=1, thread_name_prefix="pfs-core")
        self.results = SimpleQueue()
        self.pending = False
        self.closing = False
        self.active = {}
        self.cursor = None
        self.page = 1
        self.sources = {}
        self.rows = {}
        self.mutable_controls = []
        self.report = None
        self.history = []
        window.title("PFS 个人数据空间")
        window.geometry("1080x690")
        window.minsize(760, 450)
        window.protocol("WM_DELETE_WINDOW", self.close)
        window.columnconfigure(0, weight=1)
        window.rowconfigure(2, weight=1)
        bar = ttk.Frame(window, padding=(12, 12, 12, 6))
        bar.grid(sticky="ew")
        self.button(bar, "添加来源", self.add_source).pack(side=tk.LEFT, padx=(0, 5))
        self.button(bar, "添加备份来源", lambda: self.add_source(True)).pack(side=tk.LEFT, padx=5)
        self.button(bar, "重新扫描", self.scan).pack(side=tk.LEFT, padx=5)
        self.button(bar, "按来源查重", self.duplicates).pack(side=tk.LEFT, padx=5)
        self.stop = self.button(bar, "停止索引", self.disable)
        self.stop.pack(side=tk.LEFT, padx=5)
        search = ttk.Frame(window, padding=(12, 2, 12, 10))
        search.grid(sticky="ew")
        search.columnconfigure(9, weight=1)
        self.inputs = {}
        self.boxes = {}
        for i, (field, label) in enumerate((("root", "来源"), *FACETS)):
            ttk.Label(search, text=label).grid(column=2*i, row=0, padx=(0, 4), sticky="w")
            var = tk.StringVar(value=ALL)
            box = ttk.Combobox(search, textvariable=var, values=(ALL,), state="readonly",
                               width=17 if i == 0 else 9)
            box.grid(column=2*i+1, row=0, padx=(0, 8), sticky="ew")
            box.bind("<<ComboboxSelected>>", lambda event: self.refresh())
            self.inputs[field], self.boxes[field] = var, box
        self.text = tk.StringVar()
        query = ttk.Entry(search, textvariable=self.text)
        self.mutable_controls.append(query)
        query.grid(column=0, row=1, columnspan=9, sticky="ew", pady=(8, 0), padx=(0, 8))
        query.bind("<Return>", lambda event: self.refresh())
        self.button(search, "搜索 / 刷新", self.refresh).grid(column=9, row=1, sticky="e", pady=(8, 0))
        panel = ttk.Panedwindow(window, orient=tk.HORIZONTAL)
        panel.grid(sticky="nsew", padx=12)
        table = ttk.Frame(panel)
        inspector = ttk.Frame(panel, padding=(10, 0, 0, 0))
        panel.add(table, weight=4)
        panel.add(inspector, weight=2)
        table.rowconfigure(0, weight=1)
        table.columnconfigure(0, weight=1)
        self.items = ttk.Treeview(table, columns=("kind", "date", "size"), selectmode="browse")
        self.items.heading("#0", text="文件名")
        self.items.column("#0", minwidth=120, width=265)
        for key, label, width in (("kind", "类型", 88), ("date", "日期", 96), ("size", "大小", 90)):
            self.items.heading(key, text=label)
            self.items.column(key, minwidth=55, width=width, stretch=False)
        yscroll = ttk.Scrollbar(table, orient=tk.VERTICAL, command=self.items.yview)
        self.items.configure(yscrollcommand=yscroll.set)
        self.items.grid(row=0, column=0, sticky="nsew")
        yscroll.grid(row=0, column=1, sticky="ns")
        self.items.bind("<<TreeviewSelect>>", self.selection)
        self.items.bind("<Double-Button-1>", lambda event: self.open_original() if self.items.identify_row(event.y) else None)
        ttk.Label(inspector, text="文件信息").pack(anchor="w")
        self.details = tk.Text(inspector, wrap="word", width=27, height=12, state="disabled")
        self.details.pack(fill="both", expand=True, pady=(6, 8))
        actions = ttk.Frame(inspector)
        actions.pack(fill="x")
        self.inspect_button = self.button(actions, "核对已知入口", self.inspect)
        self.inspect_button.pack(side=tk.LEFT, padx=(0, 5))
        self.open_button = self.button(actions, "打开原件", self.open_original)
        self.open_button.pack(side=tk.LEFT)
        foot = ttk.Frame(window, padding=(12, 8, 12, 12))
        foot.grid(sticky="ew")
        self.status = tk.StringVar(value="就绪")
        ttk.Label(foot, textvariable=self.status).pack(side=tk.LEFT)
        self.next = self.button(foot, "下一页", self.next_page)
        self.next.pack(side=tk.RIGHT)
        self.previous = self.button(foot, "上一页", self.previous_page)
        self.previous.pack(side=tk.RIGHT, padx=6)
        self.text.trace_add("write", lambda *_: self.controls())
        self.button(foot, "回到第一页", self.refresh).pack(side=tk.RIGHT, padx=6)
        self.timer = window.after(45, self.poll)
        self.refresh()

    def button(self, parent, title, command):
        element = ttk.Button(parent, text=title, command=command)
        self.mutable_controls.append(element)
        return element

    def close(self):
        if self.closing:
            return
        self.closing = True
        self.window.after_cancel(self.timer)
        self.pool.shutdown(wait=False, cancel_futures=True)
        self.window.destroy()

    def submit(self, label, work, done):
        if self.pending or self.closing:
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
                if getattr(exc, "code", "") in {"PERMISSION_REQUIRED", "CURSOR_EXPIRED", "SOURCE_OFFLINE"}:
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
        for control in self.mutable_controls:
            control.state(["disabled" if self.pending else "!disabled"])
        for box in self.boxes.values():
            box.configure(state="disabled" if self.pending else "readonly")
        changed = self.make_filter() != self.active
        if self.cursor is None or changed:
            self.next.state(["disabled"])
        if self.page == 1 or changed:
            self.previous.state(["disabled"])
        if self.inputs["root"].get() not in self.sources:
            self.stop.state(["disabled"])
        row = self.chosen()
        if not row:
            self.inspect_button.state(["disabled"])
        if not row or not row["online"]:
            self.open_button.state(["disabled"])

    def make_filter(self):
        root = self.sources.get(self.inputs["root"].get())
        out = {"text": self.text.get().strip()}
        if root:
            out["root"] = root
        out.update({field: self.inputs[field].get() for field, _ in FACETS
                    if self.inputs[field].get() != ALL})
        return out

    def clear_results(self):
        self.items.delete(*self.items.get_children())
        self.rows.clear()
        self.cursor = None
        self.page = 1
        self.history.clear()
        self.write_details("选择文件查看位置和保护状态。")

    def refresh(self):
        if self.pending or self.closing:
            return
        # Clear the old scope before the next query, including if it fails.
        self.clear_results()
        self.load(self.make_filter(), None, 1)

    def next_page(self):
        if self.cursor and self.make_filter() == self.active:
            self.load(self.active.copy(), self.cursor, self.page + 1)

    def previous_page(self):
        if self.page > 1 and self.make_filter() == self.active:
            self.load(self.active.copy(), self.history[self.page - 2], self.page - 1)

    def load(self, criteria, cursor, number):
        self.submit("正在读取目录册…",
                    lambda: self.engine.request("list", filter=criteria, cursor=cursor),
                    lambda result: self.render(result, criteria, number, cursor))

    def render(self, result, criteria, number, cursor):
        self.history[number - 1:] = [cursor]
        self.active = criteria
        self.page = number
        page = result["page"]
        self.cursor = page.get("cursor")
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
        self.boxes["root"].configure(values=[ALL, *roots])
        self.inputs["root"].set(selected)
        summary = result["summary"]["facets"]
        for field, _ in FACETS:
            selected = criteria.get(field, ALL)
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
                              values=(row["kind"], row["date"], f'{row["size"]:,} B'))
        self.write_details("选择文件查看位置和保护状态。")
        self.status.set(f'第 {number} 页 · 显示 {len(self.rows)} 项 · 共 {result["summary"]["total"]:,} 项')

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
        text = [row["name"], row["path"], "", f"{row['date_source']} {row['date']}",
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
        if not row:
            return
        criteria = self.active.copy()
        def show(result):
            if self.chosen() is not row:
                self.status.set("已切换选择")
                return
            lines = [row["name"], f'{result["known"]} 个已知入口 / {result["links"]} 个文件系统链接',
                     "", *result["paths"]]
            self.write_details("\n".join(lines))
            self.status.set("已读取入口")
        self.submit("正在读取入口…",
                    lambda: self.engine.request("details", asset=row["id"], filter=criteria), show)

    def open_original(self):
        row = self.chosen()
        if not row or not row["online"]:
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
        messagebox.showinfo("扫描完成", detail, parent=self.window)
        self.refresh()

    def add_source(self, backup=False):
        path = filedialog.askdirectory(parent=self.window, mustexist=True, title="选择只读扫描来源")
        if path:
            self.submit("正在扫描所选目录…",
                        lambda: self.engine.call("add", path, *(["--backup"] if backup else [])), self.scan_report)

    def scan(self):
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
