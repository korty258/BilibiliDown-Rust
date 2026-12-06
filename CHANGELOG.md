# Changelog

本项目遵循语义化版本号规范（Semantic Versioning），记录各版本的主要功能与修复。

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
