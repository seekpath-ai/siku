# relay 部署

## 生产拓扑

当前生产使用 systemd 直跑 relay，nginx 负责公网 TLS 和反向代理：

```text
Internet
  │ 80/443
  ▼
nginx
  │ 127.0.0.1:8081
  ▼
siku-sync-relay.service
  ├── /var/lib/siku-relay/relay.sqlite
  └── /var/lib/siku-relay/relay.json.objects
```

生产路径：

| 项目 | 路径 |
|---|---|
| relay 二进制 | `/opt/siku-sync-relay/siku-sync-relay` |
| 环境变量 | `/etc/siku-relay.env` |
| systemd unit | `/etc/systemd/system/siku-sync-relay.service` |
| SQLite 元数据 | `/var/lib/siku-relay/relay.sqlite` |
| 本地对象目录 | `/var/lib/siku-relay/relay.json.objects` |
| nginx 配置 | `/etc/nginx/sites-available/relay`，启用链接在 `sites-enabled/relay` |

relay 只监听 `127.0.0.1:8081`，不直接暴露公网端口。

## 构建与安装

```bash
cd src-tauri/crates/sync-relay
cargo build --release
```

发布前先按 [operations.md](operations.md) 完成数据库和配置备份。安装时停服务、替换二进制、再启动：

```bash
systemctl stop siku-sync-relay
install -m 755 target/release/siku-sync-relay \
  /opt/siku-sync-relay/siku-sync-relay
systemctl start siku-sync-relay
curl -fsS http://127.0.0.1:8081/healthz
```

## systemd

当前生产 unit 的核心配置如下。线上目前仍以 `root` 运行；这是现状，后续建议改为专用用户并重新检查 `/opt`、`/etc/siku-relay.env`、`/var/lib/siku-relay` 的权限。

```ini
[Unit]
Description=Siku sync relay
After=network.target

[Service]
User=root
WorkingDirectory=/opt/siku-sync-relay
EnvironmentFile=/etc/siku-relay.env
ExecStart=/opt/siku-sync-relay/siku-sync-relay
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
```

环境变量至少需要配置：

```dotenv
JWT_SECRET=<强随机密钥>
RELAY_HOST=127.0.0.1
RELAY_PORT=8081
RELAY_DB_PATH=/var/lib/siku-relay/relay.sqlite
RELAY_MAILBOX_DB_PATH=/var/lib/siku-relay/relay.sqlite
RELAY_E2EE_DB_PATH=/var/lib/siku-relay/relay.sqlite
RELAY_OBJECTS_DIR=/var/lib/siku-relay/relay.json.objects
RELAY_ADMIN_TOKEN=<强随机管理令牌>
RUST_LOG=info
```

完整变量（SMTP、支付宝、S3、E2EE、GC、客户端版本门槛等）见 [configuration.md](configuration.md)。环境变量文件应限制为仅 root 可读，不要把生产密钥提交到仓库。

## nginx

WebSocket 需要 `Upgrade`/`Connection` 头；`proxy_read_timeout` 要大于 relay 心跳间隔（默认 30 秒）。

当前生产配置的核心部分如下，域名和证书路径按环境替换：

```nginx
# WebSocket 升级映射
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

# 登录/注册限速
limit_req_zone $binary_remote_addr zone=relay_auth:10m rate=5r/m;

server {
    server_name relay.example.com;

    location / {
        # manifest 需要容纳数据库快照对象列表；relay 的 body limit 是 64MB
        client_max_body_size 64m;
        proxy_pass http://127.0.0.1:8081;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_read_timeout 180s;
        proxy_send_timeout 180s;
    }

    location ~ ^/api/(login|register)$ {
        limit_req zone=relay_auth burst=10 nodelay;
        proxy_pass http://127.0.0.1:8081;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }

    listen 443 ssl;
    ssl_certificate     /etc/letsencrypt/live/relay.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/relay.example.com/privkey.pem;
}

server {
    listen 80;
    server_name relay.example.com;
    return 301 https://$host$request_uri;
}
```

修改后先检查再重载：

```bash
nginx -t
systemctl reload nginx
```

注意：

- `client_max_body_size 64m` 是为了容纳大型账号的 E2EE manifest 更新，不能只依赖 relay 内部 64MB body limit；
- nginx 只反代 HTTP/WebSocket，不承担 MinIO 代理；
- 登录和注册接口单独限速；`/api/auth/code` 另有应用内的发送间隔和每日上限；
- 公网只放行 80/443，relay 和 MinIO 端口不直接放行。

## TLS 与防火墙

使用 certbot 管理证书：

```bash
certbot --nginx -d relay.example.com
certbot renew --dry-run
```

防火墙示例：

```bash
ufw allow 80/tcp
ufw allow 443/tcp
ufw enable
```

## 健康检查

```bash
curl -fsS http://127.0.0.1:8081/healthz
curl -fsS https://relay.example.com/healthz
```

## Docker 替代方案

仓库里仍保留 Docker 配置：

- `src-tauri/crates/sync-relay/docker-compose.yml`：本地开发最小栈；
- `src-tauri/crates/sync-relay/docker-compose.prod.yml`：仅本机回环、持久化 volume 的 relay；
- `docker/docker-compose.yml`：带 Caddy TLS 的容器编排示例。

当前线上不采用 Docker；如改用容器，需要同时迁移数据库、对象目录、环境变量、备份和升级流程，不能只替换进程启动方式。
