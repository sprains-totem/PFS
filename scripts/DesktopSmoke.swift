import AppKit
import SwiftUI

@main struct DesktopSmoke {
  @MainActor static func main() throws {
    let app = NSApplication.shared
    app.setActivationPolicy(.accessory)
    let args = CommandLine.arguments
    let model = Space(home: args[1])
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
    print("PASS desktop launch, IPC, facets, selection, search, report")
  }
}
