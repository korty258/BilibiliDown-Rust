import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const argv = process.argv.slice(2);
function getArg(flag, fallback = null) {
  const i = argv.indexOf(flag);
  return i >= 0 && argv[i + 1] ? argv[i + 1] : fallback;
}
function hasFlag(flag) {
  return argv.includes(flag);
}

const INSTALLER_EXE = getArg("--installer");
const CLI_EXE = getArg("--cli");
const MOCK_SCRIPT = getArg("--mock-script");
const REPORT_DIR = getArg("--report-dir", "C:\\vm-test\\report");
const PLAYWRIGHT_ENTRY = getArg(
  "--playwright",
  "C:\\vm-tools\\pw\\node_modules\\playwright-core\\index.mjs"
);
const LIVE_CANARY = hasFlag("--live-canary");
const LIVE_CANARY_BV = getArg("--live-bv", "BV1qW4y1a7fU");
const MOCK_PORT = Number(getArg("--mock-port", "18899"));
const CDP_PORT = Number(getArg("--cdp-port", "9222"));

const WORK_ROOT = "C:\\vm-test\\work";
const SHOTS_DIR = path.join(REPORT_DIR, "screenshots");
const LOGS_DIR = path.join(REPORT_DIR, "logs");
fs.mkdirSync(WORK_ROOT, { recursive: true });
fs.mkdirSync(SHOTS_DIR, { recursive: true });
fs.mkdirSync(LOGS_DIR, { recursive: true });

const results = [];
let activePage = null;

function log(msg) {
  const line = `[${new Date().toISOString()}] ${msg}`;
  console.log(line);
  fs.appendFileSync(path.join(LOGS_DIR, "guest-runner.log"), line + "\n", "utf8");
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

function runCmd(file, args = [], opts = {}) {
  const res = spawnSync(file, args, {
    encoding: "utf8",
    windowsHide: true,
    timeout: opts.timeout ?? 120_000,
    env: opts.env ?? process.env,
    cwd: opts.cwd,
  });
  return {
    status: res.status ?? -1,
    stdout: res.stdout || "",
    stderr: res.stderr || "",
    error: res.error,
  };
}

function runPs(script, timeout = 60_000) {
  const tmpFile = path.join(WORK_ROOT, `_ps_${Date.now()}_${Math.random().toString(16).slice(2)}.ps1`);
  fs.writeFileSync(tmpFile, "\uFEFF" + script, "utf8");
  try {
    return runCmd(
      "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
      ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", tmpFile],
      { timeout }
    );
  } finally {
    try { fs.unlinkSync(tmpFile); } catch {}
  }
}

function killDesktopApp() {
  runCmd("taskkill.exe", ["/F", "/IM", "bili-desktop.exe", "/T"], { timeout: 15_000 });
  runCmd("taskkill.exe", ["/F", "/IM", "BilibiliDown Rust.exe", "/T"], { timeout: 15_000 });
}

async function waitFor(fn, { timeoutMs = 30_000, intervalMs = 300, label = "condition" } = {}) {
  const deadline = Date.now() + timeoutMs;
  let lastErr = null;
  while (Date.now() < deadline) {
    try {
      const val = await fn();
      if (val) return val;
    } catch (e) {
      lastErr = e;
    }
    await sleep(intervalMs);
  }
  throw new Error(`Timed out waiting for ${label}${lastErr ? `: ${lastErr.message}` : ""}`);
}

async function runCase(id, category, name, fn) {
  const start = Date.now();
  log(`>>> RUN [${id}] ${name}`);
  try {
    const details = (await fn()) || "";
    const durationMs = Date.now() - start;
    results.push({ id, category, name, status: "PASS", durationMs, details });
    log(`<<< PASS [${id}] (${durationMs}ms) ${details}`);
  } catch (err) {
    const durationMs = Date.now() - start;
    const message = err && err.stack ? err.stack : String(err);
    results.push({ id, category, name, status: "FAIL", durationMs, error: message });
    log(`<<< FAIL [${id}] (${durationMs}ms): ${err?.message || err}`);
    if (activePage) {
      try {
        await activePage.screenshot({
          path: path.join(SHOTS_DIR, `FAIL_${id}.png`),
          fullPage: true,
        });
      } catch {}
    }
  }
}

function findFilesRecursive(dir, predicate) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...findFilesRecursive(full, predicate));
    } else if (!predicate || predicate(full, entry.name)) {
      out.push(full);
    }
  }
  return out;
}

function findWorkDirResidues(workDir) {
  const out = [];
  if (!fs.existsSync(workDir)) return out;
  for (const entry of fs.readdirSync(workDir, { withFileTypes: true })) {
    const full = path.join(workDir, entry.name);
    if (entry.isDirectory() && entry.name === "v1") {
      for (const reqEntry of fs.readdirSync(full, { withFileTypes: true })) {
        const reqPath = path.join(full, reqEntry.name);
        if (reqEntry.isDirectory() && /^[0-9a-f]{64}$/i.test(reqEntry.name)) {
          // By design (WorkspaceLease cross-process lock invariant), `<request_digest>/owner.lock`
          // is a 0-byte lock file that is never unlinked on task completion/cancel;
          // any leftover `<workspace_uuid>` dir, `.pending_cleanup`, `.part`, or non-empty file is a residue.
          for (const item of fs.readdirSync(reqPath, { withFileTypes: true })) {
            const itemPath = path.join(reqPath, item.name);
            if (!item.isDirectory() && item.name === "owner.lock" && fs.statSync(itemPath).size === 0) {
              continue;
            }
            out.push(itemPath);
          }
        } else {
          out.push(reqPath);
        }
      }
    } else {
      out.push(full);
    }
  }
  return out;
}

function findTempResidues(dir) {
  const out = [];
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      if (entry.name === ".bili-work") {
        out.push(...findWorkDirResidues(full));
      } else if (/^\.bili-.*\.tmp/i.test(entry.name)) {
        out.push(full);
      } else {
        out.push(...findTempResidues(full));
      }
    } else if (/\.part$|\.seg\d+\.part$|\.concat-.*\.txt$|\.resume\.json$|^\.bili-.*\.tmp/i.test(entry.name)) {
      out.push(full);
    }
  }
  return out;
}

function assertNoTempResidue(dir) {
  const bad = findTempResidues(dir);
  assert.equal(bad.length, 0, `Found leftover temp files/dirs in ${dir}: ${bad.join(", ")}`);
}

