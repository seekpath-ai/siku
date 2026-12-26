# relay 运维

本文覆盖当前生效的备份/恢复、E2EE 强制切换、根密钥轮换、对象 GC 和对象存储迁移。生产执行前先确认环境变量文件和数据库路径。

## 备份与恢复

当前元数据默认已经合并为一个 SQLite：

```text
/var/lib/siku-relay/relay.sqlite
```

不要沿用旧文档中的“分别备份 mailbox / E2EE SQLite”做法。除非环境变量显式覆盖了 `RELAY_MAILBOX_DB_PATH`、`RELAY_E2EE_DB_PATH`，它们都指向同一个文件。

### 在线取一致性 SQLite 备份

生产主机没有 sqlite3 CLI 时，可用 Python 自带的 SQLite 在线备份：

```bash
mkdir -p /root/siku-relay-backups
python3 - <<'PY'
import sqlite3
src = sqlite3.connect("file:/var/lib/siku-relay/relay.sqlite?mode=ro", uri=True)
dst = sqlite3.connect("/root/siku-relay-backups/relay.sqlite")
src.backup(dst)
dst.close()
src.close()
PY
```

备份还应包括：

```text
/opt/siku-sync-relay/siku-sync-relay
/etc/siku-relay.env
/etc/systemd/system/siku-sync-relay.service
/etc/nginx/sites-available/relay
```

对象存储单独备份：

- local：归档 `/var/lib/siku-relay/relay.json.objects/`；
- MinIO/S3：使用 `mc mirror` 或磁盘快照。

备份时必须是“元数据库 + 对象存储”同一时间点的组合。只恢复数据库、不恢复对应对象，或反之，都会产生不可读对象或悬空引用。

### 恢复

```bash
systemctl stop siku-sync-relay
# 恢复同一批次的 relay.sqlite、对象目录/S3 数据、env、systemd unit 和 nginx 配置
systemctl start siku-sync-relay
curl -fsS http://127.0.0.1:8081/healthz
```

恢复后检查：

```bash
journalctl -u siku-sync-relay -n 100 --no-pager
curl -fsS https://relay.example.com/healthz
```

## 旧版分离存储迁移

如果还有旧部署使用账号 JSON、mailbox SQLite、E2EE SQLite 分离存储，先停 relay、备份全部旧文件，再迁移到新的单一 SQLite：

```bash
RELAY_DB_PATH=/var/lib/siku-relay/relay.sqlite \
RELAY_LEGACY_DB_PATH=/var/lib/siku-relay/relay.json \
RELAY_LEGACY_MAILBOX_DB_PATH=/var/lib/siku-relay/relay.json.mailbox.sqlite \
RELAY_LEGACY_E2EE_DB_PATH=/var/lib/siku-relay/relay.json.e2ee.sqlite \
/opt/siku-sync-relay/siku-sync-relay --migrate-metadata-to-sqlite
```

目标数据库必须是不存在的文件；迁移会校验表行数和 SQLite `integrity_check`。旧 JSON/SQLite 文件保留作回滚，对象目录保持不变。已经完成单库迁移的部署不再需要此命令。

## E2EE 强制切换

当前 relay 默认要求 E2EE。灰度期可以通过 `RELAY_REQUIRE_E2EE=0` 暂缓；当前客户端登录时会发送 `client_requires_e2ee: true`，即使服务端暂不强制，也不会走旧的 `sync_key` 路径。

先查询 rollout：

```bash
curl -fsS \
  -H "Authorization: Bearer $RELAY_ADMIN_TOKEN" \
  https://relay.example.com/api/admin/e2ee/rollout
```

响应包含：

- `e2ee_active`、`e2ee_pending`、`legacy_accounts`；
- `legacy_sync_keys`；
- `unapproved_e2ee_devices`；
- `min_client_version`、`stale_clients`；
- `ready_for_cutover`。

可设置 `RELAY_MIN_CLIENT_VERSION` 作为客户端升级门槛。低于版本或未上报版本的客户端会被 HTTP 426 拒绝。

`RELAY_E2EE_CUTOVER_CONFIRM=1` 会物理清理未迁移账号的旧 mailbox 数据，且不可恢复。切换前必须：

1. 确认 `ready_for_cutover` 或确认剩余 legacy 账号可以放弃；
2. 备份当前 SQLite、对象存储、环境变量和 relay 二进制；
3. 确认用户本地已有同步数据；
4. 再设置 `RELAY_E2EE_CUTOVER_CONFIRM=1` 并重启。

没有设置确认时，relay 仍阻断旧同步并保留旧 mailbox 密文。

## Root Key 轮换

轮换由客户端发起，relay 提供 API 和屏障：

- R1：只保留当前设备，其他 E2EE 设备被撤销；
- R2：保留所有已授权设备，要求目标设备在线并经过 flush/ready 预检；
- 轮换期间普通对象、manifest 和 mailbox 写入进入屏障；
- commit 原子切换 key version、latest manifest 和 wrap；
- R2 的在线要求由 `RELAY_E2EE_R2_REQUIRE_ONLINE` 控制，默认开启。

