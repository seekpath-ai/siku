# siku-sync-relay

Siku 多端同步的中继服务。它提供 WebRTC 信令、账户与设备认证、加密邮箱离线投递，以及 E2EE 对象/manifest 存储；协议版本为 **4**，默认启用 E2EE。

服务只保存密文、账户/设备等元数据和对象引用，不持有用户明文数据或客户端 Root Key。

## 功能

- `/v1/signaling` WebSocket：设备发现、SDP/ICE 转发、在线状态。
- 账户与设备：验证码或密码登录、设备列表、改名、移除、归属转移。
- 加密邮箱：按设备队列和账号级持久 WAL 投递，支持 ack、幂等重投和账号字节配额。
- E2EE：设备包装与批准、恢复码、对象存储、manifest、R1/R2 根密钥轮换和对象 GC。
- 存储配额：内置套餐、扩容订单、管理员审核或在线支付。
- 可选 SMTP 验证码、支付宝在线支付、本地/S3 兼容对象存储。

## 架构

```text
客户端
  │ HTTPS / WSS
  ▼
nginx（TLS 终止、限流、WebSocket 反代）
  │
  ▼
siku-sync-relay :8081
  ├── SQLite：账户、设备、订单、邮箱、E2EE 元数据、manifest、对象索引
  └── 对象存储：local 目录 或 S3/MinIO
```

当前线上使用 systemd 原生进程和 nginx；Docker Compose 是可选替代方案。详见[部署文档](../../../docs/relay/deployment.md)。

## 本地启动

```bash
cd src-tauri/crates/sync-relay
cargo run
```

默认监听 `127.0.0.1:8080`。未设置 `RELAY_DB_PATH` 时使用内存 SQLite，重启即丢数据，只适合本地开发。

## 生产部署

- [部署与运维拓扑](../../../docs/relay/deployment.md)
- [环境变量](../../../docs/relay/configuration.md)
- [备份、E2EE cutover、轮换、GC 和 S3/MinIO 迁移](../../../docs/relay/operations.md)
- [协议与客户端兼容](../../../docs/relay/protocol.md)
- [HTTP API](../../../docs/relay/api.md)

当前生产环境的已知路径：

- 二进制：`/opt/siku-sync-relay/siku-sync-relay`
- 环境变量：`/etc/siku-relay.env`
- 服务：`siku-sync-relay.service`
- 元数据库：`/var/lib/siku-relay/relay.sqlite`
- 本地对象目录：`/var/lib/siku-relay/relay.json.objects`
- 公网入口：nginx 443；relay 仅监听 `127.0.0.1:8081`

## 测试

```bash
cd src-tauri/crates/sync-relay
cargo test
```

MinIO/S3 集成测试默认 ignored，需要在设置好 S3 环境变量并启动 MinIO 后显式运行。

## 变更记录

面向用户和运维的版本变化见 [CHANGELOG.md](../../../CHANGELOG.md)。实现级历史以 Git 提交和 tag 为准；当前协议兼容性见[协议文档](../../../docs/relay/protocol.md)。
