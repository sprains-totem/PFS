import AppKit
import SwiftUI

@main struct DesktopSmoke {
  @MainActor static func main() throws {
    let app = NSApplication.shared
    app.setActivationPolicy(.accessory)
    let args = CommandLine.arguments
    var model = Space(home: args[1])
    if args[2] == "--busy-only" {
      var result: Result<Any, Error>?
      model.engine.call(["request"], ["action": "list"]) { result = $0 }
      let deadline = Date().addingTimeInterval(10)
      while result == nil && Date() < deadline {
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
      }
      if case .failure(let failure as Failure) = result {
        precondition(failure.reason == "SPACE_BUSY", "Unexpected error \(failure.reason)")
        print("PASS desktop reports Worker ownership")
        return
      }
      fatalError("Expected SPACE_BUSY from the bundled core")
    }
    let root = Library().environmentObject(model).frame(width: 1150, height: 720)
    let view = NSHostingView(rootView: root)
    let window = NSWindow(
      contentRect: NSRect(x: 0, y: 0, width: 1150, height: 720), styleMask: [.borderless],
      backing: .buffered, defer: false)
    window.contentView = view
    func wait(_ done: () -> Bool) {
      let until = Date().addingTimeInterval(12)
      repeat {
        RunLoop.current.run(until: Date().addingTimeInterval(0.05))
        if let error = model.error { fatalError(error) }
        if done() { return }
      } while Date() < until
      fatalError("Timed out")
    }
    model.load()
    wait { model.assets.count == 8 }
    model.navigate("相册", "photos", ["kind": "图片"])
    wait { model.count == 3 }
    model.navigate("全部文件", "all")
    wait { model.assets.count == 8 }
    model.selected = model.assets.first { $0.name.contains("杭州") }?.id
    model.inspect()
    wait { model.details["known"] != nil }
    model.text = "杭州"
    model.search()
    wait { model.count == 1 }
    model.text = ""
    model.load()
    wait { model.count == 8 }
    RunLoop.current.run(until: Date().addingTimeInterval(0.5))
    view.layoutSubtreeIfNeeded()
    let bitmap = view.bitmapImageRepForCachingDisplay(in: view.bounds)!
    view.cacheDisplay(in: view.bounds, to: bitmap)
    try bitmap.representation(using: .png, properties: [:])!.write(
      to: URL(fileURLWithPath: args[2]))
    model.report()
    wait { model.sheet == "report" }
    precondition((model.duplicates?["groups"] as? [JSON])?.count == 1)
    model.sheet = nil
    // Exercise the command bridge independently of native alert dismissal.
    // A SwiftUI cancel callback can otherwise overwrite the next status while
    // this test is already simulating a second user action.
    model = Space(home: args[1])
    model.load()
    wait { model.ready && model.assets.count == 8 }
    let base = URL(fileURLWithPath: args[1]).deletingLastPathComponent()
    let selected = model.assets.first { $0.name.contains("杭州") }!
    model.selected = selected.id
    model.inspect()
    wait { model.details["known"] != nil && model.ready }
    let before = try Data(contentsOf: URL(fileURLWithPath: selected.path))
    func approval(_ intent: JSON, _ title: String) -> Confirmation {
      model.preview(intent)
      wait { model.confirmation != nil }
      let result = model.confirmation!
      precondition(result.title.contains(title), result.title)
      model.confirmation = nil
      return result
    }
    func apply(_ intent: JSON, _ title: String) {
      let rev = model.revision!
      let proposal = approval(intent, title)
      proposal.accept()
      wait { model.ready && model.revision! > rev }
    }
    let pin: JSON = ["op": "pin", "asset": selected.id, "value": true]
    _ = approval(pin, "标记保留")
    precondition(model.item?.pinned == false)
    model.preview(pin)
    precondition(!model.busy.isEmpty)
    model.selected = model.assets.first { $0.id != selected.id }?.id
    wait { model.busy.isEmpty }
    precondition(model.confirmation == nil && model.status.contains("已切换选择"), model.status)
    precondition(model.assets.first { $0.id == selected.id }?.pinned == false)
    model.selected = selected.id
    model.inspect()
    wait { model.details["known"] != nil }
    apply(pin, "标记保留")
    precondition(model.item?.pinned == true)
    apply(["op": "edit", "asset": selected.id, "date": "2024-02-29", "place": "浙江", "note": "故地重游"], "保存资料")
    precondition(model.item?.place == "浙江" && model.item?.date == "2024-02-29")
    apply(["op": "save", "name": "精选", "dynamic": false], "精选")
    let set = model.sets.first { $0.name == "精选" }!
    apply(["op": "join", "set": set.id, "asset": selected.id], "加入")
    wait { (model.details["sets"] as? [String])?.contains(set.id) == true }
    apply(["op": "leave", "set": set.id, "asset": selected.id], "移出")
    wait { (model.details["sets"] as? [String])?.contains(set.id) == false }
    apply(["op": "save", "name": "固定相册", "dynamic": false, "filter": ["kind": "图片"]], "固定相册")
    apply(["op": "save", "name": "浙江影像", "dynamic": true, "filter": ["place": "浙江"]], "浙江影像")
    let photos = model.sets.first { $0.name == "固定相册" }!
    let rule = model.sets.first { $0.name == "浙江影像" }!
    model.navigate(photos.name, photos.id, ["set": photos.id])
    wait { model.ready && model.assets.count == 3 }
    model.navigate(rule.name, rule.id, rule.rule!)
    wait { model.ready && model.assets.count == 1 }
    apply(["op": "forget", "set": rule.id], "移除")
    precondition(model.assets.count == 8 && model.sets.count == 2 && model.navigation == "all")
    // An external catalog revision after loading the page must invalidate a new preview.
    var response: Result<Any, Error>?
    model.engine.call(["request"], ["action": "preview", "intent": ["op": "save", "dynamic": false, "name": "外部集合"]]) {
      response = $0
    }
    wait { response != nil }
    let changed = try response!.get() as! JSON
    response = nil
    model.engine.call(["request"], ["action": "commit", "plan": changed["plan"]!]) { response = $0 }
    wait { response != nil }
    _ = try response!.get()
    model.preview(["op": "forget", "set": set.id])
    let timeout = Date().addingTimeInterval(10)
    while model.error == nil && Date() < timeout {
      RunLoop.current.run(until: Date().addingTimeInterval(0.05))
    }
    precondition(model.error == Failure(reason: "STALE_PLAN").localizedDescription)
    precondition(model.confirmation == nil)
    model.error = nil
    wait { model.ready && model.sets.count == 3 }
    let manual = base.appendingPathComponent("手动归档")
    try FileManager.default.createDirectory(at: manual, withIntermediateDirectories: false)
    let intent: JSON = ["op": "archive", "target": manual.path, "by": "place", "filter": model.criteria]
    let cancelled = approval(intent, "创建 1 个硬链接")
    precondition(cancelled.body.contains("跳过 7 项"))
    precondition(cancelled.body.contains(manual.appendingPathComponent("浙江/杭州西湖.jpg").path))
    precondition(try! FileManager.default.contentsOfDirectory(atPath: manual.path).isEmpty)
    apply(intent, "创建 1 个硬链接")
    precondition(model.status.contains("已创建 1 个分类入口"))
    let linked = manual.appendingPathComponent("浙江/杭州西湖.jpg")
    let linkedData = try Data(contentsOf: linked)
    precondition(linkedData == before)
    let attrs = try FileManager.default.attributesOfItem(atPath: linked.path)
    let sourceAttrs = try FileManager.default.attributesOfItem(atPath: selected.path)
    precondition(attrs[.systemFileNumber] as? Int == sourceAttrs[.systemFileNumber] as? Int)
    model.preview(intent)
    wait { model.busy.isEmpty }
    precondition(model.confirmation == nil && model.status.contains("跳过 8 项"))
    print("PASS desktop changes, cancellation, stale revision, metadata, membership, saved rules and archive receipt")
    let target = URL(fileURLWithPath: args[1]).deletingLastPathComponent().appendingPathComponent("分类")
    try FileManager.default.createDirectory(at: target, withIntermediateDirectories: false)
    let source = model.sources.first!
    model.preview(["op": "archive-enable", "source": source.id, "target": target.path, "by": "kind"])
    wait { model.confirmation != nil }
    let approval = model.confirmation!
    precondition(approval.title.contains("增量归档"))
    model.confirmation = nil
    approval.accept()
    wait { model.archives.first?.state == "ready" }
    precondition(try! FileManager.default.contentsOfDirectory(atPath: target.path).isEmpty)
    let newFile = URL(fileURLWithPath: source.path).appendingPathComponent("增量报告.pdf")
    try Data("test bytes".utf8).write(to: newFile)
    model.run(["scan"], "正在扫描")
    wait { model.archives.first?.cursor == 1 }
    let output = target.appendingPathComponent("文档/增量报告.pdf")
    let actual = try Data(contentsOf: output)
    precondition(actual == Data("test bytes".utf8))
    try FileManager.default.removeItem(at: output)
    model.run(["scan"], "正在扫描")
    wait { model.archives.first?.cursor == 2 }
    precondition(!FileManager.default.fileExists(atPath: output.path))
    model.sheet = "archive-rules"
    wait { model.sheet == "archive-rules" }
    print("PASS desktop launch, IPC, facets, selection, search, report, archive approval and no backfill")
  }
}
