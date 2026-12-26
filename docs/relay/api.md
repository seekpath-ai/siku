# relay HTTP API

除健康检查、验证码、注册、登录和 refresh 外，受保护 JSON API 使用：

```text
Authorization: Bearer <access_token>
Content-Type: application/json
```

管理接口使用 `Authorization: Bearer <RELAY_ADMIN_TOKEN>`。relay 的 HTTP body limit 当前为 64MB；E2EE manifest 会随对象数量增长。

## 账户与认证

### 发送邮箱验证码

```text
POST /api/auth/code
{"email":"user@example.com"}
```

- 登录与注册共用；
- 不透露邮箱是否已注册；
- 同一邮箱 60 秒间隔、每日次数限制；
- relay 未配置 SMTP 时返回 503，客户端应回退到密码路径。

### 邮箱验证码登录

```text
POST /api/login
{
  "email":"user@example.com",
  "code":"123456",
  "device_id":"device-a",
  "device_name":"M1 Mac",
  "client_requires_e2ee": true,
  "client_version": "2.2.0"
}
```

邮箱未注册时会隐式创建无密码账号。响应字段：

```json
{
  "access_token": "...",
  "refresh_token": "...",
  "user_id": "...",
  "sync_key": "...",
  "e2ee_state": "active"
}
```

`sync_key` 只对未启用 E2EE 的 legacy 账号返回；E2EE 账号不下发。`client_requires_e2ee` 为当前客户端的兼容声明，`client_version` 用于最低版本门槛。

### 密码注册与登录（旧/无 SMTP 自建 relay）

```text
POST /api/register
{"email":"user@example.com","password":"..."}
```

- 配置了 SMTP 时注册还需要 `code`；
- 未配置 SMTP 时保留旧密码注册流程。

```text
POST /api/login
{"email":"user@example.com","password":"...","device_id":"...","device_name":"..."}
```

设备已属于另一个账号时返回 409，确认归属后使用 `transfer_device: true` 重试。

### refresh token

```text
POST /api/refresh
{"refresh_token":"..."}
```

返回新的 `access_token`、轮换后的 `refresh_token` 和 `user_id`。设备移除/撤销后 refresh token 立即失效。当前设备 access token 是长期 token，撤销主要通过设备记录完成；refresh 流程保留给历史客户端。

## 设备

```text
GET    /api/devices
PATCH  /api/devices/:id
DELETE /api/devices/:id
```

`GET /api/devices` 当前每项包含：

```json
{
  "device_id": "...",
  "name": "...",
  "online": true,
  "last_seen_at": "2026-12-26T22:01:00+08:00",
  "e2ee_has_wrap": true,
  "e2ee_revoked": false
}
```

`e2ee_has_wrap` / `e2ee_revoked` 用于区分“E2EE 已授权”和“仅账号登录”；旧 relay 不返回这些字段。

`PATCH` 接受 `{"name":"..."}`。`DELETE` 会删除设备记录，其 token 和后续 WebSocket 连接立即失效；重新登录会注册为新设备。

## 存储与订单

```text
GET  /api/plans
GET  /api/storage
POST /api/storage/orders
GET  /api/storage/orders
GET  /api/storage/orders/:id/status
GET  /pay/:order_id
```

- `/api/storage` 返回 `used_bytes`、`quota_bytes`、`plan_id`、`expires_at`；
- 用量同时包含 mailbox 和 E2EE 对象/manifest；
- `/api/storage/orders` 创建扩容申请，重复 pending 申请返回既有订单；
- 订单 pending 时会带上 `payment_info`，配置支付宝时可能带 `pay_url`；
- 管理员确认后套餐生效，到期后回落到默认配额。

内置套餐：

| 套餐 | 配额 | 月付 | 年付 |
|---|---|---:|---:|
| free | 1GB | ¥0 | ¥0 |
| plus | 10GB | ¥6 | ¥60 |
| pro | 50GB | ¥15 | ¥150 |
| max | 200GB | ¥30 | ¥300 |

