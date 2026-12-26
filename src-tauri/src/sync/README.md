# Siku Sync

多设备同步模块，基于 cr-sqlite（CRR 表）+ WebRTC DataChannel，覆盖 LAN 直连、公网中继、离线信箱三条路径。

## 传输路径

- **LAN P2P**：`lan_discovery.rs`（UDP 广播发现，端口 53455）+ `local_signaling.rs`（UDP 信令交换 SDP/ICE，端口 53456，6 位配对码握手）→ WebRTC DataChannel。
- **公网自动同步**：登录后由命令层（`commands/sync.rs`）启动 auto-sync 代理，经自建 relay（`crates/sync-relay`，axum WebSocket `/v1/signaling`）按账号房间撮合，设备 ID 字典序较小的一方发 offer。
- **离线 mailbox 中继**：P2P 不可达时，加密 changeset 投递到 relay 上的 per-device 信箱（另有账号级存档供未来新设备拉取）；中继 mailbox 已 SQLite 持久化，投递成功以 `MailboxDepositAck` 确认——**发送端仅在 ack 后才推进游标**，失败写本地 `sync_outbox` 表由 `flush_outbox_with` 重试（同 message_id 幂等重投；投递目标已有待投行时跳过重发防堆积，有毒消息/过期清理见 `engine.rs::prune_outbox`）。protocol v4 起，flush 会先/超时后用 `mailbox_deposit_status` 查询服务端是否已存储该 message_id，ACK 延迟或丢失时无需重传大包。auto-sync proxy 每个 tick 都会自动 flush outbox。**自托管 relay 必须与客户端同批升级**（`MailboxDepositAck` 协议），旧 relay 不回 ack，客户端会把所有投递视为未确认。
- **种子导出/导入**（`onboarding.rs`）：`VACUUM INTO` 快照 + blobs 打成加密 zip，用于无网络换机。

## 模块

- `types.rs`：协议消息类型（Changeset、AttachmentRequest/Payload、信箱信封等）。
- `crdt.rs`：crsql_changes 导出/应用、旧版全量快照兼容（`apply_full_snapshot` 带 tombstone 过滤：已知删除的行不再插回）、LWW 修正（按 `updated_at` 过滤本地较新的行，严格大于；删除标记无时间戳、总是应用）、密钥类 settings 行过滤。
- `engine.rs`：同步引擎——游标管理（per-peer 持久化在 device_settings）、>16KB 消息分块重组、缺失 blob 按需拉取、outbox 重试。
- `crypto.rs`：AES-256-GCM（每条消息随机 nonce）。
- `webrtc_peer.rs`：PeerConnection / DataChannel 封装。
- `relay_client.rs` / `mailbox_client.rs`：relay WebSocket 客户端 / 加密信箱存取。
- `attachments.rs`：扫描 `papers.file_path`、`attachments.file_path`、`files.blob_path` 及笔记正文中的 `blobs/<hash>` 引用，按需向 peer 请求缺失 blob，写入前 sha256 校验；大 blob 的 3MB 分片暂存/重组（`blobs/.incoming/<hash>/`）、relay 去重键 `blob_dedup_key`、主动推标记（`device_settings` 的 `sync.blob_push.pending./done.`）。

## Blob（PDF/图片等文件）同步分层

blob 内容寻址存于 `<app_data>/blobs/<sha256>.<ext>`。

**E2EE 账号（当前客户端强制）**：没有用户可见的文件大小限制。新附件按 1MiB 分片上传为 E2EE 对象，并把对象清单写进最新 E2EE manifest 的 `blobs`；文件删除后条目进入 `retired_blobs`，7 天后随下一次 manifest 更新移除并由 relay GC 回收。云端是正确性来源，接收端优先从云端 manifest 下载；P2P/旧 mailbox 路径只作为旧客户端或临时竞态下的回退。

以下分大小通道仅适用于 legacy 非 E2EE 账号（`attachments.rs` 中的旧常量）：

**所有 mailbox 消息单帧必须小于 relay 的 16 MiB WebSocket 硬上限**（`RELAY_MAX_FRAME_BYTES`；超限 relay 直接掐连接，不产生任何 ack）——blob 载荷是「base64 进 JSON、加密后再 base64」的双重膨胀（≈1.78x 原始大小），故单帧 blob 上限为 8MB：

- **≤8MB（`MAX_MAILBOX_BLOB_BYTES`）**：本地写入时（导入论文、粘贴图片、vault 文件）打 `sync.blob_push.pending.*` 标记，auto-sync 的 mailbox tick 由 `flush_pending_blob_pushes` 主动推到账号存档（`to_device_id=""`，ack 确认后才清标记；失败把标记改写成 `ext@retry_after_epoch`，5 分钟退避重试）——对端无需请求即可拉到。请求-拉路径同尺寸上限，单条 `AttachmentPayload` 信箱消息。
- **8MB~50MB（`PROACTIVE_PUSH_CHUNK_MAX_BYTES`）**：写入时同样打标记，主动推改为逐片投递 `AttachmentChunk`（每片 ack 后推进 `sync.blob_push.chunks.<hash>` 续传游标，中断后从游标续推；每 tick 限 8 片防饿死 changeset 投递）——对端收齐即重组落地，仍无需请求来回。请求-拉路径同走 3MB 分片（`CHUNK_RAW_BYTES`）：每片一条 `AttachmentChunk`（自描述 `index`/`total`，可乱序、跨会话到达）；接收侧暂存于 `blobs/.incoming/<hash>/`（`<index>.part` + `total` 文件），齐片后 `try_assemble_blob` 校验 sha256 再落 blob 库（hash 不符则丢弃暂存重新请求）。中断后由 `AttachmentChunkRequest { missing_indices }` 断点续传——请求侧按暂存情况只补缺的片。
- **50MB~200MB（`MAX_CHUNKED_BLOB_BYTES`）**：不主动推（存档副本对配额代价太大），仅请求-拉 + 分片。
- **>200MB**：仅 P2P DataChannel（`send_message` 的既有 wire 分片），不进 mailbox。

