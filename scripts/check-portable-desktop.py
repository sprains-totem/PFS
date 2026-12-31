#!/usr/bin/env python3
"""Exercise the shared desktop UI through a native Tk event loop and real Core."""
import argparse
import hashlib
import os
from pathlib import Path
import json
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "apps/portable-desktop"))
from engine import Engine


def snapshot(root):
    return {p.name: (hashlib.sha256(p.read_bytes()).hexdigest(), p.stat().st_mtime_ns)
            for p in root.iterdir()}


def packaged_self_test(binary):
    """The release desktop entry point must work without a Tk display."""
    entry = ROOT / "apps/portable-desktop/main.py"
    result = subprocess.run(
        [sys.executable, str(entry), "--self-test", "--engine", str(binary)],
        capture_output=True, text=True, timeout=30,
    )
    assert result.returncode == 0, (result.returncode, result.stdout, result.stderr)
    capabilities = json.loads(result.stdout)
    assert capabilities["host"] == "pfs" and capabilities["sdk_api"] == 1
    missing = subprocess.run(
        [sys.executable, str(entry), "--self-test", "--engine",
         str(Path(binary).with_name("pfs-missing"))],
        capture_output=True, text=True, timeout=30,
    )
    assert missing.returncode != 0
    assert "ENGINE_MISSING" in missing.stderr


