# siku-sync-relay

Siku 多端同步的官方中继服务。职责三块：**WebRTC 信令转发**（设备发现 + SDP/ICE）、**账户服务**（注册/登录/设备管理）、**加密邮箱**（离线投递，SQLite 持久化）。服务只接触密文与账户元数据，**不接触用户明文数据**。

> ⚠️ 迁移说明：旧账号的 `sync_key` 仍在迁移期存在；新客户端启用 E2EE 后会生成客户端 Root Key、上传加密对象快照并调用 `POST /api/e2ee/activate`，服务器随即删除 `sync_key` 和旧 mailbox 数据。relay 默认要求 E2EE，启动时即删除未迁移账号的明文 `sync_key`；灰度期可设置 `RELAY_REQUIRE_E2EE=0` 暂缓。完成客户端发布验证后设置 `RELAY_E2EE_CUTOVER_CONFIRM=1` 才会物理清理未迁移账号的旧 mailbox 密文（清理前必须备份并确认用户本地数据已同步）。

> 📌 版本要求：本服务实现协议 v4（`ServerHello` + `mailbox_deposit_ack` + 状态槽 + `mailbox_deposit_status`）。客户端与 relay 必须同批升级——旧 relay 不回 ack，新客户端会在 ACK 超时后走 outbox 兜底重投（数据不丢）；只有显式声明 protocol < 2 的 `ServerHello` 才会触发「relay 过旧」快速失败。

## 功能

- WebSocket 接入：`/v1/signaling`，token 走 `Authorization: Bearer <jwt>` 头（旧客户端的 `?token=` 查询串仍兼容）
- 协议握手：join 成功后服务端回发 `server_hello { protocol: 2 }`，客户端据此识别 relay 能力（无 hello 或 protocol < 2 = 旧版 relay，mailbox 确认不可用）
- 账户 API：`/api/register`、`/api/login`、`/api/devices`（列表/改名/移除）
- 投递状态查询：`mailbox_deposit_status` RPC（协议 v4），供 outbox 在 ACK 延迟/丢失后核对消息是否已落库
- JWT（HS256）认证：token 由 `/api/login` 服务端签发（有效期 7 天，claims 含 `jti`）
- 设备校验：已移除或未知设备的连接在 WS 握手阶段直接拒绝
- 房间（room）管理：同一 room（= 用户 id）内的设备互相可见；一个设备的多条连接（发现/会话/邮箱）互不影响在线状态
- `PeerOnline` / `PeerOffline` / `Presence` 状态广播
- `signal` 消息转发（offer / answer / ICE candidate）
- 通用加密转发 `relay`（密文透传，不落盘）
- **加密邮箱（离线投递，SQLite 持久化）**：`mailbox_deposit` / `mailbox_poll` / `mailbox_ack`
  - per-device 队列（上限 500 条）+ 账号级 archive（上限 2000 条，空 `to_device_id` 即投递到账号级，未来设备也能拉到）
  - 只存密文，TTL 默认 7 天；重启不丢消息
  - **账号存储配额**：按账号统计 mailbox 占用（密文+nonce 字节），超出生效配额时拒收新 deposit（`quota_exceeded`），客户端消息留在本地 outbox 重试，不丢数据；幂等重投（同 message_id）不受配额限制
  - 投递确认：每个 `mailbox_deposit` 落库后回 `mailbox_deposit_ack`（含拒绝，携带客户端 `message_id`；同 id 重投为幂等 no-op）
  - per-device 消息：poll 只标记 `delivered_at` 不删除，**ack 才删**；60 秒未 ack 自动重投（客户端按游标/幂等键去重）
  - **内容级去重（`dedup_key`）**：deposit 可携带不透明内容键（客户端对 blob 载荷用 `HMAC(sync_key, blob_hash)`，分片为 `HMAC(sync_key, "hash:index")`——relay 无法据此关联任何已知文件）。同房间内相同 `dedup_key` 的重复投递正常 ack 但**不落第二份存储**（不计配额），两台设备推同一文件不会双倍占用账号空间。协议向后兼容：不带该字段的客户端行为不变，无视该字段的旧 relay 也照常工作（只是不去重）