changeset 投递同样受帧上限约束：`deliver_changes_mailbox` 按 6MB JSON 预算把大导出切成多片（`split_changeset_by_budget`），逐片 ack、逐片推进游标；单行即超 8MB 的病态行跳过信箱走 P2P。outbox flush 会直接丢弃超帧上限的死信行（changeset 由游标重导出、blob 由对端重新请求分片，均不丢数据）。

**relay 去重（`dedup_key`）**：blob 载荷/分片的 mailbox deposit 携带 `dedup_key = HMAC(sync_key, hash)`（分片为 `HMAC(sync_key, "hash:index")`）。同账号重复推送同一 blob 时 relay 只存一份（不重复计配额）；relay 只见 HMAC 输出，无法关联具体文件。changeset/请求类消息不带 dedup_key。

**请求/应答节流**：请求按 peer 冷却 5 分钟，应答按 hash（分片按 `hash:index`）冷却 10 分钟，防止 changeset 批量到达引发请求风暴放大（见 `attachments.rs` 节流段注释）。
- `onboarding.rs`：配对种子导出/导入、JWT 解析。
- `commands/sync.rs`：Tauri 命令层（LAN/cloud 各一个 engine 槽位、配对码流程、状态查询、outbox flush）。

## 数据模型

- 核心同步表（始终同步）：notes、papers、attachments、annotations、vaults、note_versions、note_links、files、tags、paper_tags、collections、paper_collections、related_papers、bookmarks、file_bookmarks、saved_searches、saved_items、imports、agent_memories、research_topics、research_sources、knowledge_domains、knowledge_items、ai_table_cells、ai_table_term_cache、ai_table_cell_evidence、ai_table_presets、review_runs、review_paper_cards、review_sections、ai_classify_runs、ai_classify_items、ai_classify_applied、ai_classify_rules、ai_classify_vocab（见 `core/db.rs::CORE_SYNC_TABLES`）。
- 可选同步表（`sync_optional_data` 开关）：chat_sessions、chat_messages、settings（`app_settings`、`account.*` 与 `notes.current_vault_id` 键永不同步；chat_sessions 的 `working_dir` 列是设备本地绝对路径，导出与应用两侧均剥离）。
- 不同步：agent_memories_local（本机记忆，设备环境类事实，同步会在其它设备注入错误真值）、creators（接收端从 papers.authors 重建）、device_settings、paper_paragraphs 等解析索引、搜索索引、LLM 提供商等设备本地数据。
- 笔记图片：写入笔记时 snapshots/ 绝对路径被改写为 blobs/ 引用并登记主动推送（mark_blob_pending_push）；启动时 migrate_note_snapshot_refs 自愈老笔记的残留绝对路径。
- 冲突解决：cr-sqlite 默认 col_version 合并 + 应用前按 `updated_at` 的 LWW 过滤；删除为 delete-wins（已知取舍：peer 旧删除会覆盖本地新编辑）。
- 首次连接与周期检查投递**checkpoint**（从 `crsql_changes` 以 db_version 0 导出的全量历史 changeset，含 tombstone），接收侧走与增量完全相同的 `apply_changes` 合并路径——已删除的行不会被快照复活。checkpoint 经 zlib 压缩后以 `changeset_zlib` 信封投递（`decrypt_mailbox_message` 解压归一化为普通 changeset，下游无感；旧版本收到该变体仅跳过，增量主通道不受影响），压缩后仍超 8MB 帧预算时按行边界切片投递。relay 协议 v3 起账号存档是**持久状态存储**：增量 WAL（不显式传 TTL 的账号级消息）永不过期也不设条数上限，checkpoint 切片携带 slot 元数据（group/index/total），末片落库时 relay 在一个事务内换代（删除旧一代 checkpoint）并回收其覆盖的 WAL（带 dedup_key 的 blob 消息不在回收范围）；触发节奏是 WAL 驱动——距上次 checkpoint 新增 ≥1500 行或估算 ≥8MB 才重新导出，闲置账户零开销。老 relay（v2）退化为 TTL 续期模式：有变更或距上次投递 ≥3 天（TTL 7 天的一半）时重传。旧版 `FullSnapshot`（INSERT OR IGNORE）消息仍被接收侧兼容处理，但插入前会按 `crsql_changes` 中的删除标记过滤。之后按 per-peer 游标增量推送。

## 安全说明

- mailbox 载荷在发送端以 AES-256-GCM 加密，relay 只存密文；但 sync_key 由服务器在注册时生成并在登录时下发，属于"服务器信任的加密存储"，不是严格意义的端到端加密。
- **连接安全**：客户端默认只允许 `wss://`；`ws://` 明文连接需在「同步 → 同步范围」显式开启「允许不加密的中继连接」（仅局域网调试）。JWT 经 `Authorization: Bearer` 头发送（不再放 URL 查询串，避免进代理/访问日志）。部署 relay 必须走 TLS（见 `docker/docker-compose.yml` 的 Caddy 终止）。
- P2P 通道由 WebRTC DTLS 加密；LAN 信令（UDP）仅限本机局域网。
- 中继 mailbox 已 SQLite 持久化（`RELAY_MAILBOX_DB_PATH`），投递经 `MailboxDepositAck` 确认后才推进发送端游标。
