# relay 配置

所有变量通过 systemd 的 `EnvironmentFile`（当前生产为 `/etc/siku-relay.env`）或进程环境传入。生产密钥不要提交到仓库。

## 核心

| 变量 | 默认值 | 说明 |
|---|---|---|
| `RELAY_HOST` | `127.0.0.1` | 监听地址 |
| `RELAY_PORT` | `8080` | 监听端口；当前生产使用 `8081` |
| `JWT_SECRET` | `siku-dev-secret-change-me` | access token 的 HS256 签名密钥，生产必须替换 |
| `RELAY_DB_PATH` | `:memory:` | 账户、设备、订单、邮箱、E2EE 元数据和 manifest 的 SQLite 路径 |
| `RELAY_MAILBOX_DB_PATH` | `RELAY_DB_PATH` | 兼容旧部署的邮箱独立 SQLite 覆盖；当前单库部署无需设置 |
| `RELAY_E2EE_DB_PATH` | `RELAY_DB_PATH` | 兼容旧部署的 E2EE 独立 SQLite 覆盖；当前单库部署无需设置 |
| `RELAY_OBJECTS_DIR` | `<RELAY_DB_PATH>.objects`；内存库时为临时目录 | 本地对象目录，同时作为 local 后端和 S3 迁移回退来源 |
| `RELAY_ADMIN_TOKEN` | 未设置 | `/api/admin/*` 的 Bearer 令牌；未设置时管理接口不可用 |
| `RELAY_DEFAULT_QUOTA_BYTES` | `1073741824`（1 GiB） | 无有效订阅时账号的默认配额 |
| `RELAY_PAYMENT_INFO` | 空 | 线下转账收款说明 |
| `HEARTBEAT_INTERVAL_SECONDS` | `30` | WebSocket 心跳间隔 |
| `HEARTBEAT_TIMEOUT_SECONDS` | `60` | 无消息心跳超时 |
| `RUST_LOG` | `info` | tracing 日志过滤 |

`RELAY_DB_PATH` 为 `:memory:` 时各模块使用独立内存库，重启即丢数据，仅适用于本地开发。

## E2EE 与客户端门槛

| 变量 | 默认值 | 说明 |
|---|---|---|
| `RELAY_REQUIRE_E2EE` | `true` | 是否强制账号走 E2EE；灰度时可用 `0` 暂缓 |
| `RELAY_E2EE_CUTOVER_CONFIRM` | `false` | 是否物理清理未迁移账号的旧 mailbox 数据；不可逆，切换前必须备份 |
| `RELAY_E2EE_R2_REQUIRE_ONLINE` | `true` | R2 全设备根密钥轮换是否要求所有目标设备在线；生产保持默认 |
| `RELAY_MIN_CLIENT_VERSION` | 未设置 | 最低客户端版本；低于门槛的登录和 API/WS 请求返回 HTTP 426 |
| `RELAY_E2EE_GC_MANIFEST_RETENTION_DAYS` | `7` | 旧 manifest 的保留天数 |
| `RELAY_E2EE_GC_OBJECT_GRACE_HOURS` | `24` | 无引用对象的额外保护小时数 |

E2EE cutover、R1/R2 轮换和 GC 的操作步骤见 [operations.md](operations.md)。

## 对象存储

`RELAY_OBJECT_STORE` 默认 `local`；也接受 `s3`、`minio`、`oss`（后两者使用同一个 S3 兼容客户端）。

```dotenv
RELAY_OBJECT_STORE=s3
RELAY_S3_ENDPOINT=http://127.0.0.1:9000
RELAY_S3_BUCKET=siku-e2ee
RELAY_S3_REGION=us-east-1
RELAY_S3_PREFIX=siku-e2ee/v1
RELAY_S3_ACCESS_KEY=<relay-minio-access-key>
RELAY_S3_SECRET_KEY=<relay-minio-secret-key>
RELAY_S3_FORCE_PATH_STYLE=1
RELAY_S3_TIMEOUT_SECS=30
```

