# relay 架构

## 运行拓扑

```text
Siku 客户端
  │ HTTPS / WSS：relay.seekpath.com.cn
  ▼
nginx :443
  │ TLS 终止、登录限流、WebSocket 升级、API 反代
  ▼
siku-sync-relay 127.0.0.1:8081
  ├── /var/lib/siku-relay/relay.sqlite
  └── /var/lib/siku-relay/relay.json.objects/<user_id>/<object_id>
```

当前生产是单台 Linux 虚拟机、单个 relay 进程：

- systemd 管理 `/opt/siku-sync-relay/siku-sync-relay`；
- 环境变量来自 `/etc/siku-relay.env`；
- relay 只监听本机回环，公网入口由 nginx 提供；
- 现网 unit 以 `root` 运行，属于后续可加固项，不是安全建议；
- 在线状态保存在进程内存中，relay 重启后由客户端重新连接恢复。

## 服务职责

### 信令与房间

- WebSocket 入口：`/v1/signaling`；
- 一个账号是一个 room；
- `control` 连接承载在线状态、WebRTC 信令和短暂控制消息；
- `data` 连接承载 `mailbox` 消息和邮箱存量；
- 省略 `role` 时保留旧客户端的合并连接行为；
- 设备在加入房间前会经过 token、设备状态和客户端版本校验。

### 账户与认证

- 邮箱验证码登录是当前客户端主路径，验证码发送入口为 `POST /api/auth/code`；
- 验证码登录时，不存在的邮箱会隐式创建无密码账号；
- 旧的自建 relay 无 SMTP 场景仍保留密码注册/登录；
- 设备 access token 为长期 token，访问控制主要依赖设备是否已移除/撤销，而不是短时间过期；
- 密码使用 Argon2id；旧格式哈希会在密码登录成功时迁移。

具体字段见 [api.md](api.md)。

### 加密邮箱

- 元数据在 SQLite 中，消息正文是客户端密文；
- 按设备队列：每个设备最多保留 500 条，TTL 上限 7 天；
- 账号级 WAL：空 `to_device_id` 且未携带 TTL 的消息不按条数截断，也不因 TTL 过期；
- 带显式 TTL 的账号级旧消息仍遵守旧协议，最多 7 天；
- 分片上传组未完成前使用有限的 30 天保护期；
- ack 后才删除投递记录；支持 `dedup_key` 内容去重；
- 账号配额按邮箱、E2EE 对象和 manifest 的实际占用统一计算。

### E2EE 对象与 manifest

- 客户端在本机持有 Root Key；
- relay 保存恢复码包装、设备包装、设备批准状态、密文对象和密文 manifest；
- 快照 manifest 包含数据库快照对象和附件对象清单；当前客户端同时维护活动附件和已退休附件，relay 只按 `object_refs` 追踪对象引用；
- 当前账号修改 E2EE 状态需要设备已获得 E2EE 授权；
- Root Key 轮换分 R1（只保留当前设备）和 R2（保留所有已授权设备）；R2 要求在线和预检屏障；
- relay 不解析 manifest 明文，不参与客户端密钥计算。

### 对象存储

默认是 local 对象目录：

```text
<RELAY_OBJECTS_DIR>/<user_id>/<object_id>
```

也可以切换到 S3 兼容存储：

```text
<RELAY_S3_PREFIX>/<user_id>/<object_id>
```

默认前缀是 `siku-e2ee/v1`。每个对象的元数据记录：

- `backend`：`local` 或 `s3`；
- 密文摘要；
- 对象大小。

因此使用 S3 后，relay 仍按对象元数据决定从哪个后端读取；切换过程中旧的 local 对象可以继续读取。对象存储配置见 [configuration.md](configuration.md)，迁移和 GC 见 [operations.md](operations.md)。

## 数据边界

| 数据 | 所在位置 | 是否由 relay 解密 |
|---|---|---|
| 账户、设备、订单、套餐、远程租约 | SQLite | 否 |
| 邮箱消息密文与投递状态 | SQLite | 否 |
| E2EE 账户/设备包装、manifest、对象元数据 | SQLite | 否 |
| 数据库快照和附件密文对象 | local 目录或 S3 | 否 |
| 服务端旧 `sync_key` | SQLite，仅旧灰度账号可能残留 | 是历史兼容数据；当前默认流程已移除 |

E2EE 账号的客户端快照、对象和 manifest 都不含交给 relay 的 Root Key。relay 只保存客户端上传的包装和密文。

## 扩展与可靠性边界

- 当前没有 relay 多实例、SQLite 复制或共享在线状态；MinIO/S3 只扩展对象存储，不会自动让 relay 具备高可用；
- relay 使用本地 SQLite WAL，备份和恢复需要同时考虑数据库与对象存储；
- 远程 MinIO 需要 relay 所在主机能访问其私网或 HTTPS 地址；
- nginx 将公网入口与 relay 的内部监听端口隔开；MinIO 不应直接暴露给公网。

部署步骤见 [deployment.md](deployment.md)，备份、轮换、GC 和对象迁移见 [operations.md](operations.md)。
