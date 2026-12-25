# BilibiliDown-Rust 全自动双端测试指南（Agent 调用手册）

本手册面向后续维护或接手 `BilibiliDown-Rust` 的所有 AI Agent 与开发者，固化 **Windows 11 实机 VM（Desktop + CLI）** 与 **Android 模拟器（AVD）** 的全自动回归测试流程，目标是在每次代码改动后以单条命令替代人工全量验收。

---

## 1. 一键入口总览

所有测试脚本均位于仓库的 `e2e/` 目录，执行前请切换到仓库根目录（PowerShell 5.1），并提前通过环境变量或命令行参数提供本机 VM / Android SDK 配置：

```powershell
# 示例环境变量（按本机实际安装位置设置，切勿提交到 Git）
$env:E2E_VMX_PATH        = "<path-to-test-vm.vmx>"
$env:E2E_VMWARE_DIR      = "<path-to-vmware-workstation>"
$env:E2E_SHARED_HOST_DIR = "<path-to-vm-shared-folder>"
$env:E2E_GUEST_USER      = "<guest-username>"
$env:E2E_GUEST_PASS      = "<guest-password>"

# Optional overrides for Android (defaults to ANDROID_HOME / ANDROID_SDK_ROOT / JAVA_HOME)
# $env:E2E_ANDROID_SDK   = "<path-to-android-sdk>"
# $env:E2E_JAVA_HOME     = "<path-to-jdk-or-jbr>"
```

```powershell
# 1. 日常小改快检（宿主机 L0：前端单测+构建、cargo fmt/clippy/test，~1-2 分钟）
.\e2e\run-all.ps1 -Target windows -Profile quick

# 2. Windows 端全量替代人工测试（L0 + L1 正式打包 + L2 Win11 VM 安装/CLI/GUI/托盘/便携/卸载）
.\e2e\run-all.ps1 -Target windows -Profile standard

# 3. Windows 端发版前全量验收（在 standard 基础上追加 L3 轻量真网金丝雀 <10 MB）
.\e2e\run-all.ps1 -Target windows -Profile release

# 4. Android 端快速核查（宿主机编译检查 + bili-core 测试 + Gradle JVM 单测，无需启动模拟器）
.\e2e\run-all.ps1 -Target android -Profile quick

# 5. Android 端全量自动化测试（构建 Debug APK + 无头 AVD 模拟器 + androidTest + 安装拉起防崩截图）
.\e2e\run-all.ps1 -Target android -Profile standard

# 6. 双端发版前全量门禁（Windows 全量含金丝雀 + Android 全量含 16KB 对齐/签名校验）
.\e2e\run-all.ps1 -Target all -Profile release
```

### 常用加速参数
- `-SkipL0`：跳过宿主机 L0 静态与 Rust 单元测试（仅在刚跑完 L0 紧接着重跑 VM E2E 时使用）。
- `-SkipBuild`：复用 `target\release\bili.exe`、`target\release\bundle\nsis\*_x64-setup.exe` 或已编译好 JNI `.so` 的 `app-universal-debug.apk`（仅在调试测试脚本本身时使用；**代码有改动时禁止加 `-SkipBuild`**）。
- `-LiveCanary`：在 `standard` 档位下临时开启 L3 真网金丝雀。

---

## 2. 架构与层级说明