## E2EE

E2EE API 的请求体通常包含客户端生成的密文、设备包装或密钥版本；relay 不解析 Root Key 明文。完整协议语义见 [protocol.md](protocol.md)。

### 状态、引导和恢复

```text
GET  /api/e2ee/status
POST /api/e2ee/bootstrap
POST /api/e2ee/activate
GET  /api/e2ee/key-bundle
GET  /api/e2ee/recovery-wrap
PUT  /api/e2ee/recovery-wrap
POST /api/e2ee/recover
```

- bootstrap 建立 pending 账号、设备 wrap 和恢复码 wrap；
- activate 在首次加密快照提交后激活账号；
- key-bundle 用于新设备恢复；
- recovery-wrap 的 GET/PUT 用于更新恢复码包装；
- recover 用于已有账号的离线恢复码恢复。

### 设备批准

```text
POST /api/e2ee/enroll/begin
GET  /api/e2ee/enroll/pending
GET  /api/e2ee/enroll/:id/status
POST /api/e2ee/enroll/:id/approve
POST /api/e2ee/enroll/:id/reject
GET  /api/e2ee/devices
```

新设备需要已有在线授权设备批准，或者使用恢复码。`GET /api/e2ee/devices` 返回设备公钥、是否有 wrap 和是否撤销。

### 对象

```text
GET /api/e2ee/objects/:id
PUT /api/e2ee/objects/:id?key_version=N
```

- 请求正文为客户端密文对象；
- 轮换 staging 时 PUT 还带 `rotation_id`；
- relay 检查对象是否存在、key version、配额和 manifest/GC 引用。

### Manifest

```text
POST /api/e2ee/manifests
GET  /api/e2ee/manifests/latest
GET  /api/e2ee/manifests/:id
```

active 账号提交普通 manifest 时必须带 `base_manifest_id`；服务端以事务做 CAS。冲突返回 409，客户端应重新获取 latest manifest、合并修改后重试。轮换 staging manifest 使用 `rotation_id`，不进入普通 CAS 路径。当前客户端 manifest 会同时包含数据库快照、活动附件和已退休附件对象引用。

### 名册和根密钥轮换

```text
GET  /api/e2ee/roster
PUT  /api/e2ee/roster
GET  /api/e2ee/rotation/preflight
POST /api/e2ee/rotation/preflight
GET  /api/e2ee/rotation/preflight/:id
POST /api/e2ee/rotation/preflight/:id/ready
POST /api/e2ee/rotation/preflight/:id/abort
POST /api/e2ee/rotation/begin
GET  /api/e2ee/rotation/status
POST /api/e2ee/rotation/commit
POST /api/e2ee/rotation/abort
```

- R1：`current_device_only`，只保留发起设备；
- R2：`all_devices`，保留已批准设备并需在线/预检屏障；
- rotation 期间普通写入进入屏障。

## 远程租约

用于跨设备远程通道所有权：

```text
GET  /api/remote/lease?channel=...
POST /api/remote/lease/acquire
POST /api/remote/lease/renew
POST /api/remote/lease/release
```

租约默认 90 秒，范围 30–600 秒；实际 payload 以当前代码为准。

## 管理接口

需要 `Authorization: Bearer <RELAY_ADMIN_TOKEN>`：

```text
GET  /api/admin/users
PUT  /api/admin/users/:id/quota
GET  /api/admin/orders
POST /api/admin/orders/:id/confirm
POST /api/admin/orders/:id/reject
GET  /api/admin/e2ee/rollout
POST /api/admin/e2ee/gc
POST /api/admin/e2ee/objects/migrate
```

- GC 默认 dry-run；参数为 `dry_run`；
- 对象迁移请求为 `{"dry_run":true,"limit":1000}`，重复调用直到没有 local 对象；
- rollout 报告见 [operations.md](operations.md) 和 [protocol.md](protocol.md)。

## 健康检查

```text
GET /healthz
```

无需鉴权，返回纯文本 `ok`。
