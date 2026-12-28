import SwiftUI
import AppKit

struct ArchiveRule: Decodable, Identifiable {
  var rule, source, target, by, state: String
  var cursor, tip, seq: Int
  var task: Int?
  var error: String?
  var id: String { rule }
  var label: String {
    ["queued": "待处理", "ready": "已启用", "paused": "已暂停", "needs_review": "待核对"][state]
      ?? state
  }
}

struct ArchiveSetupView: View {
  @EnvironmentObject var space: Space
  var source: Source
  var body: some View {
    VStack(alignment: .leading, spacing: 16) {
      Text("启用增量归档").font(.title2.bold())
      Text(source.path).font(.callout).textSelection(.enabled)
      Picker("归档维度", selection: $space.archiveField) {
        ForEach(["kind", "year", "place"], id: \.self) { key in
          Text(dimensions[key] ?? key).tag(key)
        }
      }
      Text("请选择同一卷上的空文件夹。PFS 会记住已知的分类，从启用后的新增内容开始归档。")
        .foregroundStyle(.secondary)
      HStack {
        Spacer()
        Button("取消") { space.sheet = nil }.keyboardShortcut(.cancelAction)
        Button("选择分类文件夹…") {
          if let target = space.directory("选择分类文件夹", create: true) {
            space.sheet = nil
            space.preview(["op": "archive-enable", "source": source.id, "target": target, "by": space.archiveField])
          }
        }.keyboardShortcut(.defaultAction)
      }
    }.padding(24).frame(width: 440)
  }
}

struct ArchiveRulesView: View {
  @EnvironmentObject var space: Space
  private func issue(_ action: String, for rule: ArchiveRule, label: String) {
    space.run(["request"], label, body: [
      "action": action, "rule": rule.id, "seq": rule.seq, "task": rule.task ?? 0,
    ])
  }
  private func row(_ rule: ArchiveRule) -> some View {
    let name = space.sources.first(where: { $0.id == rule.source })?.name
    return VStack(alignment: .leading, spacing: 7) {
                HStack {
                  Text(dimensions[rule.by] ?? rule.by).font(.headline)
                  Spacer()
                  Text(rule.label).foregroundStyle(rule.state == "needs_review" ? Color.orange : Color.secondary)
                }
                Text(rule.target).font(.callout).textSelection(.enabled)
                if let name {
                  Text("工作来源 · " + name).font(.caption).foregroundStyle(.secondary)
                }
                Text("已确认事件 \\(rule.cursor) / \\(rule.tip)").font(.caption).foregroundStyle(.secondary)
                if let error = rule.error {
                  Text(Failure(reason: error).localizedDescription).font(.callout).foregroundStyle(.secondary)
                }
                HStack {
                  if rule.state == "paused" {
                    Button("恢复规则") { issue("archive-resume", for: rule, label: "正在重新扫描") }
                  } else {
                    Button("暂停规则") { issue("archive-pause", for: rule, label: "正在暂停") }
                  }
                  if rule.task != nil {
                    Button("略过待核对项…") { space.archiveSkip = rule }
                  }
                }.disabled(!space.busy.isEmpty)
                Divider()
              }.accessibilityElement(children: .contain)
  }
  var body: some View {
    VStack(alignment: .leading, spacing: 16) {
      Text("增量归档").font(.title2.bold())
      Text("从来源的右键菜单启用新规则。暂停期间新增的分类会记入基线，恢复后继续处理已登记的待办。")
        .font(.callout).foregroundStyle(.secondary)
      if space.archives.isEmpty {
        Text("尚无归档规则").foregroundStyle(.secondary).padding(.vertical)
      } else {
        ScrollView {
          VStack(alignment: .leading, spacing: 18) {
            ForEach(space.archives) { rule in
              row(rule)
            }
          }
        }.frame(maxHeight: 360)
      }
      HStack {
        Text(space.busy.isEmpty ? space.status : space.busy + "…")
          .font(.caption).foregroundStyle(.secondary).lineLimit(1)
        Spacer()
        Button("核对并处理待办") {
          space.run(["request"], "正在核对归档", body: ["action": "archive-run"])
        }.disabled(space.archives.isEmpty || !space.busy.isEmpty)
        Button("完成") { space.sheet = nil }.keyboardShortcut(.defaultAction)
      }
    }.padding(24).frame(width: 600)
      .alert("略过该待办？", isPresented: Binding(get: { space.archiveSkip != nil }, set: { if !$0 { space.archiveSkip = nil } })) {
        Button("取消", role: .cancel) { space.archiveSkip = nil }
        Button("保留现状并略过") {
          if let skip = space.archiveSkip { issue("archive-skip", for: skip, label: "正在登记略过") }
          space.archiveSkip = nil
        }
      } message: {
        Text("PFS 会记录你的处置，并保留该分类的基线。这个动作不会创建、恢复或删除文件。")
      }
  }
}