### Windows 端（`e2e/windows/run-windows-e2e.ps1`）
| 层级 | 位置 | 覆盖内容 |
| --- | --- | --- |
| **L0** | 宿主机 | `npm test`（`node:test`）、`npm run build`、`cargo fmt --check`、`cargo clippy -D warnings`、`cargo test --workspace` |
| **L1** | 宿主机 | Release 编译 `bili.exe` + NSIS 正式安装包（含内置 `ffmpeg.exe`） |
| **L2** | Win11 VM（快照 `auto-test-gui`） | 本地零侵入 HTTPS Mock 代理（利用 `AppConfig.proxyUrl` + `allowInsecureTls`）驱动真实安装产物：<br>• NSIS `/S` 静默安装、损坏 `bili-rust.json` 自愈 `.corrupt.*` 备份、便携模式 `portable`、静默卸载<br>• `bili.exe` 全子命令（`convert-id` / `xml2-ass` / `status` / `login --cookie` / `logout` / `parse --json` / `download` 全流+仅视频+仅音频+弹幕/字幕/封面 / 去重跳过与删文件重下 / `batch` / `history`）<br>• 正式版 `BilibiliDown Rust.exe` 通过 **WebView2 CDP + Playwright** 覆盖全部 5 个视图 + 登录弹窗（主题切换、二维码 SVG、Cookie 鉴权、画质权限告警、下载队列暂停/继续/强杀重启恢复 `queue.json`/取消清理、历史检索、批量规则、设置项 FFmpeg/命名预览/非法代理拒绝/Webhook 成功与业务码报错）+ 全程零 `console.error`/`pageerror` 守卫<br>• Win32 原生窗口测试：`closeToTray` 隐藏保活与正常关闭退出<br>• 所有产出 `.mp4`/`.m4a` 均经内置 `ffmpeg.exe` 验证音视频流数量与容器无错误，且无 `.part`/`.seg*`/`.concat*`/`.bili-work`/`.bili-*.tmp*` 残留 |
| **L3** | Win11 VM（直连真实 B 站） | 轻量金丝雀：关闭代理在线解析并下载公开视频 P1 360P + 弹幕 + 封面（`< 10 MB` 流量），校验真网 WBI/CDN/混流兼容性 |

### Android 端（`e2e/android/run-android-e2e.ps1`）
| 层级 | 位置 | 覆盖内容 |
| --- | --- | --- |
| **L0** | 宿主机 | 前端单测与构建、`cargo check -p bili-desktop --target x86_64-linux-android`、`bili-core` client 单测、Gradle JVM 单测（`:app:testUniversalDebugUnitTest`） |
| **L1** | 宿主机 | `npm run tauri -- android build --debug --apk --ci --target x86_64 aarch64` 构建 Universal Debug APK（并自动生成 `tauri.settings.gradle` 与 `jniLibs/*.so`） |
| **L2** | 无头 AVD（自动探测） | 自动拉起无头模拟器（严格锁定 `emulator-*`，绝不操作真机）→ 运行 `:app:connectedUniversalDebugAndroidTest`（`-x rustBuild*Debug` 复用已编译 `.so`，覆盖 `SessionVaultTest` / `MediaBridgeTest` / `DownloadNotificationTest`）→ 全新安装并冷启动 `com.bilibilidown.rust/.MainActivity` → 断言进程存活且 `logcat` 零 `FATAL EXCEPTION` → 截取主界面 → 自动关闭模拟器 |
| **Release 额外校验** | 宿主机 | `zipalign -c -P 16 -v 4`（16 KB 页对齐校验）与 `apksigner verify` 签名校验 |

### 典型回归耗时参考
- **Windows L0（`quick`）**：约 `1–2 min`
- **Windows L2 + L3（Win11 VM `auto-test-gui`）**：约 `2 min`（含冷启、收尾关机与共享目录清理）
- **Android 全量（`release`）**：增量构建回归约 `2 min`

---

## 3. Agent 调用规范与环境红线

