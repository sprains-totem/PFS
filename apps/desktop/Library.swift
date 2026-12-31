import SwiftUI

let accent = Color(
  nsColor: NSColor(name: nil) { appearance in
    if appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua {
      return NSColor(srgbRed: 0.24, green: 0.82, blue: 0.72, alpha: 1)
    }
    return NSColor(srgbRed: 0.03, green: 0.44, blue: 0.40, alpha: 1)
  })
let dimensions = ["kind": "类型", "year": "年份", "month": "月份", "place": "地点", "ext": "扩展名"]
struct Sidebar: View {
  @EnvironmentObject var space: Space
  func link(_ label: String, _ key: String, _ icon: String, _ filter: JSON = [:]) -> some View {
    Button {
      space.navigate(label, key, filter)
    } label: {
      HStack(spacing: 10) {
        Image(systemName: icon).frame(width: 18).foregroundStyle(
          space.navigation == key ? accent : .secondary)
        Text(label).lineLimit(1)
        Spacer()
      }.padding(.horizontal, 10).frame(height: 32)
        .background(
          space.navigation == key ? accent.opacity(0.13) : Color.clear,
          in: RoundedRectangle(cornerRadius: 7)
        )
        .contentShape(Rectangle())
    }.buttonStyle(.plain)
  }
  var body: some View {
    VStack(alignment: .leading, spacing: 0) {
      HStack(spacing: 10) {
        Image(systemName: "square.stack.3d.up.fill").font(.title2).foregroundStyle(.white).frame(
          width: 34, height: 34
        ).background(accent.gradient, in: RoundedRectangle(cornerRadius: 10))
        VStack(alignment: .leading) {
          Text("PFS").font(.title3.bold())
          Text("个人数据空间").font(.caption).foregroundStyle(.secondary)
        }
      }.padding([.horizontal, .bottom], 12).padding(.top, 18)
      Divider().padding(.vertical, 10)
      ScrollView {
        VStack(alignment: .leading, spacing: 3) {
          link("全部文件", "all", "square.grid.2x2")
          link("相册", "photos", "photo.on.rectangle", ["kind": "图片"])
          link("标记保留", "pinned", "pin", ["pinned": true])
          link("重复文件", "duplicates", "square.on.square", ["duplicates": true])
          HStack {
            Text("来源").font(.caption.bold()).foregroundStyle(.secondary)
            Spacer()
            Menu {
              Button("添加只读目录") { space.add(backup: false) }
              Button("添加受保护的备份目录") { space.add(backup: true) }
            } label: {
              Image(systemName: "plus")
            }
            .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize().help("添加目录")
          }.padding(.horizontal, 10).padding(.top, 22).padding(.bottom, 5)
          ForEach(space.sources.filter { $0.status != "disabled" }) { src in
            link(
              src.name, src.id,
              src.status == "online"
                ? (src.role == "backup" ? "lock.shield" : "folder") : "exclamationmark.triangle",
              ["root": src.id]
            )
            .help(src.path + " · " + src.label)
            .contextMenu {
              Text(src.label)
              if src.status == "online" {
                if src.role == "work" {
                  Button("启用增量归档…") {
                    space.archiveSource = src
                    space.sheet = "archive-enable"
                  }
                }
                Button("新建加密恢复库…") { space.capture(src, new: true) }
                Button("保存恢复点…") { space.capture(src, new: false) }
              }
              Button("停止索引") { space.disable(src) }
            }
          }
          if space.sources.allSatisfy({ $0.status == "disabled" }) {
            Button("选择文件夹…") { space.add(backup: false) }.padding(.leading, 10)
          }
          Text("我的集合与规则").font(.caption.bold()).foregroundStyle(.secondary).padding(.horizontal, 10)
            .padding(.top, 22).padding(.bottom, 5)
          ForEach(space.sets) { set in
            link(
              set.name, set.id, set.rule == nil ? "rectangle.stack" : "slider.horizontal.3",
              set.rule ?? ["set": set.id])
              .contextMenu {
                Button("移除集合…", role: .destructive) {
                  space.preview(["op": "forget", "set": set.id])
                }.disabled(!space.ready)
              }
          }
          Button {
            space.sheet = "save"
          } label: {
            Label("保存当前筛选", systemImage: "plus.circle")
          }.buttonStyle(.plain).foregroundStyle(accent).padding(.leading, 10).padding(.top, 6)
            .disabled(!space.ready)
        }
      }
      Divider().padding(.bottom, 12)
      Label("仅在本机建立索引", systemImage: "lock.shield").foregroundStyle(.secondary).font(.caption)
        .padding(.leading, 8).padding(.bottom, 16)
    }.padding(.horizontal, 12).frame(width: 205).background(.regularMaterial)
  }
}

