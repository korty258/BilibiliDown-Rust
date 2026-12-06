# BilibiliDown-Rust

[![CI](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/ci.yml/badge.svg)](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/ci.yml)
[![Release](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/release.yml/badge.svg)](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/release.yml)
[![License](https://img.shields.io/badge/license-Apache%202.0-blue.svg)](LICENSE)

基于 **Rust + Tokio + Tauri 2 + React/TypeScript** 重构的跨平台 B 站视频下载器，灵感与协议设计致敬开源项目 [nICEnnnnnnnLee/BilibiliDown](https://github.com/nICEnnnnnnnLee/BilibiliDown)。

采用 **Cargo Workspace** 分层架构，将纯异步核心引擎 `bili-core` 与命令行 `bili-cli`、现代桌面应用 `bili-desktop` 彻底解耦。

---

## 核心特性

- **全站解析覆盖**：BV / AV / `b23.tv` 短链、番剧（`ep`/`ss`/`md`）、课程（`cheese` `ep`/`ss`）、收藏夹（`ml`/`favlist`）、UP 主空间/合集/系列、稍后再看（`watchlater`）、音频与歌单（`au`/`am`）、专栏/Opus 图文（`cv`/`opus`）、互动视频分支节点。
- **高性能下载引擎**：
  - 支持 DASH（M4S 音视频分离 + FFmpeg 无损混流）、FLV、MP4、音频、CC 字幕（JSON → SRT）、弹幕（XML → ASS）与封面原图。
  - **多线程 HTTP Range 并发分片加速**与 `.part`/`.seg` 断点续传（内置有界分块兼容 Akamai / 境外镜像节点）。
  - 任务队列支持实时网速进度、**暂停 / 继续 / 重试 / 取消**、下载完成一键打开所在目录。
  - **官方画质权限实时探测**：结合服务端实际下发流 ID，逐档标明 `需登录` / `需大会员` / `当前无权限`，发生降级时精确提示请求与实际画质。
- **登录与 Cookie 自动续期**：
  - 支持手机扫码登录（SVG / 终端二维码）与 Cookie 粘贴导入（内置步骤引导与 `SESSDATA` 校验）。
  - 内置纯 Rust **RSA-OAEP (SHA-256) Cookie 自动刷新**，启动时自动检查续期，也支持手动触发刷新。
- **历史、去重与批量追更**：
  - 结构化 **下载历史管理**（搜索、打开目录、移除去重记录允许重下），并兼容原版 `config/repo.config` 与 `config/app.config`。
  - 兼容原版 `batchDownload.config` 条件规则批量下载与钉钉/飞书/企微/Discord/通用 Webhook 完成推送。
- **现代跨平台桌面端**：
  - 支持 **浅色 / 深色 / 跟随系统（默认）** 主题实时切换、系统托盘（关闭最小化到托盘）与原生文件/目录选择弹窗。
  - Windows 安装包默认内置 `ffmpeg.exe`，开箱即用。

---

## 目录结构

```text
.
├── Cargo.toml                  # Cargo Workspace 根清单
├── crates/
│   ├── bili-core/              # 纯 Rust 异步核心引擎
│   └── bili-cli/               # 命令行工具 `bili`
├── apps/
│   └── desktop/                # Tauri 2 + React + TypeScript 桌面端
└── .github/workflows/          # CI 测试与多平台自动打包发布流水线
```

---

## 快速开始

### 1. 直接下载发行版
前往 [GitHub Releases](https://github.com/korty258/BilibiliDown-Rust/releases) 下载对应平台的桌面安装包或 `bili` 命令行可执行文件。

### 2. 从源码构建与运行
前置要求：Rust stable、Node.js 20+（桌面端）、以及系统 `ffmpeg`（Windows 已随仓库内置在 `apps/desktop/src-tauri/resources/ffmpeg.exe`）。

```bash
# 运行全部单元测试
cargo test --workspace

# 运行 CLI
cargo run -p bili-cli -- status
cargo run -p bili-cli -- login
cargo run -p bili-cli -- parse BV1Yx411w777
cargo run -p bili-cli -- download BV1Yx411w777 -q 80 --danmaku --cover
cargo run -p bili-cli -- refresh-cookie
cargo run -p bili-cli -- history
cargo run -p bili-cli -- batch config/batchDownload.config

# 启动 Tauri 2 桌面端开发模式
cd apps/desktop
npm install
npm run tauri dev

# 构建桌面端正式安装包
npm run tauri build
```

---

## 开源协议与致谢

本项目遵循 **Apache License 2.0** 协议开源（见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)）。

- 原版 Java 项目：[nICEnnnnnnnLee/BilibiliDown](https://github.com/nICEnnnnnnnLee/BilibiliDown)（Apache-2.0）
- AV/BV 转换算法：[Colerar/abv](https://github.com/Colerar/abv)（MIT）
- B 站 API 文档：[SocialSisterYi/bilibili-API-collect](https://github.com/SocialSisterYi/bilibili-API-collect)（CC BY-NC 4.0）
- Windows 预编译 FFmpeg：[nICEnnnnnnnLee/FFmpeg-Builds](https://github.com/nICEnnnnnnnLee/FFmpeg-Builds)