- 心跳保活：服务端按间隔发 `ping`，超过接收超时未收到任何消息即断开
- 健康检查：`/healthz`
- **存储配额与付费扩容**：默认每账号 1GB；套餐订阅（`GET /api/plans`）、用户下单申请（`POST /api/storage/orders`）、管理员审核开通（`/api/admin/*`，Bearer `RELAY_ADMIN_TOKEN`）；到期未续费自动回落默认配额（存量数据不删，只拒新写入）

## 快速启动

### 本地源码运行

```bash
cd src-tauri/crates/sync-relay
cargo run
```

默认监听 `127.0.0.1:8080`，默认 `JWT_SECRET=siku-dev-secret-change-me`；账户库与邮箱库均默认存内存（`:memory:`，重启即丢，仅适合本地开发）。

### Docker Compose

> 本目录的 `docker-compose.yml` 是**本地开发最小起**（无持久化卷、无 TLS）。生产部署（持久化 + Caddy TLS）请用仓库根目录的 `docker/docker-compose.yml`，见下方「生产部署」。

```bash
cd src-tauri/crates/sync-relay
# 使用默认密钥
docker-compose up --build

# 或指定自定义密钥与持久化数据库（账号、邮箱、E2EE 元数据默认共用同一个 SQLite 文件）
JWT_SECRET=your-strong-secret RELAY_DB_PATH=/data/relay.sqlite docker-compose up --build
```

服务暴露在宿主机的 `8080` 端口。

> ⚠️ 本目录的 Dockerfile 未挂载持久化卷，容器重建会丢失元数据。生产部署请挂载 volume 并设置 `RELAY_DB_PATH`；账号、邮箱和 E2EE 元数据默认共用该 SQLite 文件，也可用 `RELAY_MAILBOX_DB_PATH` / `RELAY_E2EE_DB_PATH` 单独指定。

### Docker Compose（生产，推荐）

仓库根目录的 `docker/docker-compose.yml` 是推荐的生产编排：账户库与邮箱库持久化到 volume、relay 只绑本机回环（`127.0.0.1:8080`）、强制显式提供 `JWT_SECRET`，并内置 Caddy TLS 终止（`tls` profile）：

```bash
cd docker
# 裸 relay（仅本机回环，前置自己的反向代理）
JWT_SECRET=your-strong-secret docker compose up -d --build

# relay + Caddy 自动 HTTPS（公网域名）
JWT_SECRET=your-strong-secret RELAY_DOMAIN=relay.example.com \
  docker compose --profile tls up -d --build
```

本目录另附 `docker-compose.prod.yml`（无 TLS 的简化版）：仅绑定本机回环地址、数据持久化到 volume、带健康检查，并要求显式提供 `JWT_SECRET`（防止默认密钥上线）：

```bash
cd src-tauri/crates/sync-relay
JWT_SECRET=your-strong-secret docker-compose -f docker-compose.prod.yml up -d --build
```

## 生产部署（nginx 为例）

### 部署拓扑

```
Siku 客户端 ──wss://relay.siku.app──▶ nginx（TLS 终止 + 反代）──▶ relay（127.0.0.1:8080）
```

TLS 在 nginx 终止；relay 只监听本机回环地址，不直接暴露公网。

### 1. 启动 relay（Docker 方式）

```bash
cd src-tauri/crates/sync-relay
JWT_SECRET=<强随机密钥> docker-compose -f docker-compose.prod.yml up -d --build
docker-compose -f docker-compose.prod.yml ps   # healthy
```

### 2. nginx 反向代理配置

WebSocket 需要 HTTP/1.1 升级头；`proxy_read_timeout` 必须大于 relay 的心跳间隔（服务端每 30s 发 ping，消息流不断，180s 只是兜底）：