接口和状态见 [api.md](api.md)，客户端流程和兼容规则见 [protocol.md](protocol.md)。运维侧最重要的是：轮换前备份，轮换期间保持目标设备在线，不要把 R2 降级为 R1 作为自动回退。

## E2EE 对象和 manifest GC

管理员手动触发，默认 dry-run：

```bash
curl -X POST \
  -H "Authorization: Bearer $RELAY_ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"dry_run":true}' \
  https://relay.example.com/api/admin/e2ee/gc
```

确认后使用 `{"dry_run":false}`。

当前规则：

- 只处理 active E2EE 账号；
- 旧 manifest 默认保留 7 天，可通过 `RELAY_E2EE_GC_MANIFEST_RETENTION_DAYS` 调整；
- 无引用对象额外保留 24 小时，可通过 `RELAY_E2EE_GC_OBJECT_GRACE_HOURS` 调整；
- 被当前/保留 manifest、mailbox 消息或未索引旧消息引用的对象不会删除；
- 客户端会在 mailbox deposit 中上报 `object_refs`，没有该字段的旧消息保守保留；
- 后台周期 GC 当前未启用，仍需管理员触发。

GC 需要对象存储和元数据都在线，迁移或 MinIO 故障期间不要执行真实 GC。

## 对象存储迁移到 S3/MinIO

### MinIO 准备

1. 在独立主机或本机回环部署 MinIO：
   - API 端口 `9000`；
   - 控制台端口 `9001`，不对公网开放；
   - 数据目录使用独立磁盘；
   - 远程访问使用 HTTPS 并确保证书可信。
2. 创建 bucket，relay 不会自动创建：

```bash
mc alias set siku http://127.0.0.1:9000 <root-user> <root-password>
mc mb --ignore-existing siku/siku-e2ee
mc anonymous set none siku/siku-e2ee
```

3. 为 relay 创建独立 MinIO 用户，授予 bucket/prefix 的 `GetObject`、`PutObject`、`DeleteObject`、`ListBucket` 权限。
4. 不要启用 bucket versioning；否则 relay 删除对象后旧版本仍占空间，GC 和配额会与桶用量不一致。
5. 配置 relay 的 S3 环境变量，完整变量见 [configuration.md](configuration.md)。

当前 relay 主机的内存和磁盘不适合承载大规模 MinIO；正式扩展建议独立 MinIO 主机或外部 S3/OSS，而不是把 MinIO 和 relay 长期放在同一块系统盘。

### 在线迁移（推荐）

先在 relay 环境变量中设置 `RELAY_OBJECT_STORE=s3` 和 S3 配置，重启 relay。此时：

- 新对象写入 S3；
- 尚未迁移的旧 local 对象仍按元数据中的 `backend=local` 读取；
- 旧对象不会被自动删除。

执行 dry-run：

```bash
curl -X POST \
  -H "Authorization: Bearer $RELAY_ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"dry_run":true,"limit":1000}' \
  "$RELAY_PUBLIC_BASE/api/admin/e2ee/objects/migrate"
```

确认后迁移：

```bash
curl -X POST \
  -H "Authorization: Bearer $RELAY_ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"dry_run":false,"limit":1000}' \
  "$RELAY_PUBLIC_BASE/api/admin/e2ee/objects/migrate"
```

每批默认最多 1000 个对象，重复调用直到没有可迁移的 local 对象。报告中的 `migrated` 和 `bytes_migrated` 是实际切换为 S3 的数量。迁移过程逐对象复制、回读校验，并更新元数据 backend。

迁移完成后：

- 确认对象 API、E2EE 恢复和客户端同步正常；
- 保留本地对象一段时间作为回滚窗口；
- 确认所有对象都已切换后，再归档/清理 `RELAY_OBJECTS_DIR`。在线迁移不会自动删除本地副本，且 relay GC 对 `backend=s3` 对象只会清理 S3 侧。

### 离线迁移

适合维护窗口：

```bash
systemctl stop siku-sync-relay

set -a
. /etc/siku-relay.env
set +a

export RELAY_OBJECT_STORE=s3
cd /opt/siku-sync-relay
./siku-sync-relay --migrate-objects-to-s3

systemctl start siku-sync-relay
```

命令会逐对象复制、校验并回写 S3 backend。失败时本地副本保留，可以修复后重跑。

### 回滚注意

迁移后**不能只把 `RELAY_OBJECT_STORE` 改回 `local`**：已经迁移的对象元数据仍记录 `backend=s3`，relay 在 local 模式下无法读取这些 S3 对象。

回滚需要：

1. 恢复迁移前的 SQLite 备份；
2. 确保本地对象目录仍保留；
3. 把环境变量改回 local 并重启。

如果切到 S3 后又产生了只存在于 S3 的新对象，回滚前还要先把这些对象复制回本地；没有内置的反向迁移命令。MinIO 故障时，已迁移的 S3 对象不会自动回退到 local，因此生产 MinIO 必须有自己的备份和可用性方案。