function verifyMediaWithFfmpeg(ffmpegExe, filePath, { expectVideo, expectAudio }) {
  assert.ok(fs.existsSync(filePath), `Expected media file does not exist: ${filePath}`);
  const stat = fs.statSync(filePath);
  assert.ok(stat.size > 512, `Media file too small (${stat.size} bytes): ${filePath}`);

  // Probe stream info via ffmpeg -i
  const probe = runCmd(ffmpegExe, ["-hide_banner", "-i", filePath]);
  const info = probe.stderr + "\n" + probe.stdout;
  const hasVideo = /Stream #\d+:\d+.*Video:/i.test(info);
  const hasAudio = /Stream #\d+:\d+.*Audio:/i.test(info);
  assert.equal(hasVideo, expectVideo, `Video stream mismatch for ${filePath} (expected=${expectVideo}, got=${hasVideo}). Output:\n${info}`);
  assert.equal(hasAudio, expectAudio, `Audio stream mismatch for ${filePath} (expected=${expectAudio}, got=${hasAudio}). Output:\n${info}`);

  // Remux check with -v error to verify container/packet integrity
  const checkOut = path.join(WORK_ROOT, `_verify_${Date.now()}_${Math.random().toString(16).slice(2)}.mp4`);
  try {
    const check = runCmd(ffmpegExe, ["-v", "error", "-y", "-i", filePath, "-c", "copy", "-f", "mp4", checkOut]);
    assert.equal(check.status, 0, `FFmpeg container check failed for ${filePath}: ${check.stderr}`);
    assert.equal(check.stderr.trim(), "", `FFmpeg reported errors for ${filePath}: ${check.stderr}`);
  } finally {
    try { fs.unlinkSync(checkOut); } catch {}
  }
}

function verifyAssFile(assPath) {
  assert.ok(fs.existsSync(assPath), `ASS file missing: ${assPath}`);
  const text = fs.readFileSync(assPath, "utf8");
  assert.match(text, /\[Script Info\]/, "ASS missing [Script Info]");
  assert.match(text, /\[Events\]/, "ASS missing [Events]");
  assert.match(text, /Dialogue:/, "ASS missing Dialogue lines");
}

function verifySrtFile(srtPath) {
  assert.ok(fs.existsSync(srtPath), `SRT file missing: ${srtPath}`);
  const text = fs.readFileSync(srtPath, "utf8");
  assert.match(text, /\d{2}:\d{2}:\d{2},\d{3}\s*-->\s*\d{2}:\d{2}:\d{2},\d{3}/, "SRT missing valid timestamp");
}

function verifyJpegFile(jpgPath) {
  assert.ok(fs.existsSync(jpgPath), `JPEG file missing: ${jpgPath}`);
  const buf = fs.readFileSync(jpgPath);
  assert.ok(buf.length > 32 && buf[0] === 0xff && buf[1] === 0xd8, `Invalid JPEG header: ${jpgPath}`);
}

async function mockControl(payload) {
  const res = await fetch(`http://127.0.0.1:${MOCK_PORT}/__mock/control`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  assert.equal(res.status, 200);
  return res.json();
}

async function mockStats() {
  const res = await fetch(`http://127.0.0.1:${MOCK_PORT}/__mock/stats`);
  assert.equal(res.status, 200);
  return res.json();
}

function writeConfig(configDir, savePath, ffmpegPath, extra = {}) {
  fs.mkdirSync(configDir, { recursive: true });
  fs.mkdirSync(savePath, { recursive: true });
  const cfg = {
    savePath,
    ffmpegPath,
    downloadFormat: "dash",
    downloadMode: "all",
    defaultQn: 80,
    maxConcurrentDownloads: 2,
    maxFailRetry: 2,
    multiThreadCount: 2,
    multiThreadMinFileSizeMb: 5,
    nameFormat: "(:listName listName/)avTitle-pAv2-(:clipTitle clipTitle-)qn",
    clipTitleAllowNull: true,
    ctimeFormat: "%y%m%d",
    favTimeFormat: "%y%m%d",
    autoNumberWhenExists: true,
    useRepo: true,
    saveToRepo: true,
    repoDefinitionStrictMode: false,
    videoCodecPriority: [7, 12, 13],
    audioQualityPriority: [30280, 30232, 30216, -1, 30251, 30250],
    suffixForAudioOnly: ".m4a",
    ccLang: "zh-CN",
    pageSize: 10,
    userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:128.0) Gecko/20100101 Firefox/128.0",
    proxyUrl: `http://127.0.0.1:${MOCK_PORT}`,
    allowInsecureTls: true,
    thumbUpAfterDownload: false,
    minimizeToTray: true,
    closeToTray: false,
    pushEnabled: false,
    pushWebhookUrl: null,
    autoRefreshCookieOnStartup: false,
    theme: "system",
    configDir,
    ...extra,
  };
  fs.writeFileSync(path.join(configDir, "bili-rust.json"), JSON.stringify(cfg, null, 2), "utf8");
}

function locateInstalledApp() {
  const candidates = [
    path.join(process.env.LOCALAPPDATA || "", "BilibiliDown Rust"),
    path.join(process.env.LOCALAPPDATA || "", "Programs", "BilibiliDown Rust"),
    path.join(process.env.ProgramFiles || "C:\\Program Files", "BilibiliDown Rust"),
  ];
  const exeNames = ["bili-desktop.exe", "BilibiliDown Rust.exe"];
  for (const dir of candidates) {
    for (const exeName of exeNames) {
      const exe = path.join(dir, exeName);
      if (fs.existsSync(exe)) {
        return {
          installDir: dir,
          appExe: exe,
          procName: path.basename(exeName, ".exe"),
          ffmpegExe: path.join(dir, "resources", "ffmpeg.exe"),
          uninstallerExe: path.join(dir, "uninstall.exe"),
        };
      }
    }
  }
  return null;
}