```nginx
# /etc/nginx/conf.d/relay.conf
# conf.d 下的文件位于 http{} 内，map / limit_req_zone 放文件顶层即合法

# WebSocket 升级头映射
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

# 登录/注册接口限速，防暴力破解
limit_req_zone $binary_remote_addr zone=relay_auth:10m rate=5r/m;

# HTTP → HTTPS 跳转
server {
    listen 80;
    server_name relay.siku.app;
    return 301 https://$host$request_uri;
}

server {
    listen 443 ssl http2;
    server_name relay.siku.app;

    ssl_certificate     /etc/letsencrypt/live/relay.siku.app/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/relay.siku.app/privkey.pem;

    # WebSocket 长连接兜底超时（relay 心跳 30s，正常不会触发）
    proxy_read_timeout 180s;
    proxy_send_timeout 180s;

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }

    location ~ ^/api/(login|register)$ {
        limit_req zone=relay_auth burst=10 nodelay;
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

> `listen 443 ssl http2;` 兼容 Debian 12 / Ubuntu 24.04 的 nginx 版本；新版 nginx（1.25.1+）推荐改为 `listen 443 ssl;` + `http2 on;`。

### 3. TLS 证书（certbot）

```bash
sudo apt install certbot python3-certbot-nginx
sudo certbot --nginx -d relay.siku.app   # 自动签发并写入 nginx 配置
sudo certbot renew --dry-run             # 验证自动续期
```

### 4. 防火墙

```bash
# 仅放行 80/443；8080 不需要公网放行（relay 只监听 127.0.0.1）
sudo ufw allow 80/tcp
sudo ufw allow 443/tcp
sudo ufw enable
```

### 5. 验证

```bash
curl https://relay.siku.app/healthz                      # ok
# 注册 + 登录 + WebSocket 联调，见下方「测试 WebSocket 连接」章节
```

### 不用 Docker 的替代：systemd 直跑

```ini
# /etc/systemd/system/siku-sync-relay.service
[Unit]
Description=Siku sync relay
After=network.target

