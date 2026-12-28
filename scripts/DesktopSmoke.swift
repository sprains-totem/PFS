import AppKit
import SwiftUI

@main struct DesktopSmoke {
  @MainActor static func main() throws {
    let app = NSApplication.shared
    app.setActivationPolicy(.accessory)
    let args = CommandLine.arguments
    let model = Space(home: args[1])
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
