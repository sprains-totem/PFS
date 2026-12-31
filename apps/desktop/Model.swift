import AppKit
import SwiftUI

typealias JSON = [String: Any]

struct Asset: Decodable, Identifiable, Hashable {
  var id, name, path, kind, date, ext, date_source: String
  var size, known, links, rev: Int
  var place, note: String?
  var online, pinned, protected, verified: Bool
  var symbol: String {
    switch kind {
    case "图片": return "photo"
    case "视频": return "film"
    case "音频": return "waveform"
    case "压缩包": return "archivebox"
    case "文档": return "doc.text"
    default: return "doc"
    }
  }
  var color: Color {
    switch kind {
    case "图片": return .teal
    case "视频": return .purple
    case "音频": return .orange
    case "压缩包": return .brown
    case "文档": return .blue
    default: return .secondary
    }
  }
}
struct Source: Decodable, Identifiable {
  var id, path, role, status: String
  var name: String { URL(fileURLWithPath: path).lastPathComponent }
  var label: String {
    [
      "online": "在线", "offline": "离线", "incomplete": "扫描不完整", "disabled": "已停用", "denied": "需要权限",
      "pending": "待扫描",
    ][status] ?? status
  }
}
struct Saved: Identifiable {
  var id, name: String
  var rule: JSON?
}
struct Confirmation: Identifiable {
  let id = UUID()
  var title, body, button: String
  var accept: () -> Void
}
struct Failure: LocalizedError {
  var reason: String
  var errorDescription: String? {
    let messages = [
      "SPACE_BUSY": "目录册正由另一进程使用。请稍后重试。",
      "UNSUPPORTED_SDK_API": "内置核心与桌面版本不兼容。请重新安装完整应用。",
      "UNSUPPORTED_COMMAND_SCHEMA": "内置核心无法识别此版本的请求。",
      "UNSUPPORTED_CATALOG": "此版本无法打开该目录册。请保留原件，并使用兼容版本。",
      "SOURCE_OVERLAP": "请选择独立的目录，来源、分类目录和应用数据不能互相嵌套。",
      "NOT_EMPTY": "首次创建分类目录时，请选择一个空文件夹。",
      "UNCONFIRMED_RESULT": "无法确认操作结果。请重新读取目录册并核对，勿重复提交。",
      "INVALID_NAME": "集合名称不能为空，且不能超过 200 个 UTF-8 字节。",
      "UNKNOWN_SET": "集合已不存在，请刷新后重试。",
      "STALE_PLAN": "来源或目录册已经变化，请重新扫描并预览。",
      "SOURCE_OFFLINE": "来源离线，请重新连接后扫描。",
      "PERMISSION_REQUIRED": "当前范围无法访问文件，请重新授权。",
      "NEEDS_REVIEW": "有未完成的归档操作，请先核对已有入口。",
      "SOURCE_ROOT_CHANGED": "工作来源已被替换，请核对原目录。",
      "SOURCE_UNAVAILABLE_OR_PROTECTED": "工作文件无法访问，或者属于受保护的备份。",
      "CROSS_VOLUME": "自动归档需要位于同一卷中的工作来源和目标目录。",
      "SHARING_BOUNDARY_CHANGED": "工作来源与分类目录的所有者或共享权限不匹配。",
      "UNSUPPORTED_ACL": "该路径存在额外的访问控制规则，已停止建链。",
      "ACL_UNAVAILABLE": "无法读取路径的访问控制规则，已停止建链。",
      "UNSUPPORTED_FILESYSTEM": "该文件系统无法确认支持安全的本地硬链接归档。",
      "DIRECTORY_UNAVAILABLE": "目录无法访问，请核对是否移走或失去访问权限。",
      "ARCHIVE_BASELINE_MISSING": "归档基线不完整，已停止写入。",
      "ARCHIVE_EVENT_GAP": "归档记录缺失，已停止写入。",
      "ARCHIVE_CHECKPOINT_INVALID": "归档进度与历史记录不一致，已停止写入。",
      "ENTRY_NOT_CONFIRMED": "无法确认上次建链是否完成，系统不会补建此入口。",
      "ARCHIVE_TASK_CHANGED": "归档队列已变化，请刷新后再核对。",
      "BUCKET_CHANGED": "分类目录已被移动或替换，已暂停写入。",
      "RULE_UNAVAILABLE": "规则所需的属性、集合或来源暂时不可用。",
      "ROOT_CHANGED": "目录身份已改变，未自动接管同名路径。",
      "CURSOR_EXPIRED": "目录册已变化，请刷新后重新浏览。",
      "UNKNOWN_BUCKET": "目标已有同名目录，未进行合并。",
      "KEY_IN_SOURCE": "请把密钥保存在来源之外。",
      "KEY_MUST_BE_SEPARATE": "请将密钥与恢复库分开保存。",
      "WRONG_RECOVERY_KEY": "密钥与恢复库不匹配。",
      "UNSAFE_KEY_FILE": "请核对密钥文件格式和仅本人可读写的权限。",
      "MANIFEST_AUTH_FAILED": "清单未通过认证，恢复库可能受损。",
      "EMPTY_DESTINATION_REQUIRED": "请另选一个空目录，不能与恢复库重叠。",
      "ARCHIVE_OVERLAP": "已生成的分类目录不能作为新的扫描来源。",
    ]
    return messages[reason] ?? reason
  }
}
func bytes(_ size: Int) -> String {
  ByteCountFormatter.string(fromByteCount: Int64(size), countStyle: .file)
}

