# 存储传输预览

`pfs-storage` 单独构建，只处理已经生成的加密恢复点。它不会监听源目录、接管发布者、跨设备同步目录或删除对象。适用于经过实测的独占命名空间。存储管理员及其他客户端仍可能修改或删除其中的对象。输出的核验是一次有时间边界的观察。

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
- 取回需要已保存且可信的恢复点 ID、恢复密钥和目标读取权限。自动选最新、跨目标切换、分段续传、云端范围解密、发布者交接和自动清理未启用。不同时向同一空间启动多个发布宿主。别名、同盘和同账号不能证实故障域隔离。

```sh
target/release/pfs-storage --binding target.json probe --allow-test-writes
target/release/pfs-storage --binding target.json publish "$VAULT" "$KEY" "$POINT" --initialize --allow-test-writes
target/release/pfs-storage --binding target.json fetch "$EMPTY_ENCRYPTED_DIR" "$KEY" "$POINT"
target/release/pfs-restore --vault "$EMPTY_ENCRYPTED_DIR" --key "$KEY" export "$POINT" "$EMPTY_OUTPUT"
```

下载目标留有部分文件时，只能继续写入同一个可认证的库。下载中断后，已认证的密文对象可以复用。清单最后落盘。备份取回不依赖原文件树、原目录册、桌面或 Worker。完整回读按密文代核验长度、密文摘要、分块认证和明文摘要。客户端没有释放源文件的功能。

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

```sh
python3 scripts/storage-faults.py
python3 -m pip install 'moto[server]==5.1.17' WsgiDAV==4.3.3 cheroot==11.0.0
python3 scripts/storage-lab.py
python3 scripts/storage-lab.py --minio /path/to/verified/minio
python3 scripts/storage-check.py /path/to/verified/rclone
python3 scripts/interop.py /path/to/verified/rclone
```

rclone 1.70.3 的六个长度向量（0、1、65535、65536、65537、198765 字节）覆盖双方生成及双方解密。恢复点清单、文件名和目录结构由 PFS 格式定义。线上厂商驱动、超大文件分段、加密库整个迁移、跨设备调度与原件释放需要各自验收。