| 变量 | 默认值 | 说明 |
|---|---|---|
| `RELAY_OBJECT_STORE` | `local` | 对象后端；`s3` 为 MinIO/S3 兼容后端 |
| `RELAY_S3_ENDPOINT` | 无 | S3/MinIO API 地址；MinIO 通常是 `http://127.0.0.1:9000` |
| `RELAY_S3_BUCKET` | 无 | bucket 名；relay 不会自动创建 bucket |
| `RELAY_S3_PREFIX` | `siku-e2ee/v1` | 对象前缀 |
| `RELAY_S3_REGION` | `us-east-1` | S3 region；MinIO 默认可用 `us-east-1` |
| `RELAY_S3_ACCESS_KEY` | 无 | 静态访问凭证；缺省时使用 AWS 凭证链 |
| `RELAY_S3_SECRET_KEY` | 无 | 静态访问凭证 |
| `RELAY_S3_SESSION_TOKEN` | 无 | 可选临时凭证 token |
| `RELAY_S3_FORCE_PATH_STYLE` | `true` | MinIO 使用 path-style；AWS S3 通常设为 `0` |
| `RELAY_S3_TIMEOUT_SECS` | `30` | S3 客户端超时 |

静态凭证不可只配置一半；也可以通过 `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`、ECS、EC2 IMDSv2 或 WebIdentity/STS 提供的凭证链运行。MinIO 生产建议使用 bucket 级、最小权限的 relay 用户，而不是 root 凭证。

S3 对象 key 为：

```text
<RELAY_S3_PREFIX>/<user_id>/<object_id>
```

保留 `RELAY_OBJECTS_DIR`：切到 S3 后它仍用于读取未迁移的 local 对象和处理迁移失败后的重试。在线/离线迁移步骤见 [operations.md](operations.md)。

## SMTP

| 变量 | 默认值 | 说明 |
|---|---|---|
| `SMTP_HOST` | 未设置 | SMTP 主机；与 `SMTP_USER`、`SMTP_PASS` 必须同时设置 |
| `SMTP_PORT` | `465` | SMTP 端口 |
| `SMTP_USER` | 未设置 | SMTP 用户名 |
| `SMTP_PASS` | 未设置 | SMTP 密码 |
| `SMTP_FROM` | `SMTP_USER` | 发件地址 |

SMTP 未配置时，`/api/auth/code` 返回 503，登录/注册退化为旧密码兼容路径。

## 支付宝与支付回调

| 变量 | 默认值 | 说明 |
|---|---|---|
| `ALIPAY_APP_ID` | 未设置 | 支付宝应用 ID |
| `ALIPAY_PRIVATE_KEY` | 未设置 | 应用私钥，支持 PEM 或裸 base64，PKCS8/PKCS1 |
| `ALIPAY_PUBLIC_KEY` | 未设置 | 支付宝公钥，支持 PEM 或裸 base64，X.509/PKCS1 |
| `ALIPAY_GATEWAY` | `https://openapi.alipay.com/gateway.do` | 支付宝网关；沙箱可覆盖 |
| `RELAY_PUBLIC_BASE` | 未设置 | relay 公网地址，用于支付 notify/return URL；在线支付需要 |

支付宝三个密钥变量缺一即降级为线下转账流程。`RELAY_PUBLIC_BASE` 缺失时在线支付不可用。

## 迁移专用

以下变量只供一次性迁移命令使用，正常启动 relay 不需要：

| 变量 | 说明 |
|---|---|
| `RELAY_LEGACY_DB_PATH` | 旧账号 JSON 数据库 |
| `RELAY_LEGACY_MAILBOX_DB_PATH` | 旧 mailbox SQLite |
| `RELAY_LEGACY_E2EE_DB_PATH` | 旧 E2EE SQLite |

元数据迁移与 S3 对象迁移的命令见 [operations.md](operations.md)。
