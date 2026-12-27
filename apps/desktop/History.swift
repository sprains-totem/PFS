import SwiftUI

extension Space {
  func recoveryKey(create: Bool) -> String? {
    if create {
      let dialog = NSSavePanel()
      dialog.title = "单独保存恢复密钥"
      dialog.message = "不要将密钥放在扫描来源或恢复库中。丢失后无法解密，请另留安全副本。"
      dialog.nameFieldStringValue = "PFS-恢复密钥.pfskey"
      return dialog.runModal() == .OK ? dialog.url?.path : nil
    }
    let dialog = NSOpenPanel()
    dialog.title = "选择恢复密钥文件"
    dialog.canChooseDirectories = false
    dialog.canChooseFiles = true
    return dialog.runModal() == .OK ? dialog.url?.path : nil
  }
  func capture(_ source: Source, new: Bool) {
    guard busy.isEmpty, let vault = directory(new ? "选择空的恢复库目录" : "选择已有恢复库", create: new),
      let key = recoveryKey(create: new)
    else { return }
    confirmation = Confirmation(
      title: "为“\(source.name)”创建加密恢复点？",
      body: "将加密保存此来源最近一次完整扫描中收录的文件和整理关系。逐文件核对，不覆盖原件。未收录、隐藏或扫描后新增的项目不在范围内。同盘历史不能防止整盘损坏。",
      button: "创建并校验"
    ) {
      let start = { self.run(["capture", source.id, vault, key], "正在加密并核验恢复点") }
      if new { self.run(["vault-init", vault, key], "正在初始化恢复库", after: start) } else { start() }
    }
  }
  func history() {
    guard busy.isEmpty, let vault = directory("选择恢复库"), let key = recoveryKey(create: false) else {
      return
    }
    busy = "正在读取历史"
    let args = ["--vault", vault, "--key", key]
    engine.call(args + ["list"], restore: true) { result in
      self.busy = ""
      do {
        self.points = try result.get() as? [JSON] ?? []
        self.recoveryArguments = args
        self.historyStatus = ""
        self.sheet = "history"
      } catch { self.error = error.localizedDescription }
    }
  }
  func inspectPoint(_ id: String, export: Bool) {
    guard busy.isEmpty else { return }
    var cmd = ["verify", id]
    if export {
      guard let out = directory("还原到空文件夹", create: true) else { return }
      cmd = ["export", id, out]
    }
    busy = export ? "正在核验并另存" : "正在完整核验"
    historyStatus = ""
    engine.call(recoveryArguments + cmd, restore: true) { result in
      self.busy = ""
      do {
        let info = try result.get() as? JSON ?? [:]
        if export {
          self.historyStatus = "已另存并核验 \(info["copies"] ?? 0) 个文件，恢复 \(info["links"] ?? 0) 个硬链接。"
        } else {
          self.historyStatus = "已完整解密核验 \(info["objects"] ?? 0) 个对象。"
        }
      } catch { self.historyStatus = error.localizedDescription }
    }
  }
}

struct HistoryView: View {
  @EnvironmentObject var space: Space
  var body: some View {
    VStack(alignment: .leading, spacing: 16) {
      HStack {
        Text("本地恢复点").font(.title.bold())
        Spacer()
        Button("完成") { space.sheet = nil }.disabled(!space.busy.isEmpty)
      }
      Text("仅还原到新的空目录。明文文件可在访达中使用，目录册会保存为 JSON。").foregroundStyle(.secondary)
      if space.points.isEmpty { Text("这个恢复库还没有恢复点。").padding(.vertical, 30) }
      ScrollView {
        LazyVStack(spacing: 12) {
          ForEach(space.points.indices.reversed(), id: \.self) { i in
            let entry = space.points[i]
            let point = entry["id"] as? String ?? ""
            let time = Date(timeIntervalSince1970: (entry["finished"] as? Double ?? 0) / 1000)
            HStack {
              Image(systemName: "clock.arrow.circlepath").foregroundStyle(accent).font(.title2)
              VStack(alignment: .leading, spacing: 5) {
                Text(time.formatted(date: .abbreviated, time: .standard)).bold()
                Text("\(entry["assets"] as? Int ?? 0) 个文件 · \(entry["objects"] as? Int ?? 0) 个内容对象")
                  .foregroundStyle(.secondary)
              }
              Spacer()
              Button("核验") { space.inspectPoint(point, export: false) }
              Button("另存…") { space.inspectPoint(point, export: true) }
            }.padding(12).background(
              Color.secondary.opacity(0.07), in: RoundedRectangle(cornerRadius: 10))
          }
        }.disabled(!space.busy.isEmpty)
      }
      if !space.busy.isEmpty {
        HStack {
          ProgressView().controlSize(.small)
          Text(space.busy)
        }
      }
      if !space.historyStatus.isEmpty {
        Text(space.historyStatus).textSelection(.enabled).lineLimit(4)
      }
    }.padding(25).frame(width: 580, height: 445)
  }
}
