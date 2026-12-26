# relay 协议与兼容

## 版本

当前 relay 协议版本是 **4**（`RELAY_PROTOCOL_VERSION`）。连接加入成功后，服务端发送：

```json
{"type":"server_hello","payload":{"protocol":4}}
```

客户端把缺失 `server_hello` 或 `protocol < 2` 的 relay 视为不支持当前 mailbox 确认语义的旧 relay。旧客户端连接当前 relay 时仍按客户端自己的兼容逻辑工作，但当前 E2EE 强制策略可能阻止其同步。

当前 relay 默认使用 E2EE；客户端登录时会发送 `client_requires_e2ee: true`，relay 不再向这类客户端下发旧的服务端 `sync_key`。

## WebSocket 接入

- 地址：`/v1/signaling`；
- 认证：`Authorization: Bearer <access_token>`；
- 旧客户端使用 `?token=` 查询串仍兼容，但不推荐，token 会进入访问日志；
- 设备必须已注册且未撤销；
- E2EE 账号上，只有已获得 E2EE 设备包装的设备能够进入账号 room。

连接角色：

- `control`：在线状态、WebRTC 信令和短控制消息，不接收 mailbox；
- `data`：`server_hello` 和 mailbox，不接收在线状态和信令；
- 省略 `role`：保留旧客户端的合并连接行为。

## 消息类型

客户端到服务端：

```text
join
signal
relay
mailbox_deposit
mailbox_poll
mailbox_ack
mailbox_deposit_status
pong
```

服务端到客户端：

```text
server_hello
peer_online
peer_offline
presence
signal
relay
mailbox_batch
mailbox_deposit_ack
mailbox_deposit_status
ping
error
```

`signal` / `relay` 只做转发；`mailbox_*` 的 payload 对 relay 是不透明密文。E2EE 账号的 mailbox 载荷不能由 relay 解密。

## 邮箱持久化语义

- 每条消息有 `message_id`；同 ID 重投是幂等的；
- 可按内容提交不透明 `dedup_key`，同账号相同 `dedup_key` 重复投递不会存第二份；
- 按设备队列最多保留 500 条；
- 账号级 `to_device_id=""` 且未携带 TTL 的 WAL 消息不按条数截断、不因 TTL 过期；
- 带显式 TTL 的账号级消息是旧协议语义，cap 到 7 天；
- 未完成的分片组保留 30 天后可回收；
- `mailbox_deposit` 落库后回 ack（成功或拒绝），客户端可据 ack 清本地 outbox；
- `mailbox_poll` 只标记 delivered，ack 才删除；60 秒未 ack 会重新投递；
- `mailbox_deposit_status` 用于客户端在 ack 延迟或丢失时查询消息是否已落库；
- 单次 mailbox poll 的字节上限约为 8MB，超过会拆成多个 batch；
- 账号配额按邮箱、E2EE 对象和 manifest 的实际占用计算；配额不足时新的 mailbox deposit 返回 quota 错误，幂等重投不重复占额度。

`mailbox_batch` 的帧大小、轮询上限和 TTL 行为属于当前协议语义；客户端实现应使用 ack 和 `mailbox_deposit_status` 处理超时，不应依赖消息只发送一次。

## E2EE 相关协议

### 对象

- `PUT /api/e2ee/objects/:id?key_version=N` 写入密文对象；
- `GET /api/e2ee/objects/:id` 读取；
- 轮换 staging 阶段会附带 `rotation_id`；
- 对象 ID 由客户端生成/派生，relay 只校验格式、key version、配额和引用关系。

### Manifest

- active 账号保存普通 manifest 时必须携带 `base_manifest_id`；
- 服务端在事务内比较当前 latest manifest；不一致返回 409，客户端应重新读取、合并后重试；
- 轮换 staging manifest 使用 `rotation_id` 路径；
- 当前 manifest 引用对象、活跃附件对象和已退休附件对象都由客户端在 manifest 的 `objects` 引用列表中提交，relay 不解析加密 manifest 明文。

### 轮换屏障

- R1 只保留发起设备；
- R2 保留所有已授权设备，需要在线检查和 flush/ready 预检；
- 轮换期间普通对象、manifest 和 mailbox 写入进入屏障；
- commit 原子切换 key version、latest manifest 和 wrap；
- 详见[运维文档](operations.md)和 [API 文档](api.md)。

## 客户端认证与兼容

access token 是长期 token（设备 access 控制依赖 `account_devices` 的撤销/移除检查），不是短时间过期 token。旧的 refresh token 流程仍保留给历史客户端。

登录请求支持：

- `code`：邮箱验证码路径，未知邮箱会自动建号；
- `password`：遗留的密码路径；自建 relay 无 SMTP 时仍可用；
- `client_requires_e2ee`：客户端声明已停用旧 `sync_key`；
- `client_version`：用于 `RELAY_MIN_CLIENT_VERSION` 门槛；
- `transfer_device`：设备归属冲突确认后的转移重试。

不要伪造只含 `sub` / `device_id` / `exp` 的自签 token：当前 JWT claims 还要求 `jti`，且 WebSocket 和 API 会继续检查设备是否已注册、未撤销以及 E2EE 授权状态。开发联调应使用登录接口或测试辅助代码签发的 token。

## 兼容检查

- `RELAY_MIN_CLIENT_VERSION` 非空时，低于门槛或未上报版本的客户端会收到 HTTP 426；
- rollout 报告位于 `GET /api/admin/e2ee/rollout`；
- `ready_for_cutover` 要求没有 legacy/pending 账号、没有残留旧 `sync_key`、没有未批准的 E2EE 设备，并满足最低版本门槛；
- 旧客户端在默认 E2EE 模式下被阻断；灰度期可临时设置 `RELAY_REQUIRE_E2EE=0`。

协议与 API 的具体字段以当前代码和 [api.md](api.md) 为准。
