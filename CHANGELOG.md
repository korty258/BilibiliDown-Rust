# Changelog

本项目遵循 [Keep a Changelog 1.1.0](https://keepachangelog.com/zh-CN/1.1.0/) 规范与 [语义化版本 2.0.0 (SemVer)](https://semver.org/lang/zh-CN/)。  
All notable changes to **BilibiliDown-Rust** are documented in this file.

> 文档主页：[简体中文 README](README.md) | [English README](README_EN.md)

## [Unreleased]

_暂无未发布变更。_

---

## [v1.0.0] - 2026-12-26

> [!IMPORTANT]
> **BilibiliDown-Rust v1.0.0 正式版发布！** 完整覆盖 **Windows / macOS / Linux** 桌面端、CLI 与 **Android 12+（API 31+）** 移动端。本版在 `v1.0.0-rc.1` 基础上修复了便携模式/深目录 Windows FFmpeg 混流长路径、桌面端队列状态胶囊换行及 Linux AppImage 打包过滤问题，并上线全新双语实机图文 README。

### Fixed / 问题修复
- **Windows FFmpeg 深目录与相对路径混流修复**：在 `bili-core` 调用 FFmpeg 执行 `mux` / `remux` / `concat` 前统一解析并规范化输入、拼接列表与输出路径；当绝对路径达到 240+ UTF-16 字符（接近 Win32 `MAX_PATH` 260 字符上限，如便携模式 `./download` 或深层下载目录下的 `.bili-work/v1/...` 工作区路径）时自动切换 `\\?\` / `\\?\UNC\` 扩展长路径，彻底消除内置 `ffmpeg.exe` 报错 `No such file or directory`。
- **桌面端下载队列长标题排版修复**：为 `.task-title` 补充 `flex: 1 1 auto; min-width: 0;`，并为 `.task-actions` 与 `.status-pill` 补充 `flex-shrink: 0` / `white-space: nowrap`，避免长视频标题将右侧状态胶囊挤压成竖向折行。
- **Linux Release AppImage 产物过滤**：收紧 `release.yml` Linux 桌面产物收集路径，仅采集 `bundle/appimage` 顶层应用本体并排除 `linuxdeploy-*.AppImage` 工具缓存文件。

### Changed / 文档与展示
- **双语 README 与实机预览焕新**：新增桌面端（浅色解析、深色主题、并发队列、下载历史）与 Android 端（解析首页、多 P 解析、账号设置）共 7 张实机截图，补全 `SHA256SUMS.txt` 校验指南、双端验收现状与 `v1.0.0` 全特性说明。

---

## [v1.0.0-rc.1] - 2026-12-26

> [!IMPORTANT]
> 本版本是 **BilibiliDown Rust 1.0.0** 的首个候选发布版（RC1），经过三轮全仓安全/并发深度审计，并在 **Windows 11 VM（21/21 全量 + 真网金丝雀）** 与 **Android API 37 AVD（8/8 全量 + 15/15 插桩测试 + 16 KB 对齐签名校验）** 双端模拟实机环境通过验收。

### Security / 安全加固
- **路径与协议安全边界**：严格白名单过滤远端字幕 `lan`、音频后缀与输出 `stem`/扩展名，阻断路径穿越；`b23.tv` 改为严格主机提取，登录 Cookie 仅发往 `https://*.bilibili.com`；Webhook 接入独立严格 TLS 客户端与自定义 DNS IP 校验，防范云元数据与 DNS 重绑定 SSRF，并增加响应体 64 KiB 上限与 URL/代理凭证错误脱敏。
- **端侧与 Android 权限收紧**：`save_config` 全平台锁定 `config_dir`（Android 同步锁私有下载目录与 TLS）；`open_in_folder` 引入路径白名单、拒绝 UNC/设备路径并改用 Windows STA `SHOpenFolderAndSelectItems`；`ShareIntentBridge` 移除 `coerceToText` 消除外部 `content://` 同步读流风险并清理未用 `FileProvider`；`open_media_file` 严格校验 `MediaStore.AUTHORITY` 与 MIME 白名单；`MediaPlugin.allowedRoots()` 精确限定下载与缓存目录，彻底隔离 `no_backup/session.vault`。
- **凭据持久化与自愈**：Unix 私密原子写以 `0o600` 原子创建、`AppConfig` 启用私密保存；`set_cookies` 改为先隔离校验再磁盘优先持久化，引入 `session_epoch` 消除登录/登出/刷新竞态；Android `SessionVault` 升级 v2 GCM AAD 绑定（兼容 v1），捕获 Keystore `ProviderException` 实现损坏自愈回落未登录态。

### Fixed / 问题修复
- **下载引擎与跨文件系统提交**：修复单流/4 MiB 分块/多线程分片重试 `set_len` 游标偏移与 Windows `AccessDenied` 问题；修复 `Committing` 阶段错误误结算为 `Paused` 与 Akamai 403 探测清断点问题；`download_direct_urls` 改用计数守卫防队列饥饿；无覆盖提交在 exFAT/FAT32/NAS 等不支持硬链接的环境自动回退平台原生原子无覆盖重命名（Windows 长路径 `MoveFileExW` / Linux & Android `SYS_RENAMEAT2` / macOS `renamex_np`）；弹幕解压统一拦截 Deflate/Zlib/Gzip 64 MiB 炸弹并转义 ASS 控制符；修复小写 `bv1...` 解析与番剧正则优先级冲突。
- **Android 生命周期、前台服务与原生混流**：解耦 `MediaPlugin`/`SessionPlugin` 为进程级单例资源，修复 Activity 销毁重建打断后台下载或令插件失效的问题；`DownloadForegroundService` 通过主线程 `commandSeq` 串行化消除竞态并加入 Android 15+ `onTimeout` 熔断与前台新任务恢复；`MediaStoreExporter` 加锁并启用 `setIncludePending` 防并发重名冲突；`NativeMediaMuxer` 预扫 GOP 真实最小 PTS 修复 B 帧拼接重叠并校验 `csd-0`/`csd-1`/`csd-2`。
- **桌面/移动前端与 CLI**：修复后台下载期间桌面端扫码登录轮询被饿死的问题；新增全局 `AppErrorBoundary`，修复 `ParseView` / `SettingsView` / `HistoryView` / `BatchView` / `QueueView` 并发竞态、数字输入编辑与桌面头像 HTTPS 归一化；`bili-cli` 新增 `--cookie-stdin`/`--cookie-file`、`Ctrl+C` 优雅暂停收敛与严格非零退出码。

### Changed / 工程与发布流水线
- **单写者原子发布与完整 CI 门禁**：`release.yml` 升级为三端 `upload-artifact` + 唯一 `finalize-release` 校验 9 类产物并生成 `SHA256SUMS.txt` 一次性发布，补齐 Android `arm64-v8a` 与 `universal` APK 自动构建校验；`ci.yml` 补齐前端 lint/test 与 Android 编译/JVM 单测门禁；新增脱敏后的双端自动化 E2E 回归套件（`e2e/`）。

---

## [v1.0.0-pre.1] - 2026-12-25

> [!IMPORTANT]
> 本版本是 **BilibiliDown Rust 1.0.0** 的首个全平台预发布版，首次将完整的 **Android 12+（API 31+）** 原生客户端合入主线，并全面焕新桌面端与移动端品牌图标。

### Added / 新增
- **Android 12+ 原生支持合入主线**：基于 Tauri 2 + Rust 核心引擎 + Kotlin 原生桥接实现完整移动端体验，包含视频解析、扫码/Cookie 加密凭据登录（Android Keystore AES-GCM）、原生 `MediaMuxer` 音视频封装与 `MediaStore.Downloads` 公共目录导出（`Download/BilibiliDown`）。
- **Android 后台保活与系统通知**：接入 `dataSync` 前台服务、静默进度通知栏与终态结果提醒，支持息屏与后台持续下载。
- **B 站系统分享与持久化断点队列**：支持从 B 站 App 通过系统分享（`ACTION_SEND`）冷/热启动自动解析；未完成队列与导出检查点持久化至 `queue.json`，支持进程强杀重启后恢复。
- **移动端设置、附属文件与安全缓存清理**：支持在解析页勾选弹幕（`.ass`）、字幕（`.srt`）、封面（`.jpg`），设置页支持查看占用并互斥安全清理私有临时缓存。
- **全新品牌 Logo 适配**：全平台统一升级为极简珊瑚粉小电视 + 下载播放箭头图标，适配 Windows 透明底 `.ico`/多尺寸 PNG、macOS `.icns`、Android 浅色（`#FFFFFF`）/ 深色（`#111827`）自适应图标与 Material You 单色图标。

### Fixed / 问题修复
- **音轨完整性与画质回退上限**：Android 原生封装不再静默丢弃仅含 Dolby/FLAC 的音轨，AV1 兼容性画质回退严格不超过用户请求画质。
- **模式感知去重**：下载历史持久化下载模式（`All`/`VideoOnly`/`AudioOnly`）并按 `cid + mode` 精准去重，避免仅视频文件阻塞完整音视频重下。
- **CLI 中断与批处理恢复**：修复 CLI 单条与批处理任务意外退出后重试被持久化暂停任务阻塞的问题，并准确统计批处理入队数。
- **两阶段原子导出与并发加固**：Android 主文件导出升级为两阶段 `IS_PENDING` 原子提交，失败/重试/重新入队与重启恢复均保障唯一成品、零残留；入队与缓存清理按保存目录加读写互斥锁（阻塞线程持锁），入队/恢复与执行器启动零间隙防取消卡死；冷启动系统分享等待加密会话恢复后再解析。

---

## [v0.4.1] - 2026-12-22

> [!IMPORTANT]
> **macOS 和 Linux 未经实机验证。** 本版已在 Windows 11（NTFS）完成核心功能验收。使用 macOS 或 Linux 时，建议先用小任务测试暂停、续传和音视频合并。
>
> **macOS and Linux are unverified on native hardware.** Core functionality was tested on Windows 11 (NTFS). Try a small download first to check pause, resume, and audio/video merging.

### Fixed / 问题修复
- 修复批量暂停、取消和快速重试时可能出现的队列卡住、任务重复执行和旧进度覆盖新状态的问题。
- 加强断点续传校验，避免切换下载线路、资源版本变化或服务器返回异常数据时拼接出损坏的文件。
- 修复多个任务同时下载时可能争用临时文件或覆盖已有成品的问题。改进 FFmpeg 异常退出和取消后的清理。

### Upgrade notes / 升级提示
- 升级前请退出旧版桌面端和命令行工具。无法验证的旧断点将从头下载，原临时文件会保留，可能占用额外空间。
- 关闭自动编号时，目标文件已存在会提示冲突并保留原文件。部分不支持文件锁或硬链接的磁盘可能无法完成下载。

---

## [v0.4.0] - 2026-12-17

### Added / 新增
- **队列一键批量控制**：下载队列顶部新增 **「一键暂停」「一键重新开始」「一键取消」** 按钮（实时显示可操作任务数量与禁用状态），底层同步暴露 `pause_all_tasks` / `resume_or_retry_all_tasks` / `cancel_all_tasks` 接口。
- **仅视频 / 仅音频下载模式**：解析下载页与批量任务页在画质选择旁新增 **「音视频合并 / 仅视频 / 仅音频」** 选择器，CLI `bili batch` 同步支持 `--mode all|video|audio`；下载队列条目清晰标注 `仅视频` / `仅音频` 标识。
- **离线集成测试扩展**：新增批量队列控制（暂停/取消/重新开始）、DASH 仅视频/仅音频流选择及删除本地文件后自动允许重下 3 项集成测试（全量 29 项测试）。

### Changed / 优化与变更
- **分离流模式智能适配**：选择「仅视频」或「仅音频」时自动走 DASH 分离流（不受全局首选 FLV/MP4 格式限制），仅音频模式下自动屏蔽无关的视频分辨率降级提示。
- **去重跳过体验升级**：当本地文件确实存在而被去重跳过时，队列条目附带现有文件路径并支持直接点击 **「打开目录」** 定位文件。

### Fixed / 问题修复
- **删除文件后被去重缓存误拦**：修复启用仓库去重后，用户在本地删除已下载文件再重新下载仍被 `repo.config` 拦截跳过的问题；现在跳过前会校验本地实际文件是否存在（并区分音视频与仅音频模式），文件已删时自动清理失效去重记录并允许重新下载。
- **Windows 内置精简 FFmpeg 封装 `.m4a` 失败**：内置 `ffmpeg.exe` 未编译 `ipod` 封装器，修复为输出 `.m4a`/`.m4s` 时显式指定 `-f mp4`，彻底解决仅音频下载报错 `Unable to find a suitable output format`。
- **进度上报毫秒级竞态加固**：多线程 `reporter_handle` 改为同时监听 `signal.wake` 即时退出，全部进度与阶段更新接入 `TaskSignal` 实例守卫，彻底杜绝暂停/取消/快速重开场景下的状态或进度条覆写跳变。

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

[Unreleased]: https://github.com/korty258/BilibiliDown-Rust/compare/v1.0.0...HEAD
[v1.0.0]: https://github.com/korty258/BilibiliDown-Rust/compare/v1.0.0-rc.1...v1.0.0
[v1.0.0-rc.1]: https://github.com/korty258/BilibiliDown-Rust/compare/v1.0.0-pre.1...v1.0.0-rc.1
[v1.0.0-pre.1]: https://github.com/korty258/BilibiliDown-Rust/compare/v0.4.1...v1.0.0-pre.1
[v0.4.1]: https://github.com/korty258/BilibiliDown-Rust/compare/v0.4.0...v0.4.1
[v0.4.0]: https://github.com/korty258/BilibiliDown-Rust/compare/v0.3.0...v0.4.0
[v0.3.0]: https://github.com/korty258/BilibiliDown-Rust/compare/v0.2.2...v0.3.0
[v0.2.2]: https://github.com/korty258/BilibiliDown-Rust/compare/v0.2.1...v0.2.2
[v0.2.1]: https://github.com/korty258/BilibiliDown-Rust/compare/v0.2.0...v0.2.1
[v0.2.0]: https://github.com/korty258/BilibiliDown-Rust/releases/tag/v0.2.0