final class Engine: @unchecked Sendable {
  private let queue = DispatchQueue(label: "pfs.commands", qos: .userInitiated)
  private let lock = NSLock()
  private var process: Process?
  private let home: String?
  init(home: String? = nil) { self.home = home }
  func cancel() {
    lock.lock()
    defer { lock.unlock() }
    if let p = process, p.isRunning { p.interrupt() }
  }
  func call(
    _ args: [String], _ body: JSON? = nil, restore: Bool = false,
    completion: @escaping (Result<Any, Error>) -> Void
  ) {
    queue.async {
      let result = Result<Any, Error> {
        let task = Process()
        guard
          let tool = Bundle.main.url(forAuxiliaryExecutable: restore ? "pfs-restore" : "pfs-engine")
        else {
          throw Failure(reason: "找不到内置 PFS 核心")
        }
        task.executableURL = tool
        task.arguments = restore ? args : (self.home.map { ["--home", $0] } ?? []) + args
        let output = Pipe()
        let stdIn = Pipe()
        task.standardOutput = output
        task.standardError = output
        task.standardInput = stdIn
        let data = try body.map { body in
          var request = body
          if !restore && args == ["request"] {
            request["sdk_api"] = 1
            request["command_schema"] = 1
          }
          return try JSONSerialization.data(withJSONObject: request)
        }
        try task.run()
        self.lock.lock()
        self.process = task
        self.lock.unlock()
        defer {
          self.lock.lock()
          self.process = nil
          self.lock.unlock()
        }
        if let data { try stdIn.fileHandleForWriting.write(contentsOf: data) }
        try stdIn.fileHandleForWriting.close()
        let raw = output.fileHandleForReading.readDataToEndOfFile()
        task.waitUntilExit()
        if task.terminationReason == .uncaughtSignal { throw Failure(reason: "操作已中断，重新扫描可继续核对。") }
        let object = try JSONSerialization.jsonObject(with: raw)
        if task.terminationStatus == 2 && restore {
          let failures = (object as? JSON)?["errors"] as? [JSON] ?? []
          throw Failure(reason: "恢复库不完整，发现 " + String(failures.count) + " 个缺失或损坏的对象。")
        }
        if task.terminationStatus != 0 {
          let failure = object as? JSON
          let code = failure?["code"] as? String
          let message = failure?["error"] as? String ?? "任务失败"
          throw Failure(reason: code == "IO_ERROR" || code == "OPERATION_FAILED" || code == "INVALID_JSON" ? message : code ?? message)
        }
        return object
      }
      DispatchQueue.main.async { completion(result) }
    }
  }
}

@MainActor final class Space: ObservableObject {
  let engine: Engine
  @Published var points: [JSON] = []
  @Published var historyStatus = ""
  var recoveryArguments: [String] = []

