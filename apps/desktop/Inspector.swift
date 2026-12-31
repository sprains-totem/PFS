import SwiftUI

final class EditDraft: ObservableObject {
  @Published var place = ""
  @Published var note = ""
  @Published var date = ""
  @Published var name = ""
  @Published var mode = 0
}
struct Inspector: View {
  @EnvironmentObject var space: Space
  var asset: Asset
  @StateObject private var draft = EditDraft()
  private var changes: JSON {
    var values: JSON = [:]
    for (key, value, old) in [
      ("date", draft.date, asset.date_source == "人工更正" ? asset.date : ""),
      ("place", draft.place, asset.place ?? ""), ("note", draft.note, asset.note ?? ""),
    ] where value != old {
      if value.isEmpty { values[key] = NSNull() } else { values[key] = value }
    }
    return values
  }
  var body: some View {
    ScrollView {
      VStack(alignment: .leading, spacing: 13) {
        HStack {
          Text("文件信息").font(.headline)
          Spacer()
          Button {
            space.selected = nil
          } label: {
            Image(systemName: "xmark")
          }.buttonStyle(.plain)
        }
        AssetPreview(asset: asset, height: 135)
        Text(asset.name).font(.title3.bold()).textSelection(.enabled)
        Text("\(asset.kind) · \(bytes(asset.size)) · \(asset.online ? "在线":"离线索引")").font(.callout)
          .foregroundStyle(.secondary)
        HStack {
          Button("打开原件") { space.open(asset) }.buttonStyle(.borderedProminent)
          Button("在访达中显示") { space.open(asset, reveal: true) }
        }.disabled(!asset.online || !space.ready)
        if asset.protected {
          Label("备份位置，受保护", systemImage: "lock.shield").foregroundStyle(.secondary)
        }
        Button(asset.pinned ? "取消保留标记" : "标记保留") {
          space.preview(["op": "pin", "asset": asset.id, "value": !asset.pinned])
        }.disabled(!space.ready || asset.protected)
        Divider()
        Text("已知入口 \(asset.known) 个 · 系统报告 \(asset.links) 个").font(.headline)
        ForEach(space.details["paths"] as? [String] ?? [], id: \.self) { path in
          Text(path).font(.caption).foregroundStyle(.secondary).textSelection(.enabled)
        }
        Text("仅列出当前来源范围内的路径。硬链接共享内容。").font(.caption).foregroundStyle(.secondary)
        Divider()
        Text("日期与地点").font(.headline)
        Text(asset.date + " · " + asset.date_source).foregroundStyle(.secondary)
        TextField("更正日期 YYYY-MM-DD", text: $draft.date)
        TextField("地点", text: $draft.place)
        TextField("备注", text: $draft.note, axis: .vertical).lineLimit(1...4)
        Button("保存更正…") {
          var change = changes
          change["op"] = "edit"
          change["asset"] = asset.id
          space.preview(change)
        }.disabled(!space.ready || changes.isEmpty)
        Text("更正只保存在本机目录册。清空日期后恢复自动取值。").font(.caption).foregroundStyle(.secondary)
        Divider()
        Text("所属集合").font(.headline)
        if let memberships = space.details["sets"] as? [String] {
          ForEach(space.sets.filter { $0.rule == nil }) { set in
            let joined = memberships.contains(set.id)
            HStack {
              Text(set.name).lineLimit(2)
              Spacer()
              Button(joined ? "移出…" : "加入…") {
                space.preview(["op": joined ? "leave" : "join", "asset": asset.id, "set": set.id])
              }.disabled(!space.ready)
            }
          }
        } else {
          Text("正在核对集合成员…").font(.caption).foregroundStyle(.secondary)
        }
        Button("新建集合…") { space.sheet = "save" }.disabled(!space.ready)
      }.padding(18)
    }.task(id: [asset.date, asset.date_source, asset.place, asset.note]) { syncDraft() }
  }
  private func syncDraft() {
    draft.place = asset.place ?? ""
    draft.note = asset.note ?? ""
    draft.date = asset.date_source == "人工更正" ? asset.date : ""
  }
}
struct SaveView: View {
  @EnvironmentObject var space: Space
  @StateObject private var draft = EditDraft()
  var body: some View {
    let name = draft.name.trimmingCharacters(in: .whitespacesAndNewlines)
    let duplicate = space.sets.contains { $0.name == name }
    VStack(alignment: .leading, spacing: 18) {
      Text("保存到我的空间").font(.title2.bold())
      TextField("输入名称", text: $draft.name)
      if duplicate || name.utf8.count > 200 {
        Text(duplicate ? "已有同名集合，请换一个名称。" : "名称不能超过 200 个 UTF-8 字节。")
          .font(.callout).foregroundStyle(.orange)
      }
      Picker("方式", selection: $draft.mode) {
        Text("动态规则").tag(0)
        Text("当前名单").tag(1)
        Text("空集合").tag(2)
      }.pickerStyle(.segmented)
      Text(
        ["新文件符合筛选条件时，会自动显示在这里。", "保存当前 \(space.count) 个文件的名单，之后可以手动调整。", "建立一个空集合，在文件详情中添加成员。"][
          draft.mode]
      ).foregroundStyle(.secondary)
      HStack {
        Spacer()
        Button("取消") { space.sheet = nil }.keyboardShortcut(.cancelAction)
        Button("继续") {
          var intent: JSON = ["op": "save", "name": name, "dynamic": draft.mode == 0]
          if draft.mode != 2 { intent["filter"] = space.criteria }
          space.sheet = nil
          space.preview(intent)
        }.disabled(name.isEmpty || duplicate || name.utf8.count > 200 || !space.ready)
          .keyboardShortcut(.defaultAction)
      }
    }.padding(26).frame(width: 440)
  }
}
struct ReportView: View {
  @EnvironmentObject var space: Space
  var body: some View {
    let report = space.duplicates ?? [:]
    let groups = report["groups"] as? [JSON] ?? []
    VStack(alignment: .leading, spacing: 15) {
      HStack {
        Text("精确重复报告").font(.title.bold())
        Spacer()
        Button("完成") { space.sheet = nil }.keyboardShortcut(.defaultAction)
      }
      Text(
        "当前来源范围 · \(report["entries"] as? Int ?? 0) 个入口 · \(report["records"] as? Int ?? 0) 个文件记录 · \(report["protected"] as? Int ?? 0) 个受保护"
      ).foregroundStyle(.secondary)
      Text("按来源核对，不应用类型、日期和搜索条件。仅比较完整 SHA-256 相同且长度相同的在线文件。").font(.caption)
      HStack {
        VStack(alignment: .leading, spacing: 5) {
          Text("逻辑重复量").foregroundStyle(.secondary)
          Text(bytes(report["logical_bytes"] as? Int ?? 0)).font(.title2.bold())
        }
        Spacer()
        Text("预计可释放量未知\n未执行清理，实际空间变化未知").foregroundStyle(.secondary).multilineTextAlignment(
          .trailing)
      }.padding().background(accent.opacity(0.08), in: RoundedRectangle(cornerRadius: 12))
      Text(
        "\(groups.count) 组精确重复 · \(report["empty"] as? Int ?? 0) 个空文件 · \(report["skipped_changed"] as? Int ?? 0) 个入口需要重扫"
      ).font(.headline)
      ScrollView {
        LazyVStack(alignment: .leading, spacing: 14) {
          ForEach(groups.indices, id: \.self) { index in
            let group = groups[index]
            let copies = group["records"] as? [JSON] ?? []
            Text(
              "\(index+1)   ·   \(copies.count) 份记录   ·   每份 \(bytes(group["size"] as? Int ?? 0))"
            ).font(.headline)
            ForEach(copies.indices, id: \.self) { i in
              let copy = copies[i]
              VStack(alignment: .leading, spacing: 5) {
                Text(
                  copy["protected"] as? Bool == true
                    ? "独立保留 · 备份位置" : (copy["pinned"] as? Bool == true ? "已标记保留" : "工作文件")
                ).foregroundStyle(accent).font(.caption.bold())
                ForEach(copy["paths"] as? [String] ?? [], id: \.self) { path in
                  Text(path).textSelection(.enabled)
                }
              }.padding(.leading)
            }
            Divider()
          }
        }
      }
    }.padding(26).frame(width: 650, height: 565)
  }
}