def smoke(binary, gui):
    packaged_self_test(binary)
    with tempfile.TemporaryDirectory(prefix="pfs-desktop-") as temp:
        parent = Path(temp).resolve()
        source = parent / "合成 资料"
        source.mkdir()
        anchor = source / "照片-001.jpg"
        anchor.write_bytes(b"duplicate")
        (source / "照片-002.jpg").write_bytes(b"duplicate")
        os.link(anchor, source / "照片-003.jpg")
        for i in range(109):
            (source / f"文件-{i:03d}.txt").write_bytes(f"fixture-{i}".encode())
        before = snapshot(source)
        engine = Engine(binary, parent / "catalog")
        report = engine.call("add", source)
        assert report["scan"]["entries"] == 112, report
        assert report["scan"]["reads"] == 111, report
        page = engine.request("list")
        assert len(page["page"]["items"]) == 100 and page["page"]["cursor"]
        p2 = engine.request("list", cursor=page["page"]["cursor"])
        assert len(p2["page"]["items"]) == 11
        image = engine.request("list", filter={"text": "照片", "kind": "图片"})
        assert len(image["page"]["items"]) == 2, image
        assert image["summary"]["facets"]["kind"] == {"图片": 2}
        row = next(row for row in image["page"]["items"] if row["known"] == 2)
        assert engine.request("details", asset=row["id"])["known"] == 2
        original = Path(engine.request("original", asset=row["id"])["path"])
        # Rust canonical paths may use the Windows extended-length prefix.
        # Check the directory and hard-link identity, including the distinction
        # from a separate copy that has exactly the same bytes.
        assert original.read_bytes() == b"duplicate"
        assert original.parent.samefile(source)
        assert original.samefile(anchor)
        assert not original.samefile(source / "照片-002.jpg")
        duplicates = engine.request("duplicates")
        assert len(duplicates["groups"]) == 1 and len(duplicates["groups"][0]["records"]) == 2
        if gui:
            import tkinter as tk
            from main import ALL, Browser, messagebox, filedialog
            root = tk.Tk()
            root.report_callback_exception = lambda kind, value, tb: errors.append((kind, value))
            original_info, original_error = messagebox.showinfo, messagebox.showerror
            dialogs, errors = [], []
            messagebox.showinfo = lambda *args, **kwargs: dialogs.append(args)
            messagebox.showerror = lambda *args, **kwargs: errors.append(args)
            original_ask, original_confirm = filedialog.askdirectory, messagebox.askyesno
            try:
                browser = Browser(root, engine)

                def wait(expected_error=None):
                    expires = time.monotonic() + 25
                    while browser.pending and time.monotonic() < expires:
                        root.update()
                        time.sleep(.025)
                    root.update()
                    assert not browser.pending, "Timed out waiting for Core"
                    if expected_error is not None:
                        assert len(errors) == 1 and expected_error in str(errors.pop()), errors
                    assert not errors, errors

                def fill(**values):
                    def complete():
                        dialog = next(w for w in root.winfo_children() if hasattr(w, "inputs"))
                        for field, value in values.items():
                            widget = dialog.inputs[field]
                            if widget.winfo_class() == "TCombobox":
                                widget.set(value)
                            else:
                                widget.delete(0, tk.END)
                                widget.insert(0, value)
                        dialog.ok()
                    root.after(100, complete)

                approvals = []
                def confirm(title, detail, **kwargs):
                    approvals.append((title, detail))
                    return approved
                approved = False
                messagebox.askyesno = confirm

                wait()
                assert len(browser.rows) == 100 and "图片" in browser.boxes["kind"]["values"]
                root.geometry("760x450")
                root.update()
                for widget in (browser.pin_button, browser.edit_button, browser.membership_button,
                               browser.collection_box, browser.details, browser.next, browser.reset):
                    assert widget.winfo_ismapped(), widget.winfo_class()
                    assert widget.winfo_rootx() + widget.winfo_width() <= root.winfo_rootx() + root.winfo_width()
                    assert widget.winfo_rooty() + widget.winfo_height() <= root.winfo_rooty() + root.winfo_height()
                root.geometry("1080x690")
                root.update()
                browser.next_page()
                wait()
                assert len(browser.rows) == 11 and browser.page == 2
                browser.previous_page()
                wait()
                assert browser.page == 1 and len(browser.rows) == 100
                browser.text.set("照片")
                assert browser.next.instate(["disabled"])
                browser.inputs["kind"].set("图片")
                browser.refresh()
                wait()
                assert len(browser.rows) == 2
                browser.items.selection_set(row["id"])
                browser.inspect()
                wait()
                assert "2 个已知入口" in browser.details.get("1.0", "end")
                second_row = next(item for item in browser.rows.values() if item["id"] != row["id"])
                browser.inspect()
                browser.items.selection_set(second_row["id"])
                wait()
                assert browser.details.get("1.0", "end").startswith(second_row["name"])
                browser.duplicates()
                wait()
                assert browser.status.get() == "查重完成"
                report = next(w for w in browser.report.winfo_children() if isinstance(w, tk.Text))
                detail = report.get("1.0", "end")
                assert "逻辑重复 9 B" in detail and "预计可释放 未知" in detail
                assert "实际可用空间变化 未知" in detail and "仅按来源查重" in detail
                assert "已知入口 2 / 系统链接 2" in detail
                # Stale selections must never cause a preview or a commit on another item.
                browser.items.selection_set(row["id"])
                root.update()
                browser.pin_button.invoke()
                browser.items.selection_set(second_row["id"])
                wait()
                assert not approvals and "切换" in browser.status.get()
                browser.items.selection_set(row["id"])
                root.update()
                browser.pin_button.invoke()
                wait()
                assert not browser.chosen()["pinned"] and "取消" in browser.status.get()
                approved = True
                browser.pin_button.invoke()
                wait()
                assert browser.chosen()["pinned"] and "保留" in browser.status.get()
                browser.pin_filter.invoke()
                wait()
                assert list(browser.rows) == [row["id"]]
                browser.pin_filter.invoke()
                wait()
                assert len(browser.rows) == 2
                browser.items.selection_set(row["id"])
                root.update()
                fill(date="2024-02-29", place="杭州", note="旅行影像")
                browser.edit_button.invoke()
                wait()
                assert browser.chosen()["date"] == "2024-02-29"
                assert browser.chosen()["place"] == "杭州" and browser.chosen()["note"] == "旅行影像"
                assert "杭州" in approvals[-1][1]
                for mode, name in (("空白集合", "精选"), ("当前结果", "相册"), ("动态规则", "筛选")):
                    fill(name=name, mode=mode)
                    browser.collection_button.invoke()
                    wait()
                assert len(browser.sets) == 3 and len(browser.collection_box["values"]) == 3
                fill(name="精选", mode="空白集合")
                browser.collection_button.invoke()
                wait("同名集合")
                manual = next(key for key, value in browser.sets.items() if value["name"] == "精选")
                static = next(key for key, value in browser.sets.items() if value["name"] == "相册")
                dynamic = next(key for key, value in browser.sets.items() if value["rule"])
                browser.items.selection_set(row["id"])
                root.update()
                # Selecting a collection is inert. A fresh query is needed even
                # when the user has not opened the details pane after loading.
                browser.collection_box.set(static)
                browser.collection_box.event_generate("<<ComboboxSelected>>")
                assert not browser.pending
                approved = False
                browser.membership_button.invoke()
                wait()
                assert "移出" in approvals[-1][0] and static in approvals[-1][1]
                approved = True
                browser.collection_box.set(manual)
                browser.collection_box.event_generate("<<ComboboxSelected>>")
                browser.membership_button.invoke()
                wait()
                assert "加入" in approvals[-1][0]
                set_id = browser.sets[manual]["id"]
                assert set_id in engine.request("details", asset=row["id"])["sets"]
                browser.membership_button.invoke()
                wait()
                assert "移出" in approvals[-1][0]
                assert set_id not in engine.request("details", asset=row["id"])["sets"]
                browser.inputs["view"].set(manual)
                browser.refresh()
                wait()
                assert not browser.rows
                browser.forget_button.invoke()
                wait()
                assert len(browser.sets) == 2 and "移除" in browser.status.get()
                browser.text.set("失配条件")
                browser.inputs["view"].set(dynamic)
                browser.refresh()
                wait()
                assert len(browser.rows) == 2 and browser.text.get() == "照片"
                assert browser.query.instate(["disabled"])
                browser.inputs["view"].set(ALL)
                browser.refresh()
                wait()
                assert not browser.query.instate(["disabled"])
                browser.items.selection_set(row["id"])
                root.update()
                # Modify the catalog outside the UI after the list was read.
                external = engine.request("preview", intent={"op":"save", "name":"另一进程", "dynamic":False})
                engine.request("commit", plan=external["plan"])
                prior = len(approvals)
                browser.pin_button.invoke()
                wait("已变化")
                assert not browser.rows and len(approvals) == prior
                browser.refresh()
                wait()
                assert browser.rows[row["id"]]["pinned"]
                if browser.supports("archive"):
                    destination = parent / "分类"
                    destination.mkdir()
                    filedialog.askdirectory = lambda **kwargs: str(destination)
                    approved = False
                    fill(by="地点")
                    browser.archive_button.invoke()
                    wait()
                    assert not list(destination.iterdir())
                    _, message = approvals[-1]
                    assert str(destination / "杭州") in message and "跳过 1 项" in message, message
                    assert "不能作为独立备份" in message and "共 2 项" in message
                    approved = True
                    fill(by="地点")
                    browser.archive_button.invoke()
                    wait()
                    assert next((destination / "杭州").iterdir()).samefile(anchor)
                    assert "已创建 1 个分类入口" in browser.status.get()
                    prior = len(approvals)
                    fill(by="地点")
                    browser.archive_button.invoke()
                    wait()
                    assert len(approvals) == prior and "跳过 2 项" in browser.status.get()
                else:
                    assert browser.archive_button.instate(["disabled"])
                if browser.supports("archive_queue"):
                    incremental = parent / "增量归档"
                    incremental.mkdir()
                    filedialog.askdirectory = lambda **kwargs: str(incremental)
                    browser.inputs["root"].set(next(iter(browser.sources)))
                    browser.refresh()
                    wait()
                    fill(by="地点")
                    browser.enable_archive()
                    wait()
                    assert len(browser.archives) == 1 and browser.archives[0]["state"] == "ready"
                    assert not list(incremental.iterdir())
                    browser.modify_rule(browser.archives[0], "archive-pause")
                    wait()
                    assert browser.archives[0]["state"] == "paused"
                    browser.modify_rule(browser.archives[0], "archive-resume")
                    wait()
                    assert browser.archives[0]["state"] == "ready" and not list(incremental.iterdir())
                    browser.items.selection_set(row["id"])
                    root.update()
                    fill(place="湖畔")
                    browser.edit_button.invoke()
                    wait()
                    assert browser.archives[0]["state"] == "queued"
                    approved = False
                    browser.run_archive()
                    wait()
                    assert not list(incremental.iterdir())
                    approved = True
                    browser.run_archive()
                    wait()
                    assert browser.archives[0]["state"] == "ready" and "新建 1 个入口" in browser.status.get()
                    links = [p for p in incremental.rglob("*") if p.is_file()]
                    assert len(links) == 1 and links[0].samefile(anchor)
                    links[0].unlink()
                    browser.scan()
                    wait()
                    assert "扫描并处理增量归档" in approvals[-1][0]
                    assert not links[0].exists()
                    print("PASS incremental archive baseline, pause and resume, queue cancellation and no backfill")
                print("PASS native UI pins, edit, duplicate collection names, fresh join/leave,"
                      " static/dynamic membership, cancellation, stale revision, archive capability and receipts")
                second = parent / "second"
                second.mkdir()
                (second / "marker.txt").write_text("authorized")
                filedialog.askdirectory = lambda **kwargs: str(second)
                browser.add_source(backup=True)
                wait()
                assert dialogs and any("second" in name and "备份" in name for name in browser.sources)
                assert not report.winfo_exists()
                browser.text.set("")
                browser.inputs["kind"].set(ALL)
                browser.inputs["root"].set(next(name for name in browser.sources if "second" in name))
                browser.refresh()
                assert not browser.rows and not browser.items.selection()
                wait()
                assert len(browser.rows) == 1 and next(iter(browser.rows.values()))["protected"]
                browser.text.set("未命中")
                browser.reset.invoke()
                wait()
                assert len(browser.rows) == 1 and browser.active["root"] in browser.sources.values()
                browser.duplicates()
                wait()
                scoped = next(w for w in browser.report.winfo_children() if isinstance(w, tk.Text))
                detail = scoped.get("1.0", "end")
                assert "受保护 1 份" in detail and "照片" not in detail and "逻辑重复 0 B" in detail
                messagebox.askyesno = lambda *args, **kwargs: True
                browser.disable()
                wait()
                assert not scoped.winfo_exists() and len(browser.sources) == 1
                assert browser.stop.instate(["disabled"]) and browser.open_button.instate(["disabled"])
                assert (second / "marker.txt").read_text() == "authorized"
                browser.close()
                browser.close()
            finally:
                messagebox.showinfo, messagebox.showerror = original_info, original_error
                filedialog.askdirectory, messagebox.askyesno = original_ask, original_confirm
                try:
                    root.destroy()
                except tk.TclError:
                    pass
        assert snapshot(source) == before
        print("PASS desktop source isolation, Unicode paths, hard-link identity, facets, pages,"
              " original and duplicate report" + (", native UI" if gui else ""))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engine", required=True, type=Path)
    parser.add_argument("--gui", action="store_true")
    options = parser.parse_args()
    smoke(options.engine, options.gui)
