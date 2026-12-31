# 单文件加密导入

用 `pfs import` 把一个经明确选择的文件复制到现有加密恢复库。每次新导入生成独立的资产、版本和恢复点。源文件保持原样。恢复工具可以在没有原目录册、源文件和 Worker 的情况下核验和导出原文。

## 从手机交接

Android 端通过系统选择器冻结文件。确认导出后会得到一个**明文 ZIP**，请全程使用可信存储位置。解压到独立空目录，核对手机上显示的操作 ID、文件名、长度和 SHA-256。进入解压目录后执行以下命令。新建恢复库时需要一个空目录和一个位于来源和恢复库之外、尚不存在的密钥文件。已有库跳过初始化。

```sh
pfs vault-init "$VAULT" "$KEY"
pfs import "$VAULT" "$KEY" --source payload.bin < request.json
pfs import "$VAULT" "$KEY" < request.json
```

两次调用使用相同的请求。第一条导入命令读取文件，第二条只查询状态。请保存请求和恢复密钥，密钥与恢复库分开保管。若要在电脑上直接导入任意普通文件，用实际路径替代 `payload.bin`，并按下表生成一次请求。

| 字段 | 说明 |
| --- | --- |
| `op_id` | 为每个新操作生成一个 UUID，重试复用 |
| `source_id` | 为来源项生成的稳定 UUID，不能使用授权 URI 或凭据 |
| `name` | 单个可移植文件名，最多 255 个 UTF-8 字节，不含路径分隔符和 Windows 保留名 |
| `sha256` | 冻结原文的完整 SHA-256，64 位小写十六进制 |
| `size` | 与摘要对应的原文字节数，JSON 整数 |

CLI 从标准输入读取 UTF-8 JSON，拒绝未知字段。用于重试的请求指纹绑定恢复库、导入方式、版本和以上五个字段。原始路径、凭据和临时文件名不写入意图。导入拒绝恢复密钥自身、目录册私有路径、恢复库内部路径、只读副本和受发布角色管理的目标。导入和捕获共用本地恢复库写锁，另一个写入者收到 `VAULT_BUSY` 后可以重试。

## 中断与回执

- `accepted_local` 表示不可变的加密意图已持久保存。重新提交同一份请求将沿用原恢复点、资产和版本 ID。若冻结清单已写完，即使原件下线，原命令仍可从原密文继续发布本地恢复点。
- `committed_local` 表示已完整回读并验证本地恢复点清单和内容。重试会再次核对原文摘要、内容代、操作和资产映射。异指纹复用同一 ID 会返回 `IMPORT_ID_REUSED`。源内容已变化时用新的操作 ID，保留原操作证据。
- 启用相同内容复用时，只考虑通过认证清单引用且完整回读过的对象代。新操作不会复用损坏的代。原操作的对象受损时保留现场、报告错误。当前无自动清理，进程在写入对象和冻结清单之间中止可能留下未引用的密文。
- 仅取回恢复点后，本机可从已认证的导入清单找回原操作回执。没有取回的操作无法查到。该版本按历史点扫描，新导入成本随恢复点数量增长，适合先用小批量资料演练。

## 存储与独立恢复

从回执取出 `point`，按[存储说明](storage.md)配置独立目标和凭据。用 `pfs-storage publish` 发布恢复点，另建空目录并用 `fetch` 取回。目标回读成功仅说明这份内容可读取，不会把手机队列标成已同步。示例中的 `$COPY` 与 `$OUT` 均为独立的空目录。

```sh
pfs-storage --binding "$BINDING" publish "$VAULT" "$KEY" "$POINT" --allow-test-writes --initialize
pfs-storage --binding "$BINDING" fetch "$COPY" "$KEY" "$POINT"
pfs-restore --vault "$COPY" --key "$KEY" verify "$POINT"
pfs-restore --vault "$COPY" --key "$KEY" export "$POINT" "$OUT"
```

仅在首次初始化已核对的独立测试目标时使用 `--initialize`。导出目录包含明文 `files/import/<asset>/<name>` 与 `pfs-catalog.json`。手机后台上传、生产同步终态、GC 和原件释放尚未开放。

## 验证记录

[导入回归](../scripts/import-check.py)使用合成文件在本地、MinIO RELEASE.2025-04-22T22-12-26Z 和 WsgiDAV 4.3.3 验证重复发布零新增、停服后重建回执、独立解密核验。macOS 上还在持久化意图、冻结清单、发布恢复点三个时点强制终止进程，验证每次重试保持原 ID 和单一恢复点。未做实体断电实验。

```sh
cargo build --locked --release --workspace
python3 scripts/import-check.py --interrupt
python3 scripts/import-check.py --minio /path/to/verified/minio
```
