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

                def wait():
                    expires = time.monotonic() + 25
                    while browser.pending and time.monotonic() < expires:
                        root.update()
                        time.sleep(.025)
                    root.update()
                    assert not browser.pending and not errors, errors

                wait()
                assert len(browser.rows) == 100 and "图片" in browser.boxes["kind"]["values"]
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