struct FilterBar: View {
  @EnvironmentObject var space: Space
  var body: some View {
    ScrollView(.horizontal, showsIndicators: false) {
      HStack(spacing: 7) {
        ForEach(["kind", "year", "month", "place", "ext"], id: \.self) { key in
          let buckets = space.facets[key] ?? [:]
          let chosen = space.filter[key] as? String
          if !buckets.isEmpty || chosen != nil {
            if let chosen {
              Button {
                space.filter.removeValue(forKey: key)
                space.load()
              } label: {
                HStack(spacing: 6) {
                  Text((dimensions[key] ?? "") + " · " + (chosen.isEmpty ? "未知" : chosen))
                  Image(systemName: "xmark").font(.caption2)
                }
                .padding(.horizontal, 9).frame(height: 26).background(
                  accent.opacity(0.12), in: Capsule()
                ).foregroundStyle(accent)
              }.buttonStyle(.plain)
            } else {
              Menu {
                ForEach(buckets.keys.sorted(), id: \.self) { value in
                  Button((value.isEmpty ? "未知" : value) + "   \(buckets[value] ?? 0)") {
                    space.filter[key] = value
                    space.load()
                  }
                }
              } label: {
                HStack(spacing: 6) {
                  Text(dimensions[key] ?? key)
                  Image(systemName: "chevron.down").font(.caption2)
                }
                .padding(.horizontal, 10).frame(height: 26).background(
                  Color.secondary.opacity(0.09), in: Capsule())
              }.menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
            }
          }
        }
      }
    }.frame(height: 30)
  }
}
struct Library: View {
  @EnvironmentObject var space: Space
  var body: some View {
    HStack(spacing: 0) {
      Sidebar()
      Divider()
      VStack(alignment: .leading, spacing: 0) {
        HStack(alignment: .center, spacing: 12) {
          VStack(alignment: .leading, spacing: 4) {
            Text(space.title).font(.system(size: 23, weight: .semibold)).lineLimit(1)
            Text("\(space.count) 个文件  ·  \(bytes(space.summary["bytes"] as? Int ?? 0))").font(
              .callout
            ).foregroundStyle(.secondary)
          }
          Spacer()
          TextField(
            "搜索名称、地点或备注",
            text: Binding(
              get: { space.text },
              set: {
                space.text = $0
                space.search()
              })
          ).textFieldStyle(.roundedBorder).frame(
            minWidth: 130, idealWidth: 225, maxWidth: 255
          )
          Button {
            space.grid.toggle()
          } label: {
            Image(systemName: space.grid ? "list.bullet" : "square.grid.2x2")
          }.help("切换显示方式")
          Menu {
            Button("添加来源…") { space.add(backup: false) }
            Button("重新扫描") { space.run(["scan"], "正在扫描") }.keyboardShortcut("r")
            Button("提取照片拍摄日期") { space.run(["enrich"], "正在读取 EXIF") }
            Divider()
            Button("浏览恢复点与还原…") { space.history() }
            Button("查看来源查重报告") { space.report() }.disabled(!space.ready)
            Button("保存当前筛选…") { space.sheet = "save" }.disabled(!space.ready)
            Button("管理增量归档…") { space.sheet = "archive-rules" }
            Menu("生成本地分类目录") {
              ForEach(["kind", "year", "place"], id: \.self) { key in
                Button("按" + (dimensions[key] ?? key) + "…") {
                  if let target = space.directory("选择分类目录", create: true) {
                    space.preview([
                      "op": "archive", "target": target, "by": key, "filter": space.criteria,
                    ])
                  }
                }
              }
            }.disabled(!space.ready)
          } label: {
            Image(systemName: "ellipsis.circle")
          }.menuIndicator(.hidden).fixedSize()
        }.padding(.horizontal, 23).padding(.top, 22)
        if !space.assets.isEmpty || !space.filter.isEmpty {
          HStack {
            FilterBar()
            if space.navigation == "duplicates" { Button("查重报告") { space.report() } }
          }.padding(.horizontal, 23).padding(.vertical, 11)
        } else {
          Spacer().frame(height: 17)
        }
        Divider()
        if space.assets.isEmpty {
          EmptyLibrary()
        } else {
          AssetList()
        }
        Divider()
        HStack {
          if space.busy.isEmpty {
            Text(space.status.isEmpty ? "原位索引不会移动原件，也不能替代备份。" : space.status).foregroundStyle(
              .secondary
            ).lineLimit(1)
            Spacer()
            Button {
              space.run(["scan"], "正在扫描")
            } label: {
              Label("重新扫描", systemImage: "arrow.clockwise")
            }.buttonStyle(.plain)
          } else {
            ProgressView().controlSize(.small)
            Text(space.busy + "…")
            Spacer()
            if space.busy == "正在扫描" { Button("中断") { space.cancel() } }
          }
        }.font(.caption).padding(.horizontal, 20).frame(height: 36)
      }.frame(minWidth: 515, maxWidth: .infinity, maxHeight: .infinity).background(
        Color(nsColor: .textBackgroundColor))
      if let item = space.item {
        Divider()
        Inspector(asset: item).id(item.id).frame(width: 270)
      }
    }.frame(minWidth: 1000, minHeight: 600).background(Color(nsColor: .windowBackgroundColor))
      .tint(accent)
      .sheet(
        isPresented: Binding(get: { space.sheet != nil }, set: { if !$0 { space.sheet = nil } })
      ) {
        if space.sheet == "history" {
          HistoryView()
        } else if space.sheet == "archive-rules" {
          ArchiveRulesView()
        } else if space.sheet == "archive-enable", let source = space.archiveSource {
          ArchiveSetupView(source: source)
        } else if space.sheet == "report" {
          ReportView()
        } else {
          SaveView()
        }
      }
      .alert(item: $space.confirmation) { c in
        Alert(
          title: Text(c.title), message: Text(c.body),
          primaryButton: .default(Text(c.button), action: c.accept),
          secondaryButton: .cancel(Text("取消")) { space.status = "已取消，未写入" })
      }
      .alert(
        "操作未完成",
        isPresented: Binding(get: { space.error != nil }, set: { if !$0 { space.error = nil } })
      ) {
        Button("知道了") { space.error = nil }
      } message: {
        Text(space.error ?? "")
      }
  }
}

