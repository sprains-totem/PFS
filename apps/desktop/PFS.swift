import AppKit
import SwiftUI

class AppDelegate: NSObject, NSApplicationDelegate {
  func applicationDidFinishLaunching(_ notification: Notification) {
    NSApp.setActivationPolicy(.regular)
    NSApp.activate(ignoringOtherApps: true)
  }
  func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}
@main struct PFS: App {
  @NSApplicationDelegateAdaptor(AppDelegate.self) var delegate
  @StateObject private var space = Space(home: ProcessInfo.processInfo.environment["PFS_TEST_HOME"])
  var body: some Scene {
    Window("PFS · 个人数据空间", id: "pfs") {
      Library().environmentObject(space).onAppear { space.load() }
    }.defaultSize(width: 1150, height: 720).windowStyle(.hiddenTitleBar)
      .commands {
        CommandGroup(replacing: .newItem) {
          Button("添加来源…") { space.add(backup: false) }.keyboardShortcut("o")
          Button("查重报告") { space.report() }.keyboardShortcut("d", modifiers: [.command, .shift])
        }
      }
  }
}