  @Published var sources: [Source] = []
  @Published var archives: [ArchiveRule] = []
  @Published var archiveSource: Source?
  @Published var archiveField = "kind"
  @Published var archiveSkip: ArchiveRule?
  @Published var assets: [Asset] = []
  @Published var sets: [Saved] = []
  @Published var summary: JSON = [:]
  @Published var details: JSON = [:]
  @Published var filter: JSON = [:]
  @Published var text = ""
  @Published var selected: String?
  @Published var cursor: String?
  @Published var title = "全部文件"
  @Published var navigation = "all"
  @Published var busy = ""
  @Published var status = ""
  @Published var error: String?
  @Published var confirmation: Confirmation?
  @Published var duplicates: JSON?
  @Published var sheet: String?
  @Published var grid = false
  @Published private(set) var revision: Int?
  private var requestID = 0
  private var inspectID = 0
  var ready: Bool { revision != nil && busy.isEmpty && confirmation == nil }
  private var searchWork: Task<Void, Never>?
  var item: Asset? { assets.first { $0.id == selected } }
  var count: Int { summary["total"] as? Int ?? 0 }
  var facets: [String: [String: Int]] { summary["facets"] as? [String: [String: Int]] ?? [:] }
  var criteria: JSON {
    var result = filter
    if !text.isEmpty { result["text"] = text }
    return result
  }
  init(home: String? = nil) { engine = Engine(home: home) }
  func load(more: Bool = false) {
    searchWork?.cancel()
    if more && (cursor == nil || revision == nil) { return }
    revision = nil
    requestID += 1
    let generation = requestID
    var request: JSON = ["action": "list", "filter": criteria]
    if more, let cursor { request["cursor"] = cursor }
    engine.call(["request"], request) { [weak self] result in
      guard let self, generation == self.requestID else { return }
      do {
        guard let data = try result.get() as? JSON, let page = data["page"] as? JSON,
          let rev = page["revision"] as? Int else {
          throw Failure(reason: "数据格式不兼容")
        }
        let decode = JSONDecoder()
        let list = try decode.decode(
          [Asset].self, from: JSONSerialization.data(withJSONObject: page["items"] ?? []))
        self.sources = try decode.decode(
          [Source].self, from: JSONSerialization.data(withJSONObject: data["roots"] ?? []))
        self.archives = try decode.decode(
          [ArchiveRule].self, from: JSONSerialization.data(withJSONObject: data["archives"] ?? []))
        self.sets = (data["sets"] as? [JSON] ?? []).compactMap { v in
          guard let name = v["name"] as? String, let id = v["id"] as? String else { return nil }
          return Saved(id: id, name: name, rule: v["rule"] as? JSON)
        }
        self.summary = data["summary"] as? JSON ?? [:]
        self.cursor = page["cursor"] as? String
        self.assets = more ? self.assets + list : list
        self.revision = rev
        if self.item == nil {
          self.selected = nil
          self.details = [:]
        } else {
          self.inspect()
        }
      } catch {
        self.assets = []
        self.details = [:]
        self.summary = [:]
        self.selected = nil
        self.cursor = nil
        self.error = error.localizedDescription
      }
    }
  }
  func search() {
    searchWork?.cancel()
    revision = nil
    requestID += 1
    searchWork = Task {
      try? await Task.sleep(nanoseconds: 240_000_000)
      if !Task.isCancelled { load() }
    }
  }
  func navigate(_ name: String, _ key: String, _ next: JSON = [:]) {
    title = name
    navigation = key
    filter = next
    text = filter.removeValue(forKey: "text") as? String ?? ""
    selected = nil
    details = [:]
    assets = []
    summary = [:]
    cursor = nil
    load()
  }
  func inspect() {
    details = [:]
    inspectID += 1
    let ticket = inspectID
    let generation = requestID
    guard let selected, revision != nil else { return }
    engine.call(["request"], ["action": "details", "asset": selected, "filter": criteria]) {
      result in
      guard self.selected == selected, ticket == self.inspectID, generation == self.requestID else { return }
      do { self.details = try result.get() as? JSON ?? [:] } catch {
        self.error = error.localizedDescription
      }
    }
  }
  func open(_ asset: Asset, reveal: Bool = false) {
    guard ready, asset.online, assets.contains(asset) else { return }
    let generation = requestID
    let selection = selected
    engine.call(["request"], ["action": "original", "asset": asset.id, "filter": self.criteria]) {
      result in
      guard generation == self.requestID, self.selected == selection else { return }
      do {
        guard let path = (try result.get() as? JSON)?["path"] as? String else { return }
        let url = URL(fileURLWithPath: path)
        if reveal {
          NSWorkspace.shared.activateFileViewerSelecting([url])
        } else {
          NSWorkspace.shared.open(url)
        }
      } catch { self.error = error.localizedDescription }
    }
  }
  func directory(_ title: String, create: Bool = false) -> String? {
    let panel = NSOpenPanel()
    panel.canChooseFiles = false
    panel.canChooseDirectories = true
    panel.canCreateDirectories = create
    panel.prompt = title
    return panel.runModal() == .OK ? panel.url?.path : nil
  }
  func add(backup: Bool) {
    guard let path = directory(backup ? "保护并索引" : "只读索引") else { return }
    run(["add", path] + (backup ? ["--backup"] : []), "正在扫描")
  }
  func run(_ args: [String], _ label: String, body: JSON? = nil, after: (() -> Void)? = nil) {
    guard busy.isEmpty else { return }
    busy = label
    status = ""
    engine.call(args, body) { result in
      self.busy = ""
      do {
        let reply = try result.get() as? JSON ?? [:]
        let scan = reply["scan"] as? JSON ?? reply
        if let entries = scan["entries"] as? Int {
          self.status =
            "枚举 \(entries) 个入口 · 完整读取 \(scan["reads"] ?? 0) 次 · 跳过 \(scan["skipped"] ?? 0) · 错误 \(scan["errors"] ?? 0) · 离线 \(scan["offline"] ?? 0)"
        } else if reply["verified"] as? Bool == true {
          self.status = "已创建恢复点并完整核验 " + String(reply["assets"] as? Int ?? 0) + " 个文件"
        } else {
          self.status = "操作已完成"
        }
        let queue = (scan["archive_queue"] as? [JSON]) ?? (reply["archive_queue"] as? [JSON]) ?? []
        let writes = queue.reduce(0) { $0 + ($1["created"] as? Int ?? 0) }
        let blocked = queue.filter { $0["state"] as? String == "needs_review" }.count
        if writes > 0 { self.status += " · 新建 \(writes) 个分类入口" }
        if blocked > 0 { self.status += " · \(blocked) 条归档规则待核对" }
        after?()
      } catch { self.error = error.localizedDescription }
      self.load()
    }
  }
  func cancel() { engine.cancel() }
  func disable(_ source: Source) {
    confirmation = Confirmation(
      title: "停止索引“\(source.name)”？", body: "该来源的路径和结果将从当前视图移除。原件和已有分类目录会保留。", button: "停止索引"
    ) {
      self.run(["disable", source.id], "正在停用") { self.navigate("全部文件", "all") }
    }
  }
  private func changeDescription(_ intent: JSON, effects: JSON, count: Int) throws
    -> (title: String, body: String, button: String, status: String)
  {
    let path = item?.path ?? ""
    let set = sets.first { $0.id == intent["set"] as? String }
    let sharing = "硬链接共享文件内容，编辑任一入口都会影响其他入口，不能作为独立备份。"
    switch intent["op"] as? String {
    case "archive", "archive-enable":
      guard let target = intent["target"] as? String, let field = intent["by"] as? String,
            let by = dimensions[field] else { throw Failure(reason: "分类目标或维度无效") }
      let scope = "目标 · \(target)\n分类依据 · \(by)"
      if intent["op"] as? String == "archive-enable" {
        guard let source = sources.first(where: { $0.id == intent["source"] as? String })
        else { throw Failure(reason: "SOURCE_OFFLINE") }
        return ("启用增量归档？",
                "工作来源 · \(source.path)\n\(scope)\n\n从下次扫描或分类更正后的新增内容开始创建同卷硬链接。已有内容不会补建。\(sharing)",
                "启用", "已启用增量归档")
      }
      guard let sample = effects["sample"] as? [String], sample.count == min(count, 5),
            let skipped = effects["skipped"] as? Int, skipped >= 0
      else { throw Failure(reason: "分类预览缺少路径或跳过数") }
      let paths = sample.joined(separator: "\n")
      return ("创建 \(count) 个硬链接？",
              "\(scope)\n当前筛选共 \(count + skipped) 项，跳过 \(skipped) 项。\(sharing)\n\n目标路径样例\n\(paths)",
              "创建入口", "已创建 \(count) 个分类入口 · 预览跳过 \(skipped) 项")
    case "save":
      let name = intent["name"] as? String ?? ""
      let mode = intent["dynamic"] as? Bool == true ? "动态规则" : "当前名单"
      let summary = intent["filter"] == nil ? "空集合" : "\(mode)，当前筛选共命中 \(count) 项，包含其他页"
      return ("保存“\(name)”？", "\(summary)。只在本机保存整理关系，原件保留。", "保存", "已保存集合")
    case "pin":
      let label = intent["value"] as? Bool == true ? "标记保留" : "取消保留标记"
      return ("\(label)？", "\(path)\n\n只影响当前内容版本，内容发生变化后标记不会自动延续。", label, "已\(label)")
    case "edit":
      var lines = [path, ""]
      for (key, label) in [("date", "日期"), ("place", "地点"), ("note", "备注")] where intent[key] != nil {
        let value = intent[key] as? String ?? (key == "date" ? "自动" : "清除")
        lines.append("\(label) · \(value)")
      }
      if !archives.isEmpty && (intent["date"] != nil || intent["place"] != nil) {
        lines.append("已启用的增量归档可能会在后续处理时创建新的分类入口。")
      }
      return ("保存资料更正？", lines.joined(separator: "\n"), "保存", "已保存资料，来源文件未修改")
    case "join", "leave":
      guard let set, set.rule == nil else { throw Failure(reason: "UNKNOWN_SET") }
      let label = intent["op"] as? String == "join" ? "加入" : "移出"
      return ("\(label)“\(set.name)”？", "\(path)\n\n只修改集合关系，原件保留。", label, "已\(label)集合")
    case "forget":
      guard let set else { throw Failure(reason: "UNKNOWN_SET") }
      return ("移除“\(set.name)”？", "将移除全部成员关系或规则。原件和其他集合保留。依赖本集合的动态规则可能失效。",
              "移除集合", "已移除集合，原件保留")
    default:
      throw Failure(reason: "不支持该操作")
    }
  }

