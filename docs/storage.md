# 存储传输预览

`pfs-storage` 单独构建，处理已经生成的加密恢复点和[跨设备目录日志预览的加密包](sync-preview.md#存储传输)。它不会监听源目录、接管同步发布者、跨设备同步目录或删除对象。加密恢复点支持[单机主库迁移](recovery-migration.md)。适用于经过实测的独占命名空间。存储管理员及其他客户端仍可能修改或删除其中的对象。输出的核验是一次有时间边界的观察。

## 配置与运行

```sh
cargo build --release --locked -p pfs-storage -p pfs-restore
```

为每个目标使用单独的绑定 JSON。下面的例子使用 S3 的路径式桶地址。WebDAV 使用 `plugin: "webdav"` 和集合 URL。本地参考实现使用 `plugin: "local"` 和绝对目录。`region` 仅 S3 必填。

```json
{
  "instance": "backup-home-1",
  "plugin": "s3",
  "root": "https://s3.example.invalid/bucket/",
  "prefix": "pfs-space",
  "region": "us-east-1",
  "binding_rev": 1
}
```

- 请提前创建所选命名空间。在 WebDAV 或本地的命名空间中创建 `probe/`、`objects/`、`points/` 三个集合。本地库使用独立的全新目录。S3 不需要创建实际目录。
- 仅在本机为命令提供 `PFS_STORAGE_AUTH` 环境变量。S3 为访问密钥 ID 和秘密访问密钥，WebDAV 为用户名和密码，中间用英文冒号分隔。S3 临时会话令牌尚未接入。配置文件和回执均不保存凭据。本机进程环境仍需保护，当前未接入系统钥匙串。HTTP 仅用于回环地址的本机测试。
- 每次发布都重新验证权限、条件创建、回读及分页发现。主动测试在目标上留下 `probe/` 和 `points/probe-*.bin`。输出中的 `residual` 包含所有可能写入的探测键。关闭自动删除。
- 首次在空目标发布时显式使用 `--initialize`。已有头文件必须和本地库完全一致。先完整认证回读所有对象，最后写入并重新发现清单。源库的 `staging/transfer/` 保留任务绑定、可能派发的写入记录和成功核验。返回非零时保留同一配置和源库，排除故障后运行同一命令。重试只复用核验相符的不可变密文，同名内容不符会停下。凭据轮换可提高 `binding_rev` 后重试。改变根需新实例 ID。
- 取回需要已保存且可信的恢复点 ID、恢复密钥和目标读取权限。已支持按固定点解密区间。自动选最新、跨目标切换、发布者交接和自动清理未启用。不同时向同一空间启动多个发布宿主。别名、同盘和同账号不能证实故障域隔离。

```sh
target/release/pfs-storage --binding target.json probe --allow-test-writes
target/release/pfs-storage --binding target.json publish "$VAULT" "$KEY" "$POINT" --initialize --allow-test-writes
target/release/pfs-storage --binding target.json fetch "$EMPTY_ENCRYPTED_DIR" "$KEY" "$POINT"
target/release/pfs-restore --vault "$EMPTY_ENCRYPTED_DIR" --key "$KEY" export "$POINT" "$EMPTY_OUTPUT"
```

下载目标留有部分文件时，只能继续写入同一个可认证的库。下载中断后，已认证的密文对象可以复用。清单最后落盘。备份取回不依赖原文件树、原目录册、桌面或 Worker。完整回读按密文代核验长度、密文摘要、分块认证和明文摘要。客户端没有释放源文件的功能。

## S3 分段续传

S3 密文对象达到 16 MiB 时使用原生分段上传。分段通常为 8 MiB，体积更大时按协议允许的分段数增长。对象定位和加密格式保持不变。本地、WebDAV 和较小的 S3 对象仍按完整密文对象重试。

- 每次真正需要分段时，先实测上传、列分段、条件完成和回读。探测会尝试以不同字节完成一个已占用的探测键，必须得到条件拒绝并证明原字节未变。失败时返回 `MULTIPART_DISABLED`，小对象能力仍按独立结果报告。只有新建的测试会话可由探测中止，业务对象和业务会话不会自动删除。
- 用同一恢复点、实例和作业状态目录重试。状态文件固定目标范围、插件契约、会话、输入密文摘要、长度以及每段摘要和回执。凭据可轮换，根或输入变化时拒绝续传。状态文件含对象定位和会话标识，请当作私有数据保留。状态无需交给存储服务。
- 每次恢复都遍历服务端分段清单。两边记录吻合的部分可以跳过。只有服务端记下的分段，会在同一会话发送同一段密文。完成返回未知时，下一次从头核实已完成对象。完成返回 HTTP 200 仍会检查 XML 正文。对象必须完整回读并独立认证，ETag 仅作服务端分段引用。
- 服务端让会话过期、撤销权限或丢失上传 ID 时会保留本机证据。丢失启动响应可能留下无法定位的空会话。已经记下的会话如果消失且对象也未出现，返回 `MULTIPART_SESSION_UNAVAILABLE`。当前不自动更换该会话或清理残留。上传使用有限的请求超时，未提供带宽控制或自动退避调度。

## 验证

测试只用回环端点、合成文件和临时账号。测试运行前先构建 release 工作区。

| 环境 | 实测 |
| --- | --- |
| 本地参考适配器 | 空文件、条件创建、范围、分页、完整发布和独立恢复 |
| MinIO RELEASE.2025-04-22T22-12-26Z | 私有桶拒绝匿名读，以上测试通过 |
| Moto 5.1.17 | 机制模拟。以上读写测试通过，不用于证明线上鉴权 |
| WsgiDAV 4.3.3 与 Cheroot 11.0.0 | 拒绝匿名读，以上测试通过 |
| rclone serve 1.70.3 | S3 和 WebDAV 可发现及回读。未证明条件新建，不能发布 |
| 可控 S3 故障端点 | 忽略创建条件、缺下一页、循环游标、错误 Range、弱 ETag、拒权、已写入后断连、改绑新根、损坏取回 |
| MinIO 原生分段 | 20 MiB 合成文件分段发布、加密副本及明文取回 |
| 可控 S3 分段故障端点 | 第二段接收后终止进程、逐段重传次数、撤权、轮换配置、拒绝改绑和不兼容状态、无效分页、同名竞争、HTTP 200 内嵌错误、完成响应丢失 |

```sh
python3 scripts/storage-faults.py
python3 scripts/multipart-check.py
python3 -m pip install 'moto[server]==5.1.17' WsgiDAV==4.3.3 cheroot==11.0.0
python3 scripts/storage-lab.py
python3 scripts/storage-lab.py --minio /path/to/verified/minio
python3 scripts/multipart-check.py --minio /path/to/verified/minio
python3 scripts/storage-check.py /path/to/verified/rclone
python3 scripts/interop.py /path/to/verified/rclone
```

rclone 1.70.3 的六个长度向量（0、1、65535、65536、65537、198765 字节）覆盖双方生成及双方解密。恢复点清单、文件名和目录结构由 PFS 格式定义。线上厂商、大于常用桌面文件大小的上传、托管目录主存储切换、跨设备调度与原件释放需要各自验收。

## 读取恢复点中的字节区间

使用来自可信记录的点 UUID 和资产 UUID。资产 UUID 可从已核验恢复点的 `pfs-restore inspect` 输出中取得。受单机发布角色管理的库还需传入此前导出的 `--recovery-pin`。读取独立副本时可传入离线保存的 `--replica-plan`。

```sh
target/release/pfs-storage --binding target.json read "$KEY" "$POINT" "$ASSET" 65529 22 \
  --recovery-pin "$PIN" > range.bin
```

偏移和长度以明文字节计，每次最多 16 MiB。空读和越尾读在校验对象后返回 EOF。命令先核验恢复点清单，再按清单中的对象代读取校验头和覆盖请求的认证块。从偏移零所在块开始时，头和数据合并读取。全部请求块通过后才向标准输出写明文。命令失败时应检查退出状态，shell 重定向仍可能已经创建空文件。

HTTP 区间读取要求强 ETag。每个数据请求使用同一个 `If-Match` 值，并核对响应的 ETag、`206` 状态、精确 `Content-Range` 和实际长度。服务拒绝授权、对象换代或返回错误区间时直接失败。服务缺少强 ETag 或忽略 Range 时，可显式添加 `--max-whole-bytes N`，允许下载一个不超过 N 字节的完整密文对象。整件回退还会核对明文和密文摘要。该上限单独约束整件下载，之前的区间请求、库头、清单、可信标记和 HTTP 开销另计。浏览器和本机的链接、权限及存储空间仍由调用者管理。

MinIO RELEASE.2025-04-22T22-12-26Z 与 WsgiDAV 4.3.3 均通过同一组字节检查，以下仅统计对象 GET 的响应体。样本整件为 524,537 字节。

| 读取内容 | 对象密文字节 | GET 次数 |
|---|---:|---:|
| 文件开头 1 字节 | 65,584 | 1 |
| 跨两个完整块的 22 字节，含首块 | 131,136 | 1 |
| 跨两个完整块的 22 字节，从第二块开始 | 131,136 | 2 |
| 文件尾部实际返回 9 字节 | 121 | 2 |
| 空读或越尾 | 32 | 1 |

```sh
python3 scripts/range-check.py --minio /path/to/verified/minio
```

脚本另外模拟撤权、弱 ETag、忽略 Range、响应区间错误、传输长度错误、两次请求之间换代及内容损坏，并检查失败时无明文输出。[Android 联调](android.md#已运行的验证)覆盖模拟器经 HTTPS 直读本机 MinIO 和 WsgiDAV。商业云仍需独立验收。

## 独立加密副本

使用 `replica-plan`、`replica-copy` 和 `replica-verify` 复制一组完整的已发布恢复点。请先停止源库发布，准备独占的空目标，并从自己的发布记录整理完整的点 UUID 列表。列表为 JSON 字符串数组。计划中的点列表必须与源库分页结果相符，且覆盖所有父点。无需复制未被任何已发布点引用的孤立对象。复制期间保持两端无其他写入者。

```sh
target/release/pfs-storage --binding source.json replica-plan \
  --destination destination.json --key "$KEY" --points-file points.json --plan replica-plan.json
target/release/pfs-storage --binding source.json replica-copy \
  --destination destination.json --key "$KEY" --plan replica-plan.json \
  --state "/path/to/new-local-job" --allow-test-writes
target/release/pfs-storage --binding destination.json replica-verify \
  --key "$KEY" --plan replica-plan.json
target/release/pfs-storage --binding destination.json fetch "$EMPTY_ENCRYPTED_DIR" "$KEY" "$POINT" \
  --replica-plan replica-plan.json
```

源库使用 `PFS_STORAGE_AUTH`，复制时目标使用 `PFS_STORAGE_DEST_AUTH`。单独核验或读取目标时，目标凭据由 `PFS_STORAGE_AUTH` 提供。请将作业目录、密钥和可信计划放在两库之外。计划钉住库头、每个清单的密文摘要和两端绑定。计划本身不含密钥，但会暴露实例名称和点 UUID，应离线妥善保存。

- 严格校验目录、对象代、历史父点和目标分页。目标先写入 `replica.intent.json`，再复制库头和去重后的不可变对象。所有对象及清单均核验后，才条件创建 `replica.complete.json`。两个标志内容相同。未完成时，取回与新版独立恢复工具会拒绝读取。
- 作业目录记录所有业务写入可能派发的键。中断或响应未知时保留现场，排查后使用相同计划和作业目录重试。已存在的对象和清单必须完整核验，程序不会覆写或删除损坏对象。目标核验无需连回源库。两个状态文件都被删除或替换时，读取需要独立保存的计划才能检测这类变更。
- 本地副本还可直接运行 `pfs-restore --vault "$LOCAL_REPLICA" --key "$KEY" --replica-plan replica-plan.json list`。从副本取回到普通本地恢复库后，已安装的清单和密文仍可独立使用。
- 此功能保留源库及其角色，无法切换托管主存储。它不提供跨后端一致快照、权威多端回执或删除。同一路径和可识别的范围重叠会被拒绝。异名服务、代理和同一底层账号可能指向同一故障域，操作者需另行核实。目标为支持分段的 S3 时，副本沿用分段续传规则。

```sh
python3 scripts/storage-lab.py --minio /path/to/verified/minio --cross-backend
python3 scripts/storage-faults.py
```

本机 MinIO 和 WsgiDAV 双向复制测试在停掉源服务后，使用目标独立取回两点并校验历史版本、资产身份、手动集合、动态规则和硬链接。故障端点测试在服务接收对象后强制终止复制进程，另覆盖写入响应未知、封存前中断、损坏对象及更换目标。未做实体断电测试。