async function launchGuiAndConnect(chromium, appExe, extraEnv = {}) {
  killDesktopApp();
  await sleep(500);

  const wv2ProfileDir = path.join(WORK_ROOT, `wv2-udf-${Date.now()}-${Math.random().toString(16).slice(2)}`);
  fs.mkdirSync(wv2ProfileDir, { recursive: true });

  const env = {
    ...process.env,
    WEBVIEW2_USER_DATA_FOLDER: wv2ProfileDir,
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${CDP_PORT}`,
    ...extraEnv,
  };

  const guiLogPath = path.join(LOGS_DIR, `gui-spawn-${Date.now()}.log`);
  const guiLogFd = fs.openSync(guiLogPath, "w");
  const child = spawn(appExe, [], {
    cwd: path.dirname(appExe),
    env,
    detached: false,
    stdio: ["ignore", guiLogFd, guiLogFd],
  });
  log(`Spawned ${appExe} (pid=${child.pid}) with UDF=${wv2ProfileDir} CDP=${CDP_PORT}`);

  // Wait for CDP endpoint to open
  try {
    await waitFor(
      async () => {
        const res = await fetch(`http://127.0.0.1:${CDP_PORT}/json/version`);
        return res.ok;
      },
      { timeoutMs: 30_000, intervalMs: 500, label: `WebView2 CDP on port ${CDP_PORT}` }
    );
  } catch (err) {
    const psDiag = runCmd("tasklist.exe", ["/FI", `IMAGENAME eq ${path.basename(appExe)}`]);
    log(`CDP wait failed. child.exitCode=${child.exitCode} tasklist=${psDiag.stdout.trim()}`);
    throw err;
  } finally {
    try { fs.closeSync(guiLogFd); } catch {}
  }

  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${CDP_PORT}`);
  const page = await waitFor(
    () => {
      for (const ctx of browser.contexts()) {
        for (const p of ctx.pages()) {
          if (p.url() && !p.url().startsWith("devtools://")) return p;
        }
      }
      return null;
    },
    { timeoutMs: 20_000, intervalMs: 300, label: "Tauri main WebView page" }
  );

  await page.waitForSelector('[data-testid="nav-parse"]', { timeout: 20_000 });
  activePage = page;
  return { child, browser, page };
}

async function main() {
  log("Starting BilibiliDown Windows E2E Guest Suite...");
  assert.ok(INSTALLER_EXE && fs.existsSync(INSTALLER_EXE), `Missing --installer: ${INSTALLER_EXE}`);
  assert.ok(CLI_EXE && fs.existsSync(CLI_EXE), `Missing --cli: ${CLI_EXE}`);
  assert.ok(MOCK_SCRIPT && fs.existsSync(MOCK_SCRIPT), `Missing --mock-script: ${MOCK_SCRIPT}`);

  // Start offline Mock Bilibili HTTPS Proxy
  const mockLog = fs.openSync(path.join(LOGS_DIR, "mock-proxy.log"), "w");
  const mockProc = spawn(process.execPath, [MOCK_SCRIPT, "--port", String(MOCK_PORT)], {
    stdio: ["ignore", mockLog, mockLog],
    windowsHide: true,
  });

  let installed = null;
  let savedFfmpegForLive = null;
  let guiBrowser = null;
  const consoleErrors = [];
  const pageErrors = [];
  const guardedPages = new WeakSet();

  function attachErrorGuards(page) {
    if (!page || guardedPages.has(page)) return;
    guardedPages.add(page);
    page.on("console", (msg) => {
      if (msg.type() === "error") {
        consoleErrors.push(msg.text());
      }
    });
    page.on("pageerror", (err) => {
      pageErrors.push(String(err));
    });
  }

  try {
    await waitFor(
      async () => {
        const res = await fetch(`http://127.0.0.1:${MOCK_PORT}/__mock/health`);
        return res.ok;
      },
      { timeoutMs: 15_000, intervalMs: 250, label: "Mock Bilibili HTTPS Proxy" }
    );
    log(`Mock proxy ready on 127.0.0.1:${MOCK_PORT}`);

    // =========================================================================
    // PHASE A: NSIS Silent Install & Corrupt Config Self-Healing
    // =========================================================================
    await runCase("WIN-INST-01", "install", "NSIS 静默安装与内置 FFmpeg/快捷方式校验", async () => {
      const inst = runCmd(INSTALLER_EXE, ["/S"], { timeout: 120_000 });
      assert.equal(inst.status, 0, `NSIS silent install failed: exit=${inst.status} ${inst.stderr}`);

      installed = await waitFor(() => locateInstalledApp(), {
        timeoutMs: 15_000,
        intervalMs: 500,
        label: "installed BilibiliDown Rust.exe",
      });
      assert.ok(fs.existsSync(installed.ffmpegExe), `Bundled ffmpeg.exe missing: ${installed.ffmpegExe}`);
      assert.ok(fs.existsSync(installed.uninstallerExe), `uninstall.exe missing: ${installed.uninstallerExe}`);

      const ffVer = runCmd(installed.ffmpegExe, ["-version"]);
      assert.equal(ffVer.status, 0, `Bundled ffmpeg failed: ${ffVer.stderr}`);
      assert.match(ffVer.stdout, /ffmpeg version/i);

      if (LIVE_CANARY) {
        const liveToolsDir = path.join(WORK_ROOT, "live-tools");
        fs.mkdirSync(liveToolsDir, { recursive: true });
        savedFfmpegForLive = path.join(liveToolsDir, "ffmpeg.exe");
        fs.copyFileSync(installed.ffmpegExe, savedFfmpegForLive);
      }

      return `installDir=${installed.installDir}`;
    });

    if (!installed) {
      throw new Error("Installation failed; cannot proceed with downstream tests.");
    }

    await runCase("WIN-CFG-01", "config", "损坏 bili-rust.json 启动自愈与 .corrupt 备份校验", async () => {
      const corruptDir = path.join(WORK_ROOT, "cfg-corrupt");
      fs.mkdirSync(corruptDir, { recursive: true });
      fs.writeFileSync(path.join(corruptDir, "bili-rust.json"), "{ invalid json !!!", "utf8");

      const st = runCmd(CLI_EXE, ["--config-dir", corruptDir, "status"]);
      assert.equal(st.status, 0, `CLI crashed on corrupt config: ${st.stderr}`);
      const backups = fs.readdirSync(corruptDir).filter((f) => f.includes(".corrupt."));
      assert.ok(backups.length >= 1, `Expected .corrupt.* backup file in ${corruptDir}`);
      return `backup=${backups[0]}`;
    });

    // =========================================================================
    // PHASE B: bili.exe CLI Black-Box Full Subcommand Suite (Offline Mock)
    // =========================================================================
    const cliCfgDir = path.join(WORK_ROOT, "cli-cfg");
    const cliSaveDir = path.join(WORK_ROOT, "cli-downloads");
    writeConfig(cliCfgDir, cliSaveDir, installed.ffmpegExe);

    await runCase("WIN-CLI-01", "cli", "CLI convert-id 与 xml2-ass 离线转换校验", async () => {
      const c1 = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "convert-id", "BV1Yx411w777"]);
      assert.equal(c1.status, 0, `convert-id BV failed: ${c1.stderr}`);
      const avMatch = /av(\d+)/i.exec(c1.stdout);
      assert.ok(avMatch, `convert-id output missing av number: ${c1.stdout}`);

      const c2 = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "convert-id", `av${avMatch[1]}`]);
      assert.equal(c2.status, 0, `convert-id AV failed: ${c2.stderr}`);
      assert.match(c2.stdout, /BV1Yx411w777/);

      const xmlIn = path.join(WORK_ROOT, "sample_dm.xml");
      const assOut = path.join(WORK_ROOT, "sample_dm.ass");
      fs.writeFileSync(
        xmlIn,
        '<?xml version="1.0" encoding="UTF-8"?><i><d p="1.0,1,25,16777215,1735000000,0,abc,1,10">CLI弹幕测试</d></i>',
        "utf8"
      );
      const x = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "xml2-ass", xmlIn, assOut]);
      assert.equal(x.status, 0, `xml2-ass failed: ${x.stderr}`);
      verifyAssFile(assOut);
      return `av${avMatch[1]} <-> BV1Yx411w777`;
    });

    await runCase("WIN-CLI-02", "cli", "CLI status / Cookie 登录校验 / logout 全链路", async () => {
      const st0 = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "status"]);
      assert.equal(st0.status, 0, st0.stderr);
      assert.match(st0.stdout, /FFmpeg/i);

      const loginBad = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "login", "--cookie", "SESSDATA=bad_token"]);
      assert.notEqual(loginBad.status, 0, "Invalid cookie must exit non-zero");
      assert.match(
        `${loginBad.stdout}\n${loginBad.stderr}`,
        /未能验证|检查 SESSDATA/,
        `Unexpected invalid cookie output:\n${loginBad.stdout}\n${loginBad.stderr}`
      );
      const stBad = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "status"]);
      assert.doesNotMatch(stBad.stdout, /E2E测试用户/);

      const loginOk = runCmd(CLI_EXE, [
        "--config-dir",
        cliCfgDir,
        "login",
        "--cookie",
        "SESSDATA=valid_e2e_sess; bili_jct=mock_csrf; DedeUserID=10086",
      ]);
      assert.equal(loginOk.status, 0, loginOk.stderr);
      assert.match(loginOk.stdout, /E2E测试用户/);

      const stOk = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "status"]);
      assert.match(stOk.stdout, /E2E测试用户/);

      const lo = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "logout"]);
      assert.equal(lo.status, 0, lo.stderr);
      const stAfter = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "status"]);
      assert.doesNotMatch(stAfter.stdout, /E2E测试用户/);
      return "cookie login + status + logout verified";
    });

    await runCase("WIN-CLI-03", "cli", "CLI parse --json 多P解析与字段校验", async () => {
      const p = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "parse", "BV1E2E000001", "--json"]);
      assert.equal(p.status, 0, `parse failed: ${p.stderr}`);
      const parsed = JSON.parse(p.stdout);
      assert.equal(parsed.videoId, "BV1E2E000001");
      assert.equal(parsed.clips.length, 2);
      assert.equal(parsed.clips[0].cid, 100001);
      assert.equal(parsed.clips[1].cid, 100002);
      return `clips=${parsed.clips.length}`;
    });

    await runCase("WIN-CLI-04", "cli", "CLI download 全流混流 + 弹幕/字幕/封面 + FFmpeg 硬校验", async () => {
      const dl = runCmd(CLI_EXE, [
        "--config-dir",
        cliCfgDir,
        "download",
        "BV1E2E000001",
        "-q",
        "64",
        "--clips",
        "1",
        "--format",
        "dash",
        "--mode",
        "all",
        "--danmaku",
        "--subtitle",
        "--cover",
      ]);
      assert.equal(dl.status, 0, `CLI download failed:\n${dl.stdout}\n${dl.stderr}`);

      const mp4s = findFilesRecursive(cliSaveDir, (_f, n) => n.endsWith(".mp4"));
      const asses = findFilesRecursive(cliSaveDir, (_f, n) => n.endsWith(".ass"));
      const srts = findFilesRecursive(cliSaveDir, (_f, n) => n.endsWith(".srt"));
      const jpgs = findFilesRecursive(cliSaveDir, (_f, n) => n.endsWith(".jpg"));

      assert.equal(mp4s.length, 1, `Expected 1 mp4, got ${mp4s.length}`);
      assert.equal(asses.length, 1, `Expected 1 ass, got ${asses.length}`);
      assert.equal(srts.length, 1, `Expected 1 srt, got ${srts.length}`);
      assert.equal(jpgs.length, 1, `Expected 1 jpg, got ${jpgs.length}`);

      verifyMediaWithFfmpeg(installed.ffmpegExe, mp4s[0], { expectVideo: true, expectAudio: true });
      verifyAssFile(asses[0]);
      verifySrtFile(srts[0]);
      verifyJpegFile(jpgs[0]);
      assertNoTempResidue(cliSaveDir);
      return path.basename(mp4s[0]);
    });

    await runCase("WIN-CLI-05", "cli", "CLI 仅视频 / 仅音频分离流模式 + history 搜索校验", async () => {
      const dlVid = runCmd(CLI_EXE, [
        "--config-dir",
        cliCfgDir,
        "download",
        "BV1E2E000001",
        "-q",
        "64",
        "--clips",
        "2",
        "--mode",
        "video",
      ]);
      assert.equal(dlVid.status, 0, `video-only failed: ${dlVid.stderr}`);

      const dlAud = runCmd(CLI_EXE, [
        "--config-dir",
        cliCfgDir,
        "download",
        "BV1E2E000001",
        "-q",
        "64",
        "--clips",
        "2",
        "--mode",
        "audio",
      ]);
      assert.equal(dlAud.status, 0, `audio-only failed: ${dlAud.stderr}`);

      const p2Mp4 = findFilesRecursive(cliSaveDir, (_f, n) => n.includes("02") && n.endsWith(".mp4"));
      const p2M4a = findFilesRecursive(cliSaveDir, (_f, n) => n.includes("02") && n.endsWith(".m4a"));
      assert.equal(p2Mp4.length, 1, `Expected 1 P2 video-only mp4, got ${p2Mp4.length}`);
      assert.equal(p2M4a.length, 1, `Expected 1 P2 audio-only m4a, got ${p2M4a.length}`);

      verifyMediaWithFfmpeg(installed.ffmpegExe, p2Mp4[0], { expectVideo: true, expectAudio: false });
      verifyMediaWithFfmpeg(installed.ffmpegExe, p2M4a[0], { expectVideo: false, expectAudio: true });

      const hist = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "history", "-k", "E2E"]);
      assert.equal(hist.status, 0, hist.stderr);
      assert.match(hist.stdout, /BV1E2E000001/);
      assertNoTempResidue(cliSaveDir);
      return "video-only mp4 + audio-only m4a + history verified";
    });

    await runCase("WIN-CLI-06", "cli", "CLI 去重跳过 + 删除本地文件后自动允许重下", async () => {
      const p1Mp4 = findFilesRecursive(cliSaveDir, (_f, n) => n.includes("01") && n.endsWith(".mp4"))[0];
      assert.ok(p1Mp4, "P1 mp4 must exist before dedup test");
      const mtimeBefore = fs.statSync(p1Mp4).mtimeMs;

      // Second run should skip without rewriting
      const skipRun = runCmd(CLI_EXE, [
        "--config-dir",
        cliCfgDir,
        "download",
        "BV1E2E000001",
        "-q",
        "64",
        "--clips",
        "1",
        "--mode",
        "all",
      ]);
      assert.equal(skipRun.status, 0, skipRun.stderr);
      assert.equal(fs.statSync(p1Mp4).mtimeMs, mtimeBefore, "Dedup did not skip existing file");

      // Delete local file and re-download -> must recreate
      fs.unlinkSync(p1Mp4);
      const redl = runCmd(CLI_EXE, [
        "--config-dir",
        cliCfgDir,
        "download",
        "BV1E2E000001",
        "-q",
        "64",
        "--clips",
        "1",
        "--mode",
        "all",
      ]);
      assert.equal(redl.status, 0, redl.stderr);
      assert.ok(fs.existsSync(p1Mp4), "File was not re-downloaded after deletion");
      verifyMediaWithFfmpeg(installed.ffmpegExe, p1Mp4, { expectVideo: true, expectAudio: true });
      return "dedup skip & post-delete redownload verified";
    });

    await runCase("WIN-CLI-07", "cli", "CLI batch 批量规则正则过滤执行校验", async () => {
      const batchFile = path.join(WORK_ROOT, "cli-batch.config");
      fs.writeFileSync(
        batchFile,
        [
          "[url:https://space.bilibili.com/5201314/video]",
          "start.page = 1",
          "max.pages = 1",
          "qn = 64",
          "download.condition = avTitle:.*教程.*",
        ].join("\n"),
        "utf8"
      );

      const b = runCmd(CLI_EXE, ["--config-dir", cliCfgDir, "batch", batchFile, "-q", "64", "--mode", "all"]);
      assert.equal(b.status, 0, `CLI batch failed:\n${b.stdout}\n${b.stderr}`);

      const tutorialFiles = findFilesRecursive(cliSaveDir, (_f, n) => n.includes("教程") && n.endsWith(".mp4"));
      assert.equal(tutorialFiles.length, 1, `Expected 1 tutorial mp4 from batch, got ${tutorialFiles.length}`);
      verifyMediaWithFfmpeg(installed.ffmpegExe, tutorialFiles[0], { expectVideo: true, expectAudio: true });
      assertNoTempResidue(cliSaveDir);
      return path.basename(tutorialFiles[0]);
    });

    // =========================================================================
    // PHASE C: Installed Desktop GUI Full E2E via WebView2 CDP + Playwright
    // =========================================================================
    const { chromium } = await import(pathToFileURL(PLAYWRIGHT_ENTRY).href);
    const appDataCfgDir = path.join(process.env.APPDATA || "", "com.bilibilidown.rust");
    const guiSaveDir = path.join(WORK_ROOT, "gui-downloads");
    fs.rmSync(appDataCfgDir, { recursive: true, force: true });
    fs.rmSync(guiSaveDir, { recursive: true, force: true });
    writeConfig(appDataCfgDir, guiSaveDir, installed.ffmpegExe, {
      closeToTray: true,
      minimizeToTray: true,
    });

    let session = null;

    await runCase("WIN-GUI-01", "gui", "桌面端启动、主题切换与零报错守卫初始化", async () => {
      session = await launchGuiAndConnect(chromium, installed.appExe);
      guiBrowser = session.browser;
      const { page } = session;
      attachErrorGuards(page);

      // Cycle theme: system -> light -> dark -> system
      await page.getByTestId("theme-toggle-btn").click();
      await waitFor(async () => (await page.evaluate(() => document.documentElement.dataset.theme)) === "light", {
        label: "light theme",
      });
      await page.getByTestId("theme-toggle-btn").click();
      await waitFor(async () => (await page.evaluate(() => document.documentElement.dataset.theme)) === "dark", {
        label: "dark theme",
      });
      await page.screenshot({ path: path.join(SHOTS_DIR, "01-gui-dark-home.png") });
      await page.getByTestId("theme-toggle-btn").click();
      await sleep(300);
      await page.screenshot({ path: path.join(SHOTS_DIR, "01-gui-home.png") });
      return "theme cycle & bootstrap OK";
    });

    await runCase("WIN-GUI-02", "gui", "登录弹窗：二维码渲染、无效 Cookie 拦截、有效登录与退出", async () => {
      const { page } = session;
      await page.getByTestId("open-login-btn").click();
      await page.getByTestId("login-modal").waitFor({ state: "visible" });

      // QR SVG data URI rendered
      const qrSrc = await page.getByTestId("login-qr-img").getAttribute("src");
      assert.ok(qrSrc && qrSrc.startsWith("data:image/svg+xml"), `Invalid QR src: ${qrSrc}`);
      await page.screenshot({ path: path.join(SHOTS_DIR, "02-gui-login-qr.png") });

      // Switch to Cookie tab -> test missing SESSDATA -> test bad SESSDATA -> test valid SESSDATA
      await page.getByTestId("login-tab-cookie").click();
      await page.getByTestId("login-cookie-input").fill("foo=bar");
      await page.getByTestId("login-cookie-submit-btn").click();
      await page.getByTestId("login-error").waitFor({ state: "visible" });

      await page.getByTestId("login-cookie-input").fill("SESSDATA=invalid_token");
      await page.getByTestId("login-cookie-submit-btn").click();
      await waitFor(async () => {
        const txt = await page.getByTestId("login-error").textContent();
        return txt && txt.includes("未能通过");
      }, { label: "invalid cookie error" });

      await page
        .getByTestId("login-cookie-input")
        .fill("SESSDATA=valid_e2e_sess; bili_jct=mock_csrf; DedeUserID=10086");
      await page.getByTestId("login-cookie-submit-btn").click();
      await page.getByTestId("login-modal").waitFor({ state: "hidden", timeout: 10_000 });

      const userName = await page.getByTestId("user-name").textContent();
      const userMeta = await page.getByTestId("user-meta").textContent();
      assert.equal(userName?.trim(), "E2E测试用户");
      assert.match(userMeta || "", /年度大会员/);
      await page.screenshot({ path: path.join(SHOTS_DIR, "02-gui-logged-in.png") });

      // Logout back to guest so next test verifies VIP warning for guest
      await page.getByTestId("logout-btn").click();
      await page.getByTestId("open-login-btn").waitFor({ state: "visible" });
      return "QR SVG + invalid/valid cookie + logout OK";
    });

    await runCase("WIN-GUI-03", "gui", "解析页 + 队列页：画质权限告警、全流+弹幕/封面下载与 FFmpeg 校验", async () => {
      const { page } = session;
      await page.getByTestId("nav-parse").click();
      await page.getByTestId("parse-input").fill("BV1E2E000001");
      await page.getByTestId("parse-submit-btn").click();
      await page.getByTestId("parse-result-card").waitFor({ state: "visible", timeout: 15_000 });

      // Verify guest selecting VIP 112 triggers warning banner
      await page.getByTestId("parse-qn-select").selectOption("112");
      const warnTxt = await page.getByTestId("parse-quality-warning").textContent();
      assert.match(warnTxt || "", /大会员/);

      // Switch to 64, attach danmaku + cover, download P1 only
      await page.getByTestId("parse-qn-select").selectOption("64");
      await page.getByTestId("parse-mode-select").selectOption("all");
      await page.getByTestId("parse-opt-danmaku").check();
      await page.getByTestId("parse-opt-cover").check();
      await page.screenshot({ path: path.join(SHOTS_DIR, "03-gui-parse.png") });

      await page.getByTestId("parse-clip-download-100001").click();

      // Auto-navigates to QueueView -> wait for completed
      await waitFor(
        async () => {
          const item = page.getByTestId("queue-task-item").first();
          if ((await item.count()) === 0) return false;
          const st = await item.getAttribute("data-task-status");
          if (st === "failed") {
            throw new Error(`GUI download task failed: ${await item.textContent()}`);
          }
          return st === "completed";
        },
        { timeoutMs: 30_000, intervalMs: 400, label: "GUI download task completion" }
      );
      await page.screenshot({ path: path.join(SHOTS_DIR, "04-gui-queue-completed.png") });

      const mp4s = findFilesRecursive(guiSaveDir, (_f, n) => n.endsWith(".mp4"));
      const asses = findFilesRecursive(guiSaveDir, (_f, n) => n.endsWith(".ass"));
      const jpgs = findFilesRecursive(guiSaveDir, (_f, n) => n.endsWith(".jpg"));
      assert.equal(mp4s.length, 1, `Expected 1 GUI mp4, got ${mp4s.length}`);
      assert.equal(asses.length, 1, `Expected 1 GUI ass, got ${asses.length}`);
      assert.equal(jpgs.length, 1, `Expected 1 GUI jpg, got ${jpgs.length}`);
      verifyMediaWithFfmpeg(installed.ffmpegExe, mp4s[0], { expectVideo: true, expectAudio: true });
      verifyAssFile(asses[0]);
      verifyJpegFile(jpgs[0]);
      assertNoTempResidue(guiSaveDir);
      return path.basename(mp4s[0]);
    });

    await runCase("WIN-GUI-04", "gui", "队列暂停/续传/强杀重启恢复(queue.json)/取消清理全链路", async () => {
      await mockControl({ slowDelayMs: 80, slowChunkBytes: 4096 });
      const { page } = session;

      await page.getByTestId("nav-parse").click();
      await page.getByTestId("parse-input").fill("BV1E2E000002");
      await page.getByTestId("parse-submit-btn").click();
      await page.getByTestId("parse-clip-200001").waitFor({ state: "visible", timeout: 15_000 });
      await page.getByTestId("parse-qn-select").selectOption("64");
      await page.getByTestId("parse-opt-danmaku").uncheck();
      await page.getByTestId("parse-opt-cover").uncheck();
      await page.getByTestId("parse-clip-download-200001").click();

      const slowItem = page.getByTestId("queue-task-item").filter({ hasText: "BV1E2E000002" }).first();

      // Wait until downloading or queued, then pause via bulk button
      await waitFor(
        async () => !(await page.getByTestId("queue-pause-all-btn").isDisabled()),
        { timeoutMs: 15_000, intervalMs: 200, label: "pausable slow task" }
      );
      await page.getByTestId("queue-pause-all-btn").click();
      await waitFor(
        async () => (await slowItem.count()) > 0 && (await slowItem.getAttribute("data-task-status")) === "paused",
        { timeoutMs: 15_000, intervalMs: 250, label: "task paused state" }
      );

      // Resume via bulk button, verify downloading, then pause again before crash test
      await page.getByTestId("queue-restart-all-btn").click();
      await waitFor(
        async () => {
          const st = await slowItem.getAttribute("data-task-status");
          return st === "downloading" || st === "queued";
        },
        { timeoutMs: 15_000, intervalMs: 200, label: "task resumed downloading" }
      );
      await page.getByTestId("queue-pause-all-btn").click();
      await waitFor(
        async () => (await slowItem.getAttribute("data-task-status")) === "paused",
        { timeoutMs: 15_000, intervalMs: 250, label: "task paused before crash" }
      );

      // Verify queue.json persisted before force kill
      const queueJsonPath = path.join(appDataCfgDir, "queue.json");
      assert.ok(fs.existsSync(queueJsonPath), "queue.json not persisted for paused task");

      // Simulate hard crash & relaunch
      try { await guiBrowser.close(); } catch {}
      killDesktopApp();
      await sleep(800);

      session = await launchGuiAndConnect(chromium, installed.appExe);
      guiBrowser = session.browser;
      const page2 = session.page;
      attachErrorGuards(page2);

      await page2.getByTestId("nav-queue").click();
      const restoredSlowItem = page2.getByTestId("queue-task-item").filter({ hasText: "BV1E2E000002" }).first();
      await waitFor(
        async () => (await restoredSlowItem.count()) > 0 && (await restoredSlowItem.getAttribute("data-task-status")) === "paused",
        { timeoutMs: 15_000, intervalMs: 300, label: "restored paused task after crash" }
      );

      // Cancel restored task and assert zero leftover temp files
      await page2.getByTestId("queue-cancel-all-btn").click();
      await waitFor(
        async () => (await restoredSlowItem.getAttribute("data-task-status")) === "cancelled",
        { timeoutMs: 15_000, intervalMs: 250, label: "cancelled task" }
      );
      await page2.getByTestId("queue-clear-finished-btn").click();
      await page2.getByTestId("queue-empty").waitFor({ state: "visible", timeout: 10_000 });

      assertNoTempResidue(guiSaveDir);
      return "pause/resume + crash recovery + cancel cleanup verified";
    });

    await runCase("WIN-GUI-05", "gui", "历史页：记录展示、关键词检索与重置", async () => {
      const { page } = session;
      await page.getByTestId("nav-history").click();
      await page.getByTestId("history-item").first().waitFor({ state: "visible", timeout: 10_000 });
      await page.screenshot({ path: path.join(SHOTS_DIR, "05-gui-history.png") });

      await page.getByTestId("history-search-input").fill("NO_SUCH_ITEM_XYZ");
      await page.getByTestId("history-search-btn").click();
      await page.getByTestId("history-empty").waitFor({ state: "visible", timeout: 10_000 });

      await page.getByTestId("history-reset-btn").click();
      await page.getByTestId("history-item").first().waitFor({ state: "visible", timeout: 10_000 });
      return "history list + search + reset OK";
    });

    await runCase("WIN-GUI-06", "gui", "批量任务页：规则保存、执行过滤并完成入队下载", async () => {
      const { page } = session;
      await page.getByTestId("nav-batch").click();
      const rule = [
        "[url:https://space.bilibili.com/5201314/video]",
        "start.page = 1",
        "max.pages = 1",
        "qn = 64",
        "download.condition = avTitle:.*教程.*",
      ].join("\n");
      await page.getByTestId("batch-textarea").fill(rule);
      await page.getByTestId("batch-save-btn").click();
      await page.getByTestId("batch-notice").waitFor({ state: "visible", timeout: 10_000 });

      await page.getByTestId("batch-run-btn").click();
      await waitFor(
        async () => {
          const txt = await page.getByTestId("batch-notice").textContent();
          return txt && txt.includes("1 个任务加入队列");
        },
        { timeoutMs: 20_000, intervalMs: 300, label: "batch enqueued 1 task" }
      );
      await page.screenshot({ path: path.join(SHOTS_DIR, "06-gui-batch.png") });

      await page.getByTestId("batch-go-queue-btn").click();
      const batchItem = page.getByTestId("queue-task-item").filter({ hasText: "BV1E2E000003" }).first();
      await waitFor(
        async () => (await batchItem.count()) > 0 && (await batchItem.getAttribute("data-task-status")) === "completed",
        { timeoutMs: 30_000, intervalMs: 400, label: "batch task completed" }
      );

      const tutFiles = findFilesRecursive(guiSaveDir, (_f, n) => n.includes("教程") && n.endsWith(".mp4"));
      assert.equal(tutFiles.length, 1, "Expected 1 batch tutorial mp4");
      verifyMediaWithFfmpeg(installed.ffmpegExe, tutFiles[0], { expectVideo: true, expectAudio: true });
      return path.basename(tutFiles[0]);
    });

    await runCase("WIN-GUI-07", "gui", "设置页：FFmpeg 检测、模板预览、非法代理拦截、Webhook 成功/业务错误码校验", async () => {
      const { page } = session;
      await page.getByTestId("nav-settings").click();
      await waitFor(
        async () => {
          const txt = await page.getByTestId("settings-system-status").textContent();
          return txt && !txt.includes("检测中") && !txt.includes("不可用");
        },
        { timeoutMs: 15_000, intervalMs: 300, label: "FFmpeg status healthy" }
      );

      // Live naming preview
      await page.getByTestId("settings-name-format-input").fill("avId-avTitle-qn");
      await waitFor(
        async () => {
          const txt = await page.getByTestId("settings-name-preview").textContent();
          return txt && txt.includes("BV1Yx411w777");
        },
        { timeoutMs: 10_000, intervalMs: 200, label: "live name preview" }
      );

      // Invalid proxy must be rejected cleanly
      const validProxy = `http://127.0.0.1:${MOCK_PORT}`;
      await page.getByTestId("settings-proxy-input").fill("not a valid://proxy");
      await page.getByTestId("settings-save-btn").click();
      await page.getByTestId("settings-error").waitFor({ state: "visible", timeout: 10_000 });

      // Restore valid proxy and save
      await page.getByTestId("settings-proxy-input").fill(validProxy);
      await page.getByTestId("settings-save-btn").click();
      await page.getByTestId("settings-notice").waitFor({ state: "visible", timeout: 10_000 });

      // Strict webhook TLS: self-signed HTTPS MITM proxy must be rejected even when allowInsecureTls=true
      await page.getByTestId("settings-webhook-input").fill("https://oapi.dingtalk.com/robot/send?ok=1");
      await page.getByTestId("settings-webhook-test-btn").click();
      await waitFor(
        async () => {
          if ((await page.getByTestId("settings-error").count()) === 0) return false;
          const txt = await page.getByTestId("settings-error").textContent();
          return Boolean(txt && /Webhook|certificate|tls|error sending request/i.test(txt));
        },
        { timeoutMs: 15_000, intervalMs: 300, label: "webhook strict TLS rejection alert" }
      );

      // Webhook business error (HTTP 200 with errcode=310000 via HTTP proxy) must surface error
      await page.getByTestId("settings-webhook-input").fill("http://oapi.dingtalk.com/robot/send?fail=1");
      await page.getByTestId("settings-webhook-test-btn").click();
      await waitFor(
        async () => {
          if ((await page.getByTestId("settings-error").count()) === 0) return false;
          const txt = await page.getByTestId("settings-error").textContent();
          return Boolean(txt && (txt.includes("310000") || txt.includes("keywords not matched")));
        },
        { timeoutMs: 15_000, intervalMs: 300, label: "webhook business error alert" }
      );

      // Webhook success (via HTTP proxy)
      await page.getByTestId("settings-webhook-input").fill("http://oapi.dingtalk.com/robot/send?ok=1");
      await page.getByTestId("settings-webhook-test-btn").click();
      await waitFor(
        async () => {
          if ((await page.getByTestId("settings-notice").count()) === 0) return false;
          const txt = await page.getByTestId("settings-notice").textContent();
          return txt && txt.includes("测试通知已发送成功");
        },
        { timeoutMs: 15_000, intervalMs: 300, label: "webhook success alert" }
      );
      const stats = await mockStats();
      assert.ok(stats.webhooks.length >= 2, `Expected >=2 webhook calls, got ${stats.webhooks.length}`);
      await page.screenshot({ path: path.join(SHOTS_DIR, "07-gui-settings.png") });
      return `webhooks=${stats.webhooks.length}`;
    });

    await runCase("WIN-GUI-08", "gui", "原生桌面窗口：close_to_tray 隐藏保活与关闭退出验证", async () => {
      // Currently closeToTray=true -> sending WM_CLOSE should hide window while keeping process alive
      const procName = installed.procName;
      const closeToTrayRes = runPs(`
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class Win32TrayTest {
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
}
"@
$p = Get-Process -Name '${procName}' | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { throw 'Main window handle not found' }
$hwnd = $p.MainWindowHandle
[Win32TrayTest]::PostMessage($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
Start-Sleep -Seconds 2
$stillRunning = @(Get-Process -Name '${procName}' -ErrorAction SilentlyContinue).Count
$visible = [Win32TrayTest]::IsWindowVisible($hwnd)
Write-Output "ALIVE=$stillRunning VISIBLE=$visible"
if ($stillRunning -lt 1) { throw 'Process exited instead of hiding to tray!' }
if ($visible) { throw 'Window stayed visible instead of hiding to tray!' }
`);
      assert.equal(closeToTrayRes.status, 0, `close_to_tray check failed:\n${closeToTrayRes.stdout}\n${closeToTrayRes.stderr}`);

      // Clean close with closeToTray=false
      try { await guiBrowser.close(); } catch {}
      killDesktopApp();
      await sleep(500);
      writeConfig(appDataCfgDir, guiSaveDir, installed.ffmpegExe, {
        closeToTray: false,
        minimizeToTray: false,
      });

      const s2 = await launchGuiAndConnect(chromium, installed.appExe);
      guiBrowser = s2.browser;
      attachErrorGuards(s2.page);
      await sleep(500);

      const closeExitRes = runPs(`
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class Win32ExitTest {
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
}
"@
$p = Get-Process -Name '${procName}' | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { throw 'Main window handle not found for exit test' }
[Win32ExitTest]::PostMessage($p.MainWindowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
$exited = $false
for ($i = 0; $i -lt 20; $i++) {
  Start-Sleep -Milliseconds 300
  if (@(Get-Process -Name '${procName}' -ErrorAction SilentlyContinue).Count -eq 0) {
    $exited = $true
    break
  }
}
if (-not $exited) { throw 'Process did not exit when closeToTray=false' }
Write-Output "EXITED_CLEANLY=True"
`);
      assert.equal(closeExitRes.status, 0, `close exit check failed:\n${closeExitRes.stdout}\n${closeExitRes.stderr}`);
      activePage = null;
      return "closeToTray hide & normal exit verified";
    });

    // =========================================================================
    // PHASE D: Portable Mode + Error Guard + Clean Uninstall
    // =========================================================================
    await runCase("WIN-PORT-01", "install", "便携模式 (portable 标记) 本地配置隔离校验", async () => {
      const portDir = path.join(WORK_ROOT, "portable-app");
      fs.rmSync(portDir, { recursive: true, force: true });
      fs.cpSync(installed.installDir, portDir, { recursive: true });
      fs.writeFileSync(path.join(portDir, "portable"), "", "utf8");

      const portApp = path.join(portDir, path.basename(installed.appExe));
      const portSession = await launchGuiAndConnect(chromium, portApp);
      attachErrorGuards(portSession.page);
      try {
        await portSession.page.getByTestId("nav-settings").click();
        await portSession.page.getByTestId("settings-save-btn").click();
        await portSession.page.getByTestId("settings-notice").waitFor({ state: "visible", timeout: 10_000 });
        const localCfg = path.join(portDir, "config", "bili-rust.json");
        assert.ok(fs.existsSync(localCfg), `Portable config not written to ${localCfg}`);
      } finally {
        try { await portSession.browser.close(); } catch {}
        activePage = null;
        killDesktopApp();
      }
      return "portable config/bili-rust.json created next to exe";
    });

    await runCase("WIN-GUI-09", "gui", "全程零未捕获 pageerror / console.error 守卫校验", async () => {
      assert.equal(pageErrors.length, 0, `Uncaught pageerrors:\n${pageErrors.join("\n")}`);
      assert.equal(consoleErrors.length, 0, `Console errors:\n${consoleErrors.join("\n")}`);
      return "0 pageerror, 0 console.error";
    });

    await runCase("WIN-UNINST-01", "install", "NSIS 静默卸载与安装目录清理校验", async () => {
      killDesktopApp();
      await sleep(500);
      const u = runCmd(installed.uninstallerExe, ["/S"], { timeout: 60_000 });
      assert.equal(u.status, 0, `Uninstaller failed: exit=${u.status} ${u.stderr}`);
      await waitFor(() => !fs.existsSync(installed.appExe), {
        timeoutMs: 20_000,
        intervalMs: 500,
        label: "uninstalled exe removal",
      });
      return "clean uninstall verified";
    });

    // =========================================================================
    // PHASE E (Optional): Live Bilibili Canary (< 10 MB real network)
    // =========================================================================
    if (LIVE_CANARY) {
      await runCase("WIN-LIVE-01", "live", `真网金丝雀：在线解析 ${LIVE_CANARY_BV} + 360P 极小下载与播放校验`, async () => {
        const liveFfmpeg = savedFfmpegForLive;
        assert.ok(liveFfmpeg && fs.existsSync(liveFfmpeg), `Pre-staged ffmpeg.exe missing for live canary: ${liveFfmpeg}`);
        const liveCfgDir = path.join(WORK_ROOT, "live-cfg");
        const liveSaveDir = path.join(WORK_ROOT, "live-downloads");
        writeConfig(liveCfgDir, liveSaveDir, liveFfmpeg, {
          proxyUrl: null,
          allowInsecureTls: false,
        });

        const p = runCmd(CLI_EXE, ["--config-dir", liveCfgDir, "parse", LIVE_CANARY_BV, "--json"], { timeout: 60_000 });
        assert.equal(p.status, 0, `Live parse failed: ${p.stderr}`);
        const info = JSON.parse(p.stdout);
        assert.ok(Array.isArray(info.clips) && info.clips.length >= 1, "Live parse returned 0 clips");

        const dl = runCmd(
          CLI_EXE,
          [
            "--config-dir",
            liveCfgDir,
            "download",
            LIVE_CANARY_BV,
            "-q",
            "16",
            "--clips",
            "1",
            "--mode",
            "all",
            "--danmaku",
            "--cover",
          ],
          { timeout: 180_000 }
        );
        assert.equal(dl.status, 0, `Live 360P download failed:\n${dl.stdout}\n${dl.stderr}`);

        const mp4s = findFilesRecursive(liveSaveDir, (_f, n) => n.endsWith(".mp4"));
        const asses = findFilesRecursive(liveSaveDir, (_f, n) => n.endsWith(".ass"));
        const jpgs = findFilesRecursive(liveSaveDir, (_f, n) => n.endsWith(".jpg"));
        assert.equal(mp4s.length, 1, "Live download did not produce 1 mp4");
        verifyMediaWithFfmpeg(liveFfmpeg, mp4s[0], { expectVideo: true, expectAudio: true });
        if (asses.length > 0) verifyAssFile(asses[0]);
        if (jpgs.length > 0) verifyJpegFile(jpgs[0]);
        assertNoTempResidue(liveSaveDir);

        const sizeMb = (fs.statSync(mp4s[0]).size / 1024 / 1024).toFixed(2);
        return `clips=${info.clips.length}, file=${path.basename(mp4s[0])} (${sizeMb} MB)`;
      });
    }
  } finally {
    killDesktopApp();
    try { mockProc.kill(); } catch {}
    try { fs.closeSync(mockLog); } catch {}
  }

  // Write machine-readable JSON + Markdown summary
  const passed = results.filter((r) => r.status === "PASS").length;
  const failed = results.filter((r) => r.status === "FAIL").length;
  const summaryObj = {
    timestamp: new Date().toISOString(),
    liveCanary: LIVE_CANARY,
    total: results.length,
    passed,
    failed,
    results,
  };
  fs.writeFileSync(path.join(REPORT_DIR, "results.json"), JSON.stringify(summaryObj, null, 2), "utf8");

  const mdLines = [
    "# Windows VM Full E2E Regression Report",
    "",
    `- **Time**: ${summaryObj.timestamp}`,
    `- **Summary**: **${passed}/${results.length} PASS**, **${failed} FAIL**`,
    `- **Live Canary**: ${LIVE_CANARY ? "Enabled" : "Disabled"}`,
    "",
    "| ID | Category | Case | Status | Duration | Notes |",
    "| --- | --- | --- | --- | --- | --- |",
    ...results.map((r) => {
      const note = r.status === "PASS" ? (r.details || "") : String(r.error || "").split("\n")[0];
      return `| ${r.id} | ${r.category} | ${r.name} | **${r.status}** | ${r.durationMs} ms | ${note.replace(/\|/g, "\\|")} |`;
    }),
    "",
  ];
  fs.writeFileSync(path.join(REPORT_DIR, "summary.md"), mdLines.join("\n"), "utf8");

  log(`FINISHED: ${passed}/${results.length} PASS, ${failed} FAIL`);
  process.exit(failed === 0 ? 0 : 1);
}

main().catch((err) => {
  log(`FATAL ERROR: ${err?.stack || err}`);
  fs.writeFileSync(
    path.join(REPORT_DIR, "results.json"),
    JSON.stringify({ timestamp: new Date().toISOString(), fatal: String(err?.stack || err), results }, null, 2),
    "utf8"
  );
  process.exit(1);
});