  func preview(_ intent: JSON) {
    guard ready, let revision, let op = intent["op"] as? String else { return }
    let generation = requestID
    let asset = intent["asset"] as? String
    guard asset == nil || item?.id == asset else { return }
    let current = {
      self.requestID == generation && self.revision == revision && (asset == nil || self.item?.id == asset)
    }
    busy = "正在生成预览"
    engine.call(["request"], ["action": "preview", "intent": intent]) { result in
      self.busy = ""
      guard current() else {
        self.status = "已切换选择，操作已取消"
        return
      }
      do {
        guard let data = try result.get() as? JSON, let plan = data["plan"] as? String, !plan.isEmpty,
              let effects = data["effects"] as? JSON, let count = effects["count"] as? Int, count >= 0
        else { throw Failure(reason: "核心未返回有效预览") }
        guard data["revision"] as? Int == revision else {
          self.load()
          throw Failure(reason: "STALE_PLAN")
        }
        let text = try self.changeDescription(intent, effects: effects, count: count)
        if op == "archive" && count == 0 {
          self.status = "没有可创建的入口 · 跳过 \(effects["skipped"] ?? 0) 项"
          return
        }
        self.confirmation = Confirmation(title: text.title, body: text.body, button: text.button) {
          guard current(), self.busy.isEmpty else {
            self.status = "已切换选择，操作已取消"
            return
          }
          self.busy = "正在应用"
          self.engine.call(["request"], ["action": "commit", "plan": plan]) { result in
            self.busy = ""
            defer { self.load() }
            do {
              guard let receipt = try result.get() as? JSON,
                    receipt["plan"] as? String == plan, receipt["state"] as? String == "committed_local"
              else { throw Failure(reason: "UNCONFIRMED_RESULT") }
              let valid: Bool
              switch op {
              case "archive":
                valid = receipt["count"] as? Int == count
              case "archive-enable":
                valid = receipt["archive_rule"] is String && receipt["archive_state"] as? String == "enabled"
              case "save":
                valid = receipt["id"] is String
              default:
                valid = receipt["ok"] as? Bool == true
              }
              guard valid else { throw Failure(reason: "UNCONFIRMED_RESULT") }
              if op == "forget" && self.navigation == intent["set"] as? String {
                self.title = "全部文件"
                self.navigation = "all"
                self.filter = [:]
                self.text = ""
              }
              self.status = text.status
            } catch {
              self.status = "请核对操作结果"
              self.error = error.localizedDescription
            }
          }
        }
      } catch { self.error = error.localizedDescription }
    }
  }
  func report() {
    guard ready else { return }
    let generation = requestID
    busy = "正在核对重复文件"
    var scope: JSON = [:]
    if let root = filter["root"] { scope["root"] = root }
    engine.call(["request"], ["action": "duplicates", "filter": scope]) { result in
      self.busy = ""
      guard generation == self.requestID else { return }
      do {
        self.duplicates = try result.get() as? JSON
        self.sheet = "report"
      } catch { self.error = error.localizedDescription }
    }
  }
}
