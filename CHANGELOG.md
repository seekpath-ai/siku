# Changelog

本文件记录面向用户和运维的版本变化。更早版本的完整发布说明随 Git tag 保存；实现细节和逐提交差异以 Git 历史为准。

## [Unreleased]

### Added

- 端到端加密同步：客户端 Root Key、恢复码、设备批准、加密对象/manifest、R1/R2 根密钥轮换和 E2EE 对象 GC。
- E2EE 云端附件目录：附件统一进入加密云端存储，不再按 50MB/200MB 限制同步；删除附件进入保留期后由 manifest 和 GC 回收。
- 云端数据恢复进度和密文缓存断点续传；新设备恢复改为逐块下载、写盘和校验。
- 对象存储支持 local 和 S3/MinIO 兼容后端，并提供本地对象到 S3 的在线/离线迁移工具。
- 同步设置页按账号、端到端加密、存储与套餐分组；设备列表显示 E2EE 授权状态和最近在线时间，恢复码显示更新状态。
- 长图附件展示，以及图片缩放查看器。

### Changed

- relay 账户、设备、订单、邮箱、E2EE 元数据和 manifest 合并到单一 SQLite 文件，默认使用同一个数据库。
- active 账号的普通 E2EE manifest 更新要求 `base_manifest_id` CAS；服务端 HTTP body limit 提升到 64MB。
- relay `/api/devices` 增加最近在线时间和 E2EE 授权状态字段。
- relay nginx 入口的请求体上限提升到 64MB，以容纳大型 E2EE manifest。

### Fixed

- 修复快照恢复时 CR-SQLite 将恢复行记录为本地变更、进而产生冗余同步数据的问题。
- 修复 mailbox seen 状态重复投递和投递状态核对问题，增强大附件同步稳定性。
- 修复同步断点、恢复进度和设置页中多处过期或矛盾的状态展示。
- 修复图片附件处理和切换聊天/编辑后的草稿保留问题。
