# 加密恢复点库迁移预览

从一个已经发布恢复点的实例迁往独占的空实例。迁移保留历史恢复点的 UUID、密文对象代、路径、硬链接、集合和随点保存的目录快照。切换后，同一个受管命令可追加恢复点，旧实例继续提供历史读取。

适用范围是单台电脑上的一个 `pfs-storage` 安装。使用此版本前，停止向这两个库写入的旧版本、其他设备及外部客户端。旧二进制和服务端管理员可以绕过 PFS 的标记。需要从服务端限制这些写入者，只为此安装保留发布凭据。源和目标要用不同的实例 ID 及实际命名空间。两个名字不能证明物理或账号隔离。测试在指定实例上留下探测键，不会删除旧库、半成品或失败演练的文件。

## 登记并复制

从自己的发布记录准备完整的可信点 UUID 数组 `known.json`。先备份恢复密钥、绑定和发布记录。准备本机磁盘上的私有角色目录 `ROLE`，其父目录须存在。角色目录要与源、目标、捕获库、密钥及恢复输出分开。它记下可信的清单摘要、发布归属和未决阶段。文件含私有的实例与点标识。不要通过云盘同步它或手工回填旧状态。所有命令使用相同目录；复制目录用于核对或备份时，不会获得发布权。

```sh
S=target/release/pfs-storage
"$S" --binding source.json role-adopt --role-home "$ROLE" \
  --key "$KEY" --points-file known.json --allow-test-writes
"$S" role-status --role-home "$ROLE"
"$S" --binding source.json role-copy --role-home "$ROLE" \
  --destination target.json --key "$KEY" --allow-test-writes
```

源连接使用 `PFS_STORAGE_AUTH`。双端命令的目标连接使用 `PFS_STORAGE_DEST_AUTH`。凭据和恢复密钥均不写进角色或作业状态。实例配置、测试残留和凭据注意事项见[存储配置](storage.md)。保留原捕获库可以在切换后生成有正确父点的新恢复点。

- 登记固定库头和每点清单，验证清单认证及完整父链。后端上的 `pfs.publish-owner.json` 使当前版本的普通发布和同步包上传停止向此库写入。加密对象的全量核验在复制及切换时执行。
- 复制开始前，本机先持久记录 `copying` 并暂停发布。副本先写入意图，逐代回读后封存。仅复制已发布点引用的对象。对象条件新建、响应不确定和分段上传遵循相同的[副本规则](storage.md#独立加密副本)。配额目前无法自动查询，请在两端自行确认容量，本机还需放得下最大暂存密文和试恢复内容。
- 失败后用同一绑定、角色目录和恢复密钥重试。改变命名空间须另开实例。若决定放弃，`copying` 阶段可运行 `role-cancel --role-home "$ROLE" --key "$KEY"`，绑定旧源。确认源的可信点仍在后，允许继续由旧源发布。已占用的目标完整保留，另选空目标才能启动不同计划。

## 试恢复和切换

预先创建两个权限为 `0700` 的空目录。二者互不包含，也不包含角色目录或恢复密钥。`TRIAL_POINT` 必须是已登记的恢复点。

```sh
"$S" --binding source.json role-cutover --role-home "$ROLE" \
  --destination target.json --key "$KEY" --trial-point "$TRIAL_POINT" \
  --trial-encrypted "$TRIAL_CIPHER" --trial-output "$TRIAL_PLAIN" --allow-test-writes
```

切换命令独立核对目标的封存标记、完整点集合、清单和每代内容。它再次从目标取回一个点到独立目录，认证并导出原始文件和目录快照。试恢复会留下含原件的明文，请保护两个目录。只有核对两端清单相符后，才会使旧实例退役并原子更新本机当前角色。

在可能派发退役请求前，状态先进入 `sealing`。如果丢失响应、旧源暂时离线或进程中断，写入仍暂停。用相同两端与角色目录，换一对空试恢复目录后重试。此时禁止取消，因为迟到的远端请求仍可能到达。已确认的旧源退役标记也会拒绝同目录中恢复出来的旧写状态。若无法确认两端，保留现场和只读恢复能力。切换后不能把旧库直接改回可写库。需要迁移到另一个空实例时，重新执行复制与切换。

## 切换后发布与读取

对新实例设置 `PFS_STORAGE_AUTH`。下一点使用原捕获库生成，并确保父点已登记。用同一个角色目录发布。

```sh
"$S" --binding target.json role-publish --role-home "$ROLE" \
  "$LOCAL_VAULT" "$KEY" "$POINT" --allow-test-writes
"$S" --binding target.json role-pin --role-home "$ROLE" "$POINT" point.pin
"$S" --binding target.json fetch "$EMPTY_ENCRYPTED" "$KEY" "$POINT" --recovery-pin point.pin
target/release/pfs-restore --vault "$EMPTY_ENCRYPTED" --key "$KEY" export "$POINT" "$EMPTY_OUTPUT"
```

- 发布先登记待核验的点，再上传。返回失败时请保留原输入，按同一点重试。已有点不会重复创建。未核验点拒绝产生读针，也会暂停后续发布与迁移。历史点仍可用可信读针取回。
- `role-pin` 可为当前库或仍保留的旧库导出离线读针。旧库只能导出其曾持有的点。读针包含实例绑定、库头、清单摘要及需要的封存信息，不含密钥或写权限。把它和可信绑定单独保存。恢复时无需角色目录、原捕获库、原目录册、Worker 或另一端的连接。
- 普通副本标记始终保持不变。迁移后的历史封存点仍支持原来的 `--replica-plan` 读取方式。新增点用 `--recovery-pin`。必须检查目标仍是原样封存点集合时，旧版 `replica-verify` 会拒绝包含新增点的目标。
- 如需把角色迁到另一台电脑，当前只支持导出读针后恢复。没有远端共识、自动故障转移或跨机发布接管。更换密钥、容量自动核验、迁移所有工作目录与同步事件或回执、跨设备重绑及清理退役库也未交付。

## 实测

```sh
cargo build --workspace --release --locked
python3 scripts/role-check.py
python3 scripts/role-check.py --minio /path/to/verified/minio
```

可控 HTTP 端点覆盖复制途中和退役请求在途时强制终止进程、损坏目标拒绝接管、拒绝恢复旧写状态、相同点响应丢失后重试、切换后再迁移和提前取消保留目标。MinIO RELEASE.2025-04-22T22-12-26Z 与 WsgiDAV 4.3.3 双向通过，关闭旧服务后仍可追加及独立导出新旧版本。测试使用本机合成资料，未进行实体断电或商业云验收。此演练覆盖 TDD S05 的恢复点库部分。