struct EmptyLibrary: View {
  @EnvironmentObject var space: Space
  var body: some View {
    let first = space.sources.allSatisfy { $0.status == "disabled" }
    VStack(spacing: 15) {
      ZStack {
        RoundedRectangle(cornerRadius: 28).fill(accent.opacity(0.09)).frame(width: 105, height: 94)
          .rotationEffect(.degrees(-9))
        Image(systemName: first ? "folder.badge.plus" : "magnifyingglass").font(
          .system(size: 48, weight: .light)
        ).foregroundStyle(accent)
      }.padding(.bottom, 10)
      Text(first ? "从一个文件夹开始" : "没有匹配的文件").font(.title2.bold())
      Text(first ? "按类型和时间浏览文件，找出相同内容。\n原件留在原处，所有查询都在本机完成。" : "调整筛选条件，或重新扫描已连接的来源。")
        .multilineTextAlignment(.center).foregroundStyle(.secondary).lineSpacing(4)
      Button(first ? "选择文件夹…" : "查看全部文件") {
        if first { space.add(backup: false) } else { space.navigate("全部文件", "all") }
      }.buttonStyle(.borderedProminent).controlSize(.large).padding(.top, 7).disabled(
        !space.busy.isEmpty)
    }.frame(maxWidth: .infinity, maxHeight: .infinity)
  }
}

struct AssetList: View {
  @EnvironmentObject var space: Space
  var body: some View {
    ScrollView {
      LazyVGrid(
        columns: space.grid
          ? [GridItem(.adaptive(minimum: 135), spacing: 10)] : [GridItem(.flexible())],
        spacing: space.grid ? 12 : 2
      ) {
        ForEach(space.assets) { a in
          Group {
            if space.grid {
              VStack(spacing: 8) {
                AssetPreview(asset: a, height: 108)
                Text(a.name).lineLimit(1).truncationMode(.middle)
                Text(bytes(a.size)).font(.caption).foregroundStyle(.secondary)
              }.frame(maxWidth: .infinity).padding(.vertical, 12)
            } else {
              HStack(spacing: 11) {
                Image(systemName: a.symbol).foregroundStyle(a.color).font(.title3).frame(
                  width: 30, height: 30
                ).background(a.color.opacity(0.09), in: RoundedRectangle(cornerRadius: 7))
                VStack(alignment: .leading, spacing: 3) {
                  Text(a.name).fontWeight(.medium).lineLimit(1).truncationMode(.middle)
                  Text(URL(fileURLWithPath: a.path).deletingLastPathComponent().lastPathComponent)
                    .foregroundStyle(.secondary).font(.caption).lineLimit(1)
                }
                Spacer()
                if !a.online {
                  Image(systemName: "externaldrive.badge.exclamationmark").foregroundStyle(.orange)
                }
                if a.protected { Image(systemName: "lock.shield").foregroundStyle(.secondary) }
                if a.pinned { Image(systemName: "pin.fill").foregroundStyle(accent) }
                if a.known > 1 {
                  Label("\(a.known)", systemImage: "link").font(.caption).foregroundStyle(
                    .secondary)
                }
                Text(a.date).foregroundStyle(.secondary).monospacedDigit().frame(width: 90)
                Text(bytes(a.size)).foregroundStyle(.secondary).frame(
                  width: 80, alignment: .trailing)
              }.padding(.horizontal, 10).frame(height: 49)
            }
          }.contentShape(Rectangle()).background(
            space.selected == a.id ? accent.opacity(0.12) : Color.clear,
            in: RoundedRectangle(cornerRadius: 8)
          )
          .onTapGesture(count: 2) { space.open(a) }
          .onTapGesture {
            space.selected = a.id
            space.inspect()
          }
          .contextMenu {
            Button("打开原件") { space.open(a) }
            Button("在访达中显示") { space.open(a, reveal: true) }
          }
        }
      }.padding(12)
      if space.cursor != nil {
        Button("载入下一页") { space.load(more: true) }.padding(.bottom).disabled(!space.ready)
      }
    }
  }
}
