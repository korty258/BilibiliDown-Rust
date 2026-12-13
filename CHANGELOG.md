# Changelog

本项目遵循语义化版本号规范（Semantic Versioning），记录各版本的主要功能与修复。

## [v0.3.0] - 2026-12-13

### Reliability & Hardening
- **下载器并发与分片校验全面加固**：
  - 引入结构化取消/暂停信号（`TaskSignal` / `WorkerStop`），在暂停、取消或任一分片出错时即时联动中止所有并发工作协程，并等待所有句柄安全退出后再清理 `.seg*.part` 临时文件，彻底消除 Windows 文件句柄占用与残留。
  - 引入动态并发限流器（`DynamicConcurrency`），修改「最大同时下载任务数」保存后立即热生效，无需重启。
  - 分片工作线程新增严格 `HTTP 206` 与 `Content-Range` 起始偏移校验及单分片指数退避重试，避免服务端无视 `Range` 返回 `200 OK` 导致的文件损坏。
  - 单文件/音频下载统一先写入 `.part` 临时文件并在完成后原子重命名；DASH 临时前缀加入 `cid` 维度防止不同分 P/视频碰撞；弹幕下载补充 `.error_for_status()` 校验。
- **原子持久化与数据安全**：
  - 新增 `fs_util::write_atomic` / `write_atomic_private`（临时文件写入 + `sync_all` + 原子重命名，Unix 下 Cookie 凭证文件限制为 `0600` 权限），覆盖配置、下载历史、去重仓库、Cookie 与批量规则保存。
  - 配置文件（`bili-rust.json`）与历史文件（`history.json`）损坏时自动备份为 `.corrupt.<timestamp>`，避免静默清空历史记录；`RwLock` 统一具备 Poison 恢复能力。
- **HTTP 客户端热重载与稳定性修复**：
  - 修复 `BiliClient::get_json` 截取非 JSON 响应预览时在多字节中文 UTF-8 字符中间切片可能触发 panic 的隐患。
  - 支持代理、TLS、User-Agent 等配置校验与零停机热重载（代理地址非法时拒绝保存，不破坏当前运行客户端）。
  - 为 WBI 密钥缓存增加 6 小时 TTL，遇到 `-403` / `-352` 签名拒绝时自动失效缓存并重试一次。
- **FFmpeg 子进程与文件路径加固**：
  - 所有 FFmpeg 子进程启用 `kill_on_drop(true)` 与超时护栏，合并分段列表使用唯一临时文件名 + RAII 自动清理，并统一校验输出文件非空。
  - 文件名与路径清理补充过滤 ASCII 控制字符、剥离末尾空格与 `.`、转义 Windows 保留设备名（`CON`/`NUL`/`PRN`/`AUX`/`COM1-9`/`LPT1-9`）、按 UTF-8 字符数截断超长名称，以及超过 `(99)` 重名时追加时间戳兜底。
- **解析器与通知健壮性**：
  - 收藏夹解析优先复用 `ugc.first_cid` 并跳过失效条目（`attr != 0`）；收藏夹与 UP 主空间补查 `cid` 升级为受限并发（`buffer_unordered(4)`）。
  - Webhook 通知在 `HTTP 200` 响应下新增解析钉钉/企微（`errcode != 0`）与飞书（`code`/`StatusCode != 0`）业务错误码。

### Desktop & Security
- **标准用户目录与优雅启动**：打包版应用默认使用系统标准配置目录（`app_config_dir`）与下载目录（`Downloads/BilibiliDown`），同时保留开发目录与便携模式（`portable` 标记）兼容；启动初始化失败时自动回退而非直接 panic 崩溃。
- **安全加固**：启用最小化 Tauri CSP 策略（放行 B 站 `hdslb.com` 封面、SVG Data URI 二维码与 Tauri IPC），并移除扫码登录弹窗中的 `dangerouslySetInnerHTML`。
- **桌面交互完善**：绑定「最小化窗口时隐藏到系统托盘」设置项；修复解析页与批量页在默认画质异步加载完成前的同步问题；下载队列所有操作补齐可见错误反馈。

