<div align="center">

# BilibiliDown-Rust

**基于 Rust + Tokio + Tauri 2 + React/TypeScript 的跨平台高性能 B 站视频下载器**

[![CI](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/ci.yml/badge.svg)](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/ci.yml)
[![Release](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/release.yml/badge.svg)](https://github.com/korty258/BilibiliDown-Rust/actions/workflows/release.yml)
[![GitHub Release](https://img.shields.io/github/v/release/korty258/BilibiliDown-Rust?color=fb7299)](https://github.com/korty258/BilibiliDown-Rust/releases)
[![Rust](https://img.shields.io/badge/Rust-1.80%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![Tauri 2](https://img.shields.io/badge/Tauri-2.x-24C8DB?logo=tauri)](https://v2.tauri.app/)
[![License](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](LICENSE)

**简体中文** | [English](README_EN.md)

[核心特性](#核心特性) · [支持链接](#支持的链接与编号格式) · [安装指南](#下载与安装) · [CLI 用法](#cli-命令行指南) · [配置与便携模式](#配置目录与便携模式) · [常见问题](#常见问题faq)

</div>

---

**BilibiliDown-Rust** 是受开源项目 [nICEnnnnnnnLee/BilibiliDown](https://github.com/nICEnnnnnnnLee/BilibiliDown) 启发并以现代 Rust 技术栈全面重构的跨平台 B 站解析与下载工具。

项目采用 **Cargo Workspace** 分层架构，将纯异步核心引擎 `bili-core` 与命令行工具 `bili-cli`、Tauri 2 桌面客户端 `bili-desktop` 完全解耦——单文件体积小、内存占用低、无运行环境依赖，开箱即用。

## 核心特性

- **全站解析覆盖**：支持投稿视频（BV/AV）、`b23.tv` 短链、番剧/影视、课堂课程、收藏夹、UP 主空间/合集/系列、稍后再看、音频/歌单、专栏/Opus 图文与互动视频分支。
- **高可靠多线程下载引擎**：
  - 支持 HTTP Range 多线程并发分片加速与 `.part` / `.seg*.part` 断点续传，自动切换主备 CDN 并兼容 Akamai 有界分块节点。
  - 内置严格 `HTTP 206` 与 `Content-Range` 起始偏移校验、单分片指数退避重试、结构化取消/暂停与临时文件自动清理，避免文件损坏或句柄残留。
  - 支持动态并发限流与代理/TLS 配置热重载，修改设置后立即生效无需重启。
- **完整流与附属资源**：支持 DASH（M4S 音视频分离 + FFmpeg 无损混流）、FLV、MP4、FLAC/M4A 音频、CC 字幕（JSON → SRT）、弹幕（XML → ASS）与封面原图。
- **官方画质权限实时探测**：结合 B 站服务端真实下发流 ID，逐档标明 `需登录` / `需大会员` / `当前无权限`，触发自动降级时在队列中精确提示「请求画质 → 实际画质」及降级原因。
- **扫码登录 & Cookie 自动续期**：支持 SVG / 终端扫码登录、带步骤引导的 Cookie 粘贴导入，以及纯 Rust **RSA-OAEP (SHA-256)** Cookie 自动刷新。
- **数据安全与持久化**：配置、下载历史、去重仓库与 Cookie 凭证全面采用原子写入（Unix 下 Cookie 权限 `0600`），JSON 损坏自动备份为 `.corrupt.<timestamp>` 不静默丢数据。
- **历史、批量追更与通知推送**：内置结构化下载历史管理、兼容原版 `app.config` / `repo.config` / `batchDownload.config`，支持钉钉 / 飞书 / 企微 / Discord / 通用 Webhook 推送（含业务错误码校验）。
- **现代桌面体验**：支持 **跟随系统（默认）/ 浅色 / 深色** 主题实时切换、系统托盘（支持关闭或最小化隐藏到托盘）、最小安全 CSP 策略与原生目录/文件选择器；Windows 安装包内置 `ffmpeg.exe`。

---

## 支持的链接与编号格式

| 内容类型 | 示例输入 |
| --- | --- |
| 普通视频（BV / AV） | `BV1Yx411w777`、`av250000`、`https://www.bilibili.com/video/BV...` |
| 短链接 | `https://b23.tv/...` |
| 番剧 / 影视 | `ep123456`、`ss12345`、`md12345`、`https://www.bilibili.com/bangumi/play/ep...` |
| 课堂 / 课程 | `https://www.bilibili.com/cheese/play/ss...`、`.../cheese/play/ep...` |
| UP 主合集 | `https://space.bilibili.com/<uid>/lists/<sid>?type=season`、`.../channel/collectiondetail?sid=<sid>` |
| UP 主系列 | `https://space.bilibili.com/<uid>/lists/<sid>?type=series`、`.../channel/seriesdetail?sid=<sid>` |
| UP 主全部投稿 | `https://space.bilibili.com/<uid>/video`、`https://space.bilibili.com/<uid>` |
| 收藏夹 | `ml123456`、`https://space.bilibili.com/<uid>/favlist?fid=<fid>` |
| 稍后再看 | `https://www.bilibili.com/watchlater/#/list` 或直接输入 `watchlater` / `稍后再看` |
| 音频 / 歌单 | `au123456`、`am123456`、`https://www.bilibili.com/audio/au...` |
| 图文动态 / 专栏 | `https://www.bilibili.com/opus/<id>`、`https://t.bilibili.com/<id>`、`https://www.bilibili.com/read/cv<id>` |
| 互动视频 | 直接输入对应 BV 链接，自动遍历故事线分支节点 |

---

## 清晰度（QN）与权限规则

| `qn` | 清晰度 / 资源类型 | B 站官方权限要求 |
| --- | --- | --- |
| `16` / `32` | 流畅 360P / 清晰 480P | 游客免登录 |
| `64` / `80` | 高清 720P / 高清 1080P | 需登录（普通视频未登录时通过 `try_look` 机制部分可试看） |
| `74` | 高清 720P60 | 需登录 |
| `112` / `116` | 高清 1080P+ 高码率 / 1080P60 | 需大会员 |
| `120` / `125` / `126` / `127` | 超清 4K / 真彩 HDR / 杜比视界 / 8K | 需大会员 |
| `800` / `801` | CC 字幕（SRT）/ 弹幕（ASS） | 字幕需登录 / 弹幕免登录 |

---

## 下载与安装

> **v1.0.0-pre.1 平台说明**
>
> Windows 11（NTFS）与 **Android 12+（API 31+）** 已完成核心功能验证。**macOS 和 Linux 未经实机验证**，请先用小任务试下载，确认暂停、续传和音视频合并正常。

### 方式一：下载预编译发行版（推荐）

前往 [GitHub Releases](https://github.com/korty258/BilibiliDown-Rust/releases) 获取最新版本（完整变更日志见 [CHANGELOG.md](CHANGELOG.md)）：

| 平台 | 桌面端 / 移动端安装包 | 命令行工具（CLI） | FFmpeg / 运行说明 |
| --- | --- | --- | --- |
| **Windows (x64)** | `*_x64-setup.exe` | `bili-windows-x86_64.exe` | 安装包已内置 `ffmpeg.exe`，零配置即用 |
| **macOS (Apple Silicon)** | `*.dmg` | `bili-macos-aarch64` | 需预先安装：`brew install ffmpeg` |
| **Linux (x64)** | `*.AppImage` / `*.deb` | `bili-linux-x86_64` | 需预先安装：`sudo apt install ffmpeg` |
| **Android (12+ / API 31+)** | `*-arm64-v8a.apk` / `*-universal.apk` | - | 原生 `MediaMuxer` + `MediaStore` 导出至 `Download/BilibiliDown`，无需 FFmpeg（支持 Keystore AES-GCM 加密凭据、系统分享与后台前台服务；若发行版未配置签名密钥则附带 `*-unsigned.apk`，需自行签名后安装） |

### 方式二：从源码构建

> 前置环境：Rust stable、Node.js **22.18+**（运行 `npm test` 原生 TypeScript 单测需 Node.js 22.18+；仅执行前端构建兼容 Node.js 20+）、FFmpeg（Linux 构建桌面端另需 WebKitGTK/AppIndicator 系统依赖；Android 构建另需 JDK 17、Android SDK/NDK 与 `aarch64-linux-android` / `x86_64-linux-android` Rust target）。

```bash
# 1. 运行代码格式、Clippy 与全量单元/集成测试
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 2. 启动 Tauri 2 桌面端开发模式（或执行前端 lint / 单测 / 构建）
cd apps/desktop
npm install
npm run lint
npm test
npm run tauri dev

# 3. 打包当前平台桌面安装包
npm run tauri build

# 4. 构建 Android APK（需提前配置 ANDROID_HOME 与 NDK_HOME）
npm run tauri -- android build --apk --ci --target aarch64 x86_64
```

---

## CLI 命令行指南

```bash
# 查看登录态、FFmpeg 状态与当前配置摘要
bili status

# 手机终端扫码登录（推荐）
bili login

# 安全导入 Cookie：通过标准输入或本地文件传入（推荐，避免泄露到 Shell 历史与进程列表）
echo "SESSDATA=...; bili_jct=...; DedeUserID=..." | bili login --cookie-stdin
bili login --cookie-file path/to/cookies.txt

# （不推荐）直接通过命令行参数传入 Cookie
bili login --cookie "SESSDATA=...; bili_jct=...; DedeUserID=..."

# 检查并自动刷新 Cookie（仅扫码登录保存了 refresh_token 时可用，加 --force 强制刷新）
bili refresh-cookie

# 解析任意链接（加 --json 输出结构化 JSON，支持 -p/--page 翻页）
bili parse "https://space.bilibili.com/525210770/lists/2576611?type=season"
bili parse "ml123456" --page 2 --json

# 下载视频（支持指定画质、分P、格式/流模式与附带弹幕/字幕/封面）
bili download BV1Yx411w777 -q 80 --danmaku --subtitle --cover
bili download BV1Yx411w777 -q 80 --clips 1,3,5 --format dash --mode all

# 执行批量追更规则文件（可用 -q 覆盖默认清晰度）
bili batch config/batchDownload.config -q 80

# 搜索下载历史 / 离线 AV-BV 互转 / 本地 XML 弹幕转 ASS
bili history -k Rust
bili convert-id BV1Yx411w777
bili xml2-ass input.xml output.ass --width 1920 --height 1080
```

> 提示：可通过全局参数 `--config-dir <路径>` 指定配置目录（CLI 默认 `./config`）。

---

## 配置目录与便携模式

- **安装版桌面客户端（默认）**：自动将配置、Cookie、下载历史与去重仓库保存在操作系统标准用户配置目录（Windows `%APPDATA%/com.bilibilidown.rust`、macOS `~/Library/Application Support/com.bilibilidown.rust`、Linux `~/.config/com.bilibilidown.rust`），默认下载路径为系统 `Downloads/BilibiliDown`。
- **便携模式（Portable Mode）**：在桌面端可执行文件同级目录下创建一个空文件 `portable`（或已有本地 `config/bili-rust.json`），即可将配置与数据全部留在程序同级 `config/` 目录中，方便 U 盘或免安装迁移。

<details>
<summary><strong>展开查看：文件命名模板语法 & 批量追更规则示例</strong></summary>

### 自定义命名模板（兼容原版语法）

默认模板：`(:listName listName/)avTitle-pAv2-(:clipTitle clipTitle-)qn`

- **常用变量**：`avId`、`numAvId`、`pAv` / `pAv2` / `pAv3`、`pDisplay` / `pDisplay2`、`qn`、`avTitle`、`clipTitle`、`UpName`、`UpId`、`listName`、`listOwnerName`、`cTime`、`favTime`
- **条件块**：`(:字段 存在时拼接)`、`(!字段 不存在时拼接)`，桌面端「引擎设置」支持实时预览，并自动过滤非法/控制字符、末尾点号与 Windows 保留设备名。

### 批量规则配置（`batchDownload.config`）

```ini
[url:https://space.bilibili.com/378034/video]
start.page = 1
max.pages = 3
qn = 80
stop.condition = _:downloaded
stop.condition = page>2
download.condition = avTitle:.*教程.*, cTime>2025-01-01
stop.bv.bounds = exclude
```

</details>

---

## 项目结构

```text
.
├── Cargo.toml                  # Cargo Workspace 根配置
├── CHANGELOG.md                # 完整版本更新日志
├── crates/
│   ├── bili-core/              # 纯 Rust 异步核心引擎（解析、下载、WBI、弹幕、历史、批量、推送）
│   │   └── tests/              # 离线 Mock HTTP 健壮性集成测试
│   └── bili-cli/               # 命令行工具 `bili`
├── apps/
│   └── desktop/                # Tauri 2 + React 19 + TypeScript 桌面端与 Android 客户端
│       ├── src/                # 桌面端与移动端共享前端
│       ├── src-tauri/          # Rust Tauri 桥接与 Android 原生 Kotlin 代码
│       └── tests/              # 前端 Node 原生单元测试
├── e2e/                        # Windows VM 与 Android AVD 端到端回归脚本及离线 Mock 代理
│   ├── windows/                # Win11 VM 快照准备与全链路 E2E 测试套件
│   ├── android/                # Android AVD 自动化回归与构建验证脚本
│   └── mock/                   # 离线 B 站 HTTPS Mock 代理与媒体夹具
└── .github/workflows/          # 桌面端 / Android CI 门禁与自动打包发版流水线
```

---

## 常见问题（FAQ）

- **为什么高画质（4K / 1080P60 / 1080P+）会自动降级？**
  按 B 站官方规则，1080P+ / 1080P60 / 4K / HDR / 杜比视界 / 8K 均需要大会员权限；未登录或非大会员账号请求时，服务端不会下发对应流，引擎会自动降级并在队列中提示具体原因。
- **为什么「粘贴 Cookie」登录无法使用 Cookie 自动刷新？**
  Cookie 自动续期依赖 B 站扫码登录时下发的 `refresh_token`，浏览器请求头中不包含该字段。建议优先使用「手机扫码登录」。
- **代理环境或海外节点能正常下载吗？**
  支持。引擎内置 `Range: bytes=0-` 与 4 MiB 有界分块回退，兼容国内镜像节点与境外 Akamai 节点；亦可在「引擎设置」中配置 HTTP / SOCKS 代理并实时生效。

---

## 开源协议与致谢

本项目基于 **Apache License 2.0** 协议开源，详见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)。

- 原版 Java 项目：[nICEnnnnnnnLee/BilibiliDown](https://github.com/nICEnnnnnnnLee/BilibiliDown)（Apache-2.0）
- AV/BV 转换算法：[Colerar/abv](https://github.com/Colerar/abv)（MIT）
- B 站 API 文档：[SocialSisterYi/bilibili-API-collect](https://github.com/SocialSisterYi/bilibili-API-collect)（CC BY-NC 4.0）
- Windows 预编译 FFmpeg：[nICEnnnnnnnLee/FFmpeg-Builds](https://github.com/nICEnnnnnnnLee/FFmpeg-Builds)