[Service]
User=siku-relay
WorkingDirectory=/opt/siku-sync-relay
EnvironmentFile=/etc/siku-relay.env
ExecStart=/opt/siku-sync-relay/siku-sync-relay
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
```

```bash
# /etc/siku-relay.env
JWT_SECRET=<强随机密钥>
RELAY_HOST=127.0.0.1
RELAY_PORT=8080
RELAY_DB_PATH=/var/lib/siku-relay/relay.sqlite
RUST_LOG=info
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now siku-sync-relay
```

> 仓库另附 `Caddyfile` 供 Caddy 用户参考；nginx 用户以上面配置为准。

## 环境变量

| 变量 | 默认值 | 说明 |
|------|--------|------|
| `RELAY_HOST` | `127.0.0.1` | 监听地址。容器内请用 `0.0.0.0` |
| `RELAY_PORT` | `8080` | 监听端口 |
| `JWT_SECRET` | `siku-dev-secret-change-me` | HS256 签名密钥（账户 token 签发 + WS token 验签） |
| `RELAY_DB_PATH` | `:memory:` | 账号、设备、订单、远程租约与元数据 SQLite 路径；`RELAY_DB_PATH=:memory:` 时各模块使用独立内存库 |
| `RELAY_MAILBOX_DB_PATH` | `<RELAY_DB_PATH>` | 邮箱持久化路径；默认与账号/元数据共用同一 SQLite 文件，可单独覆盖 |
| `RELAY_E2EE_DB_PATH` | `<RELAY_DB_PATH>` | E2EE 元数据持久化路径；默认与账号/邮箱共用同一 SQLite 文件，可单独覆盖 |
| `RELAY_OBJECTS_DIR` | `<RELAY_DB_PATH>.objects`（`:memory:` 时为临时目录） | 本地对象目录；保存 E2EE 密文快照和附件 |
| `HEARTBEAT_INTERVAL_SECONDS` | `30` | 服务端发送 Ping 的间隔 |
| `HEARTBEAT_TIMEOUT_SECONDS` | `60` | 多久没收到任何消息就断开（`docker-compose.yml` 显式覆盖为 `120`） |
| `RELAY_DEFAULT_QUOTA_BYTES` | `1073741824`（1GiB） | 账号默认存储配额（无有效订阅时生效） |
| `RELAY_ADMIN_TOKEN` | 未设置 | 管理接口（`/api/admin/*`）的 Bearer 令牌；未设置时管理接口一律 404 |
| `RELAY_PAYMENT_INFO` | 空 | 收款说明文本（如「支付宝 158xxxx，转账备注订单号」），创建扩容订单时随响应返回给客户端展示 |
| `RUST_LOG` | `info` | 日志级别 |

### 迁移旧版分离存储

旧版本把账号 JSON、mailbox SQLite、E2EE SQLite 分开保存。升级到单 metadata SQLite 前，先停 relay 并备份，然后执行一次性迁移：

```bash
RELAY_DB_PATH=/var/lib/siku-relay/relay.sqlite \
RELAY_LEGACY_DB_PATH=/var/lib/siku-relay/relay.json \
RELAY_LEGACY_MAILBOX_DB_PATH=/var/lib/siku-relay/relay.json.mailbox.sqlite \
RELAY_LEGACY_E2EE_DB_PATH=/var/lib/siku-relay/relay.json.e2ee.sqlite \
siku-sync-relay --migrate-metadata-to-sqlite
```

迁移完成后把 `RELAY_DB_PATH` 指向新的 SQLite 文件，并保留旧的 JSON/SQLite 文件作为回滚备份。对象目录不参与本次迁移，保持原来的 `RELAY_OBJECTS_DIR`。迁移会校验每张表的行数和 SQLite integrity_check。

## 账户与 Token

### 注册 + 登录（推荐）

```bash
# 注册
curl -X POST http://127.0.0.1:8080/api/register \
  -H 'Content-Type: application/json' \
  -d '{"email":"me@example.com","password":"hunter2"}'

# 登录：返回 access_token（7 天）、user_id、sync_key（账号级同步密钥，base64）
curl -X POST http://127.0.0.1:8080/api/login \
  -H 'Content-Type: application/json' \
  -d '{"email":"me@example.com","password":"hunter2","device_id":"device-a","device_name":"我的电脑"}'
```

### 设备管理（需要 Bearer token）

```bash
TOKEN=<上一步的 access_token>
# 列出本账号设备
curl http://127.0.0.1:8080/api/devices -H "Authorization: Bearer $TOKEN"
# 改名 / 移除（移除后该设备无法再连接）
curl -X PATCH http://127.0.0.1:8080/api/devices/<device_id> \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' -d '{"name":"新名字"}'
curl -X DELETE http://127.0.0.1:8080/api/devices/<device_id> -H "Authorization: Bearer $TOKEN"
```

### PoC：自行签发 WS token（无账户场景）

WS 握手只要求 `sub` / `device_id` / `exp` 三个字段；而设备管理 API 额外要求 `jti`。所以自签 token 只能用于信令直连，不能用于 `/api/*`。

用 Node.js：

```js
const jwt = require('jsonwebtoken');
const secret = process.env.JWT_SECRET || 'siku-dev-secret-change-me';
const token = jwt.sign(
  { sub: 'user-1', device_id: 'device-a' },
  secret,
  { algorithm: 'HS256', expiresIn: '1h' }
);
console.log(token);
```

## 存储配额与付费扩容

每个账号的 mailbox 存储（账号级 archive + 各设备队列，按密文字节计）受配额限制。生效配额每次使用时现算：

```
用户有未过期订阅配额 → 用订阅配额（quota_expires_at 为 NULL 表示永久）
否则 → RELAY_DEFAULT_QUOTA_BYTES（默认 1GiB）
```

超限后 `mailbox_deposit` 被拒（ack 中 `ok=false, error="quota_exceeded"`），客户端消息留在本地 outbox 持续重试；同 message_id 的幂等重投不受配额限制。到期/缩容不会删除存量数据，只拒新写入。

### 套餐

| 套餐 | 配额 | 月付（30 天） | 年付（365 天） |
|---|---|---|---|
| free | 1GB | ¥0 | ¥0 |
| plus | 10GB | ¥6 | ¥60 |
| pro | 50GB | ¥15 | ¥150 |
| max | 200GB | ¥30 | ¥300 |

### 用户侧 API（Bearer 用户 JWT）

```bash
# 套餐表
curl http://127.0.0.1:8080/api/plans -H "Authorization: Bearer $TOKEN"

# 当前用量/配额/套餐/到期时间
curl http://127.0.0.1:8080/api/storage -H "Authorization: Bearer $TOKEN"
# → {"used_bytes":123,"quota_bytes":1073741824,"plan_id":"free","expires_at":null}

# 创建扩容订单（幂等：已有 pending 订单时返回既有订单）
curl -X POST http://127.0.0.1:8080/api/storage/orders \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"plan_id":"plus","period":"year"}'
# → {"order_id":"...","amount_cny":60.0,"payment_info":"<RELAY_PAYMENT_INFO>",...}

# 我的订单列表
curl http://127.0.0.1:8080/api/storage/orders -H "Authorization: Bearer $TOKEN"
```

### 管理侧 API（Bearer `RELAY_ADMIN_TOKEN`）

收费流程为「申请 + 人工确认」：用户下单后按 `payment_info` 线下转账（备注订单号），管理员核实收款后 confirm 开通；若用户现有订阅未到期，到期时间顺延累加。

```bash
ADMIN=<RELAY_ADMIN_TOKEN>
# 所有用户的用量/配额
curl http://127.0.0.1:8080/api/admin/users -H "Authorization: Bearer $ADMIN"

# 待审核订单
curl "http://127.0.0.1:8080/api/admin/orders?status=pending" -H "Authorization: Bearer $ADMIN"

# 确认收款并开通 / 拒绝
curl -X POST http://127.0.0.1:8080/api/admin/orders/<order_id>/confirm -H "Authorization: Bearer $ADMIN"
curl -X POST http://127.0.0.1:8080/api/admin/orders/<order_id>/reject \
  -H "Authorization: Bearer $ADMIN" -H 'Content-Type: application/json' -d '{"note":"未收到款项"}'

# 直接调整某用户配额（赠送/测试用；expires_at 可省略 = 永久）
curl -X PUT http://127.0.0.1:8080/api/admin/users/<user_id>/quota \
  -H "Authorization: Bearer $ADMIN" -H 'Content-Type: application/json' \
  -d '{"quota_bytes":10737418240,"expires_at":"2027-01-01T00:00:00Z"}'
```

## 测试 WebSocket 连接

使用 [websocat](https://github.com/vi/websocat) 或任意 WebSocket 客户端：

```bash
TOKEN=$(curl -s -X POST http://127.0.0.1:8080/api/login \
  -H 'Content-Type: application/json' \
  -d '{"email":"me@example.com","password":"hunter2","device_id":"device-a","device_name":"A"}' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["access_token"])')
# token 走 Authorization 头（不要放 URL 查询串——会进访问日志/代理日志）
websocat "ws://127.0.0.1:8080/v1/signaling" -H "Authorization: Bearer $TOKEN"
```

连接后发送 join（room 必须与 token 的 `sub` 一致，否则被拒）：

```json
{"type":"join","payload":{"room_id":"<token 里的 sub>","role":"control"}}
```

新客户端使用显式连接角色：

- `control`：接收在线状态、WebRTC 信令和短暂控制消息，不接收 mailbox；
- `data`：接收 `server_hello` 和 mailbox，不接收在线状态/信令；
- 省略 `role` 表示 legacy，兼容旧客户端的合并连接行为。

`join` 成功后服务端先回发 `server_hello`（`protocol: 2`）。控制连接随后收到在线状态（`presence`），数据连接收到邮箱存量（`mailbox_batch`）。再开另一个终端用 `device-b` 登录并加入同一 room，双方的控制连接会收到 `peer_online`。

### 协议消息一览

客户端 → 服务端：`join`、`signal`、`relay`、`mailbox_deposit`、`mailbox_poll`、`mailbox_ack`、`pong`

服务端 → 客户端：`server_hello`、`peer_online`、`peer_offline`、`presence`、`signal`、`relay`、`mailbox_batch`、`mailbox_deposit_ack`、`ping`、`error`

## 与 Siku 客户端对接

1. 启动 relay（生产环境置于反向代理后，用 `wss://` 地址）。
2. 在 Siku 设置页「中继服务器」填入 `wss://relay.siku.app/v1/signaling`（本地测试为 `ws://127.0.0.1:8080/v1/signaling`——客户端默认拒绝明文 `ws://`，需在「同步 → 同步范围」开启「允许明文中继（仅局域网调试）」）。
3. 用邮箱 + 密码登录：客户端自动调用 `/api/login` 获取 `access_token` 与 `sync_key` 并本地保存。
4. 同一账号的多个设备登录后自动互相发现并同步；离线期间的变更通过加密邮箱投递（ack 确认 + 失败重投），对方上线即收到。
5. 局域网直连（同网段无需 relay）走独立的 LAN 配对流程，不经过本服务。

> relay 与客户端必须同批升级：protocol v2 的客户端连旧 relay 时，缺失/延迟的 `ServerHello` 不再被固定超时直接判定为过旧；只有 relay 显式声明 protocol < 2 才会快速失败。旧 relay 不回 ack 时由 ACK 超时和 outbox 兜底，不丢数据。

## 新客户端强制 E2EE

当前客户端版本已停止使用旧的服务端 `sync_key` 同步路径：客户端登录时会发送 `client_requires_e2ee: true`，relay 随即按 `required` 返回并拒绝下发旧 `sync_key`。relay 默认也要求 E2EE；灰度期可用 `RELAY_REQUIRE_E2EE=0` 暂时允许旧客户端。

## E2EE 强制切换前检查

切换前使用管理员令牌查询：

```bash
curl -H "Authorization: Bearer $RELAY_ADMIN_TOKEN" \
  https://relay.example.com/api/admin/e2ee/rollout
```

响应包含 `e2ee_active`、`e2ee_pending`、`legacy_accounts`、`legacy_sync_keys`、`unapproved_e2ee_devices`、`min_client_version`、`stale_client_devices` 和 `ready_for_cutover`。

可设置 `RELAY_MIN_CLIENT_VERSION`（例如新发布版本）作为强制升级门槛：

- 登录和 API/WebSocket 认证都会检查设备最近上报的 `client_version`；
- 低于最低版本或未上报版本的设备返回 HTTP 426，需安装新客户端后重新登录；
- 旧客户端令牌也会被版本门槛拦截；
- rollout 报告会列出 `stale_clients`，并将其纳入 `ready_for_cutover` 判断。

`ready_for_cutover=true` 要求没有旧账号、没有 pending 账号、没有残留旧 sync_key、没有未批准的 E2EE 设备，且（配置了最低版本时）没有 stale client。

默认强制 E2EE 的 relay 会在启动时删除未迁移账号的旧 `sync_key`；`RELAY_E2EE_CUTOVER_CONFIRM=1` 会进一步删除未迁移账号的旧 mailbox 数据，且不可恢复。未设置确认时，relay 仍阻断旧同步并保留 mailbox 密文。切换前必须同时备份主数据库、`.e2ee.sqlite`、对象目录和 mailbox 数据库；需要回滚时只能回滚到备份。

## E2EE Root Key 轮换 R1

R1 只保留发起设备，其他设备的 E2EE wrap 在 commit 时删除：

```text
POST /api/e2ee/rotation/begin   # current_device_only 或 all_devices
PUT  /api/e2ee/objects/:id?key_version=2&rotation_id=...
POST /api/e2ee/manifests        # 带 rotation_id
POST /api/e2ee/rotation/commit
POST /api/e2ee/rotation/abort
GET  /api/e2ee/rotation/status
```

rotation 期间普通对象/manifest/mailbox 写入进入屏障；commit 原子更新 key version、latest manifest 和 wrap，并清理旧 mailbox。R1（current_device_only）已有客户端命令/UI；R2（all_devices）服务端支持多设备 wrap，客户端已有 R2 入口和其他设备自动采纳新密钥流程；R2 默认要求所有目标设备存在在线 control 连接。全设备 flush/ready 预检屏障已启用：各设备先 flush，预检封口后，发起设备才可开始全设备轮换。

## S3/MinIO 对象存储

本地对象存储仍是默认后端。切到 S3 兼容后端时设置：

```bash
RELAY_OBJECT_STORE=s3              # 也接受 minio；oss 走同一 S3 兼容接口
RELAY_S3_ENDPOINT=http://127.0.0.1:9000
RELAY_S3_BUCKET=siku-e2ee
RELAY_S3_REGION=us-east-1
RELAY_S3_PREFIX=siku-e2ee/v1
RELAY_S3_ACCESS_KEY=...
RELAY_S3_SECRET_KEY=...
RELAY_S3_FORCE_PATH_STYLE=1
```

MinIO 使用静态凭证。未设置静态凭证时，relay 会按 ECS → WebIdentity → IMDSv2 的顺序获取临时凭证；AWS S3 通常需要设置 `RELAY_S3_FORCE_PATH_STYLE=0` 并使用对应 region。

已有本地对象时，先停 relay，再执行一次性离线迁移：

```bash
RELAY_DB_PATH=/var/lib/siku-relay/state.json \
RELAY_S3_ENDPOINT=... RELAY_S3_BUCKET=... \
RELAY_S3_ACCESS_KEY=... RELAY_S3_SECRET_KEY=... \
siku-sync-relay --migrate-objects-to-s3
```

迁移逐对象复制到 S3 并下载校验；失败时保留本地副本。迁移完成后以 `RELAY_OBJECT_STORE=s3` 启动。

也可以在线迁移：先以 `RELAY_OBJECT_STORE=s3` 启动（旧 local 对象仍可从本地回退读取），再调用：

```bash
curl -X POST -H "Authorization: Bearer $RELAY_ADMIN_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"dry_run":true,"limit":1000}' \
  "$RELAY_PUBLIC_BASE/api/admin/e2ee/objects/migrate"
```

确认后改用 `"dry_run":false`。对象元数据记录 backend 和密文 SHA-256；运行时按 metadata.backend 读取对象，未迁移的本地对象在 S3 主后端下仍可读。离线迁移会回写 s3 backend/digest。在线迁移可先在 S3 主后端下启动服务器，再通过管理员接口逐对象切换，无需先停服。凭证链支持环境变量、ECS 容器凭证、EC2 IMDSv2 实例角色和 WebIdentity/STS 临时凭证；OSS 的原生兼容差异仍需单独验证。

## 认证设备名册

`GET/PUT /api/e2ee/roster` 保存客户端加密的设备名册；relay 不能读取或伪造，只做 opaque 存储。名册使用当前 Root Key 加密，包含设备公钥和 key version，作为 R2 全设备轮换的包装依据。

客户端在 bootstrap、设备批准、恢复和 R1 commit 后维护名册；R2 客户端、全设备在线检查和 flush/ready 预检屏障已实现。

## E2EE 对象/manifest GC

管理员可以触发一次 GC；默认只做 dry-run：

```bash
curl -X POST -H "Authorization: Bearer $RELAY_ADMIN_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"dry_run":true}' \
  https://relay.example.com/api/admin/e2ee/gc
```

GC 规则：

- 只处理 active 的 E2EE 账号；
- 旧 manifest 至少保留 `RELAY_E2EE_GC_MANIFEST_RETENTION_DAYS` 天（默认 7 天）；
- 无引用对象至少保留 `RELAY_E2EE_GC_OBJECT_GRACE_HOURS` 小时（默认 24 小时）；
- 被当前/保留 manifest 引用、被 mailbox 消息引用、或被未索引旧消息保护的对象不删；
- 新客户端在 mailbox deposit 中上报 `object_refs`；没有该字段的旧消息会被保守保留；
- outbox 重试目前只保存密文、无法恢复对象 ID，因此按未索引消息保守处理；
- 后台周期 GC 暂不启用，先人工 dry-run/触发验证。

## 数据与安全模型

- **明文不落盘**：邮箱只存加密后的密文（`ciphertext` + `nonce`），SQLite 持久化，重启不丢。
- **密钥现状**：E2EE 账号的账号根密钥由客户端生成并持有；relay 只保存 recovery/device wrap、密文对象和密文 manifest。旧的服务器 `sync_key` 路径默认已退场，灰度期可用 `RELAY_REQUIRE_E2EE=0` 暂时允许旧客户端。
- **账户凭据**：密码以迭代 SHA-256（10 万轮 + 随机盐，PBKDF2 风格）存储，见 `auth.rs`。
- **设备移除**：`/api/devices/:id` DELETE 直接删除设备记录，其 refresh token 同步失效，后续 WS 连接在握手阶段即被拒绝；重新登录会注册为全新设备。
- **生产注意事项**：
  - 替换默认 `JWT_SECRET`（固定密钥仅用于本地/内部测试）；
  - 挂载持久化卷并设置 `RELAY_DB_PATH`（账号、邮箱、E2EE 元数据默认共用同一个 SQLite 文件）；
  - 密码哈希若需更强抗性，可换 argon2id（当前为无依赖的务实选择）；
  - 如需横向扩展，把 JSON 文件存储换成 SQLite/Postgres（见 `db.rs` 注释）。