### Testing & CI
- 新增离线本地 Mock HTTP 集成测试套件（覆盖多线程 `206` 重组、`200 OK` 伪 Range 拦截、Akamai `403` 有界分块回退、取消清理 `.part`、中文 HTML UTF-8 截断、Webhook 业务错误码与非法代理拦截）。
- GitHub Actions CI 流水线升级：新增 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings` 质量门禁，并扩展至 `ubuntu-22.04`、`windows-latest`、`macos-latest` 三端矩阵。

---

## [v0.2.2] - 2026-12-06

### Fixed
- **UP 主合集解析修复**：将已下线的旧接口 `/x/polymer/space/seasons_archives_list` 迁移至新接口 `/x/polymer/web-space/seasons_archives_list`，修复解析 `space.bilibili.com/<uid>/lists/<sid>?type=season` 时返回 HTML 导致 JSON 解析失败的问题。
- **合集链接兼容性增强**：支持不带 `?type=season` 参数的 `/lists/<sid>` 链接，并将单页分页上限放宽至 `30`。

### Docs & CI
- 全面完善 `README.md`（支持链接格式速查表、B 站官方清晰度权限说明、命名模板与批量规则示例、CLI 指南与 FAQ）。
- 新增 `CHANGELOG.md`，并升级 GitHub Actions `Release` 流水线以自动从 `CHANGELOG.md` 提取当前版本的发版说明。

---

## [v0.2.1] - 2026-12-06

### Fixed
- **Windows 控制台闪窗修复**：为所有 `ffmpeg.exe` 子进程调用统一添加 Windows `CREATE_NO_WINDOW`（`0x08000000`）创建标志，彻底消除点击「引擎设置」或混流合并视频时弹出黑色控制台窗口的问题。

---

## [v0.2.0] - 2026-12-06

### Added
- **全新 Rust + Tokio + Tauri 2 架构**：构建 `bili-core`（纯 Rust 异步引擎）、`bili-cli`（命令行工具）与 `bili-desktop`（React + TypeScript 桌面应用）。
- **全站解析器覆盖**：支持 BV / AV / `b23.tv` 短链、番剧（`ep`/`ss`/`md`）、课程（`cheese`）、收藏夹（`ml`/`favlist`）、UP 主空间/合集/系列、稍后再看、音频与歌单（`au`/`am`）、专栏/Opus 图文（`cv`/`opus`）及互动视频分支节点。
- **高性能下载引擎**：
  - 支持 DASH（M4S 音视频分离 + FFmpeg 无损混流）、FLV、MP4、音频、CC 字幕（JSON → SRT）、弹幕（XML → ASS）与封面原图。
  - 支持多线程 HTTP Range 并发分片加速、`.part`/`.seg` 断点续传、暂停/继续/重试/取消、主备 CDN 自动切换及 Akamai 有界分块兼容。
  - 实时探测服务端下发画质权限，逐档标明 `需登录`/`需大会员`/`当前无权限` 并在自动降级时精确提示。
- **登录与自动续期**：支持扫码登录（SVG / 终端二维码）、Cookie 粘贴登录（含分步引导与字段校验）及纯 Rust RSA-OAEP (SHA-256) Cookie 自动刷新。
- **历史、批量与推送**：支持结构化下载历史管理（搜索、打开目录、移除去重重下）、兼容原版 `batchDownload.config` 批量规则任务、Webhook 完成推送（钉钉/飞书/企微/Discord/通用 JSON）。
- **桌面体验与自动化发布**：支持浅色 / 深色 / 跟随系统（默认）主题、系统托盘、原生目录/文件选择弹窗、Windows 安装包内置 `ffmpeg.exe`，以及 GitHub Actions CI + 三端自动打包发布流水线。
