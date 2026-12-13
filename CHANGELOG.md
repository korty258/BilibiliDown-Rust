# Changelog

本项目遵循 [Keep a Changelog 1.1.0](https://keepachangelog.com/zh-CN/1.1.0/) 规范与 [语义化版本 2.0.0 (SemVer)](https://semver.org/lang/zh-CN/)。  
All notable changes to **BilibiliDown-Rust** are documented in this file.

> 文档主页：[简体中文 README](README.md) | [English README](README_EN.md)

## [Unreleased]

_暂无未发布变更。_

---

## [v0.3.0] - 2026-12-13

### Added / 新增
- **动态并发限流（Hot-Reload）**：新增 `DynamicConcurrency` 限流器，修改「最大同时下载任务数」后即时生效，无需重启应用。
- **配置与客户端零停机热重载**：修改代理、TLS、User-Agent 等设置时先校验并重建 HTTP 客户端，合法后立即切换，非法代理直接拒绝保存而不影响运行中会话。
- **标准用户目录与便携模式**：桌面安装包默认使用操作系统标准配置目录（`app_config_dir`）与 `Downloads/BilibiliDown` 下载目录；在可执行文件同级放置 `portable` 标记文件即可切换便携模式。
- **桌面托盘最小化支持**：在「引擎设置」中开放「最小化窗口时隐藏到系统托盘」选项并绑定窗口事件。
- **离线 Mock HTTP 集成测试套件**：新增 `crates/bili-core/tests/robustness.rs`，覆盖多线程 `206` 重组、伪 `200 OK` Range 拦截、Akamai `403` 有界分块回退、取消清理 `.part`、中文 HTML 截断、Webhook 业务错误码与非法代理校验。

### Changed / 优化与变更
- **下载器并发与分片校验全面重构**：
  - 引入结构化取消/暂停信号（`TaskSignal` / `WorkerStop`），取消、暂停或任一分片出错时即时中止同组协程，并等待所有工作句柄退出后再清理 `.seg*.part` 临时文件，杜绝 Windows 文件句柄占用与残留。
  - 分片下载新增严格 `HTTP 206` 与 `Content-Range` 起始偏移校验及单分片指数退避重试；单文件/音频统一先写入 `.part` 临时文件完成后再原子重命名；DASH 临时前缀加入 `cid` 维度避免碰撞。
- **FFmpeg 子进程护栏**：为所有 FFmpeg 调用启用 `kill_on_drop(true)` 与超时控制，分段合并使用唯一 `.concat-<uuid>.txt` + RAII 自动清理，并统一校验输出文件非空。
- **解析器并发与去噪**：收藏夹解析优先复用 `ugc.first_cid` 并跳过失效条目（`attr != 0`）；收藏夹与 UP 主空间补查 `cid` 升级为受限并发（`buffer_unordered(4)`）。
- **WBI 密钥缓存策略**：新增 6 小时 TTL，遇到 `-403` / `-352` 签名拒绝时自动失效缓存并重试一次。
- **跨平台文件名清理**：过滤 ASCII 控制字符、剥离末尾空格与 `.`、转义 Windows 保留设备名（`CON`/`NUL`/`PRN`/`AUX`/`COM1-9`/`LPT1-9`）、按 UTF-8 字符数截断超长路径，并在 `(99)` 重名后以时间戳兜底。
- **CI 质量门禁升级**：`.github/workflows/ci.yml` 新增 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`，并将测试矩阵扩展至 Linux / Windows / macOS 三端。

### Fixed / 问题修复
- **多字节 UTF-8 截断 Panic**：修复 `BiliClient::get_json` 在截取非 JSON（如中文 HTML 风控页）预览时可能落在字符中间导致 panic 的隐患。
- **Webhook 静默失败**：修复钉钉/企微（`errcode != 0`）与飞书（`code`/`StatusCode != 0`）在 `HTTP 200` 下返回业务错误时被误判为成功的问题。
- **弹幕状态码遗漏**：为 `download_danmaku_to_ass` 补充 `.error_for_status()` 校验。
- **桌面端启动与交互**：启动初始化失败时自动回退备用配置目录而非直接 panic；修复解析页与批量页在默认画质异步加载前的同步偏差；为下载队列全部按钮补充可见错误提示。

### Security / 安全加固
- **原子持久化与损坏备份**：新增 `fs_util::write_atomic` / `write_atomic_private`（临时文件 + `sync_all` + 原子重命名），Unix 下 Cookie 文件权限收紧为 `0600`；`bili-rust.json` 与 `history.json` 损坏时自动备份为 `.corrupt.<timestamp>`，`RwLock` 统一支持 Poison 恢复。
- **最小安全 CSP 与安全二维码渲染**：为 Tauri WebView 启用最小化 CSP（仅放行本地资源、`hdslb.com` 封面、SVG Data URI 与 Tauri IPC），移除扫码登录弹窗中的 `dangerouslySetInnerHTML`。

---

## [v0.2.2] - 2026-12-06

### Changed / 优化与变更
- **合集链接兼容性**：支持不带 `?type=season` 参数的 `/lists/<sid>` 链接，并将单页分页上限放宽至 `30`。
- **文档与自动化发版**：完善 `README.md`、引入 `CHANGELOG.md`，并支持 Release 流水线自动提取发版说明。

### Fixed / 问题修复
- **UP 主合集解析修复**：将已下线的旧接口 `/x/polymer/space/seasons_archives_list` 迁移至 `/x/polymer/web-space/seasons_archives_list`，修复解析合集时返回 HTML 导致 JSON 解码失败的问题。

---

## [v0.2.1] - 2026-12-06

### Fixed / 问题修复
- **Windows 控制台闪窗修复**：为所有 `ffmpeg.exe` 子进程调用统一添加 Windows `CREATE_NO_WINDOW`（`0x08000000`）创建标志，彻底消除点击「引擎设置」或混流合并时弹出黑色控制台窗口的问题。

---

## [v0.2.0] - 2026-12-06

### Added / 新增
- **全新 Rust + Tokio + Tauri 2 架构**：构建 `bili-core`（纯 Rust 异步引擎）、`bili-cli`（命令行工具）与 `bili-desktop`（React + TypeScript 桌面应用）。
- **全站解析器覆盖**：支持 BV / AV / `b23.tv` 短链、番剧（`ep`/`ss`/`md`）、课程（`cheese`）、收藏夹（`ml`/`favlist`）、UP 主空间/合集/系列、稍后再看、音频与歌单（`au`/`am`）、专栏/Opus 图文（`cv`/`opus`）及互动视频分支节点。
- **高性能下载引擎**：支持 DASH（M4S 音视频分离 + FFmpeg 无损混流）、FLV、MP4、音频、CC 字幕（JSON → SRT）、弹幕（XML → ASS）与封面原图；支持多线程 HTTP Range 加速、断点续传、主备 CDN 切换、Akamai 有界分块兼容及官方画质权限实时探测。
- **登录与自动续期**：支持扫码登录（SVG / 终端二维码）、带步骤引导的 Cookie 粘贴登录及纯 Rust RSA-OAEP (SHA-256) Cookie 自动刷新。
- **历史、批量与推送**：支持结构化下载历史管理、兼容原版 `app.config` / `repo.config` / `batchDownload.config`，以及钉钉/飞书/企微/Discord/通用 JSON Webhook 推送。
- **桌面体验与自动化发布**：支持跟随系统（默认）/ 浅色 / 深色主题、系统托盘、原生目录/文件选择器、Windows 安装包内置 `ffmpeg.exe`，以及三端 GitHub Actions CI & Release 流水线。

[Unreleased]: https://github.com/korty258/BilibiliDown-Rust/compare/v0.3.0...HEAD
[v0.3.0]: https://github.com/korty258/BilibiliDown-Rust/compare/v0.2.2...v0.3.0
[v0.2.2]: https://github.com/korty258/BilibiliDown-Rust/compare/v0.2.1...v0.2.2
[v0.2.1]: https://github.com/korty258/BilibiliDown-Rust/compare/v0.2.0...v0.2.1
[v0.2.0]: https://github.com/korty258/BilibiliDown-Rust/releases/tag/v0.2.0