1. **执行环境须知**：
   - 前端单测/构建、`cargo fmt`、`cargo clippy`、`cargo build --release` 可在常规环境中执行（脚本内置 `Initialize-MsvcEnv`，自动通过 `vswhere.exe` 或常见路径查找 VS `vcvars64.bat`，并自动设置 `NO_PROXY=localhost,127.0.0.1,::1`）。
   - 以下操作在受限沙箱中可能被阻断，需按需提权执行：
     - `cargo test --workspace`（`bili-core` 无覆盖原子提交使用 NTFS `CreateHardLinkW`）；
     - `tauri build --bundles nsis`（访问本地 Tauri/NSIS 缓存）；
     - VMware CLI（`vmrun.exe` / `vmcli.exe`）与共享目录读写；
     - Android SDK / Gradle / `emulator.exe` / `adb`。
   - **Windows VM 关键技术细节（已固化在脚本中，勿回退）**：
     - 客户机需使用 `LogonType Interactive` + **`-RunLevel Limited`** 一次性计划任务在 Session 1 运行，既绕开 `vmrun -interactive` 在 `nogui` 下的限制，也满足 Edge WebView2 不在提权进程启用 CDP 的安全规则；
     - 启动正式版 `bili-desktop.exe` 时必须同时传入自定义 `WEBVIEW2_USER_DATA_FOLDER` 与 `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9222`（Edge WebView2 136+ 禁止在默认 UserDataFolder 开启 CDP）。
2. **保护 VM 基准快照（红线）**：
   - **严禁删除或覆盖** `clean-base` 和 `clean-with-runtimes`。
   - 自动化测试统一从派生快照 `auto-test-gui` 启动。如需重建该快照（例如升级了宿主机 Node 或 `playwright-core`），请确保已设置 `E2E_*` 环境变量（若缺少 `target\e2e-stage\playwright-core.zip` 且本地存在 `e2e\node_modules\playwright-core` 会自动打包）：
     ```powershell
     .\e2e\windows\prepare-vm-snapshot.ps1 -Force
     ```
3. **串行释放内存与清理临时目录**：
   - Windows VM 与 Android AVD 均占用较高内存，**禁止同时并发运行**（`run-all.ps1` 已强制串行并在 `finally` 中自动优雅关机）。
   - `run-windows-e2e.ps1` 的 `finally` 块保证自动清理共享目录下的 `e2e-run-*` 并关机。
4. **网络与流量控制**：
   - L2 全量测试 100% 离线运行于本地 Mock 代理（强制设置 `NO_PROXY=localhost,127.0.0.1,::1`），消耗 **0 外网流量**；L3 真网金丝雀单次控制在 `< 10 MB`。
5. **严禁触碰真机与泄露凭据**：
   - `run-android-e2e.ps1` 仅匹配并操作 `emulator-*` 序列号，严禁对物理手机执行 `uninstall` / `pm clear`。
   - 严禁在代码、脚本、文档或 Git 提交中写入真实 Cookie、明文密码、本机绝对路径、`target/e2e-reports/` 报告或截图。

---

## 4. 验收报告与失败排查

每次执行均自动归档至 `target/e2e-reports/`（已被 `.gitignore` 忽略）：

- Windows 报告：`target/e2e-reports/windows-<yyyyMMdd-HHmmss>/`
  - `summary.md`：人类与 Agent 一眼可读的 Markdown 结果总表
  - `results.json`：机器可读的逐用例 JSON 结果（含耗时与完整错误堆栈，无 BOM UTF-8）
  - `screenshots/`：核心页面验收截图 + 失败瞬间的 `FAIL_<CASE_ID>.png` + `vm-final-screen.png`
  - `logs/`：`guest-runner.log` 与 `mock-proxy.log`
- Android 报告：`target/e2e-reports/android-<yyyyMMdd-HHmmss>/`
  - `summary.md`、`results.json`（无 BOM UTF-8）、`android-launch.png`、`logcat.txt`

### 前端新增页面/控件的测试约定
- 为桌面端关键交互控件（按钮、输入框、选择器、状态容器、错误/成功提示）统一添加稳定的 `data-testid`，避免文案调整导致 Playwright 断言失效。
- 新增核心功能或修复 Bug 时，请同步在 `e2e/windows/guest-suite.mjs`（或 `crates/bili-core/tests/` / `apps/desktop/tests/`）补充对应回归用例。
