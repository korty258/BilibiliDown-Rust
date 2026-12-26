use bili_core::convert::{av_str_to_bv, bv_to_av};
use bili_core::danmuku::write_danmaku_ass_file;
use bili_core::model::{
    DownloadFormat, DownloadMode, DownloadRequest, QrPollStatus, TaskStatus, VideoQuality,
};
use bili_core::BiliEngine;
use clap::{Parser, Subcommand, ValueEnum};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

const EXIT_CODE_FAILURE: i32 = 1;
const EXIT_CODE_INTERRUPTED: i32 = 130;
const MAX_COOKIE_INPUT_BYTES: u64 = 64 * 1024;
const GRACEFUL_PAUSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
enum CliFormat {
    Dash,
    Flv,
    Mp4,
}

impl From<CliFormat> for DownloadFormat {
    fn from(value: CliFormat) -> Self {
        match value {
            CliFormat::Dash => DownloadFormat::Dash,
            CliFormat::Flv => DownloadFormat::Flv,
            CliFormat::Mp4 => DownloadFormat::Mp4,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
enum CliMode {
    All,
    #[value(alias = "video_only")]
    Video,
    #[value(alias = "audio_only")]
    Audio,
}

impl From<CliMode> for DownloadMode {
    fn from(value: CliMode) -> Self {
        match value {
            CliMode::All => DownloadMode::All,
            CliMode::Video => DownloadMode::VideoOnly,
            CliMode::Audio => DownloadMode::AudioOnly,
        }
    }
}

enum CliExit {
    Ok,
    Failed(String),
    Interrupted,
}

#[derive(Parser)]
#[command(
    name = "bili",
    version,
    about = "BilibiliDown Rust CLI — 高性能 B 站视频解析与下载工具"
)]
struct Cli {
    /// Directory containing config files (bili-rust.json, cookies.config, repo.config)
    #[arg(long, default_value = "./config")]
    config_dir: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Parse a Bilibili URL or ID (BV, AV, b23.tv, ep, ss, md, ml, favlist, UP space, au)
    Parse {
        /// Target URL or ID
        input: String,
        /// Page number for paginated sources (favlist / UP space)
        #[arg(short, long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        page: u32,
        /// Output raw JSON
        #[arg(long)]
        json: bool,
    },

    /// Download video / bangumi / audio / favlist clips
    Download {
        /// Target URL or ID
        input: String,
        /// Preferred quality qn (e.g. 120=4K, 116=1080P60, 80=1080P, 64=720P, 800=CC, 801=Danmaku)
        #[arg(short, long)]
        qn: Option<u32>,
        /// Page number for paginated sources
        #[arg(short, long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        page: u32,
        /// Only download specific clip indices (1-based, comma-separated, e.g. 1,3,5)
        #[arg(long)]
        clips: Option<String>,
        /// Download format: dash | flv | mp4
        #[arg(long, value_enum)]
        format: Option<CliFormat>,
        /// Stream mode: all | video (video_only) | audio (audio_only)
        #[arg(long, value_enum)]
        mode: Option<CliMode>,
        /// Also download danmaku (.ass)
        #[arg(long)]
        danmaku: bool,
        /// Also download CC subtitle (.srt)
        #[arg(long)]
        subtitle: bool,
        /// Also download cover image (.jpg)
        #[arg(long)]
        cover: bool,
    },

    /// Login via QR code or paste raw cookies
    Login {
        /// Directly save a Cookie header string instead of QR login (less secure)
        #[arg(long, conflicts_with_all = ["cookie_stdin", "cookie_file"])]
        cookie: Option<String>,
        /// Read raw Cookie header string from stdin
        #[arg(long, conflicts_with_all = ["cookie", "cookie_file"])]
        cookie_stdin: bool,
        /// Read raw Cookie header string from a file
        #[arg(long, value_name = "PATH", conflicts_with_all = ["cookie", "cookie_stdin"])]
        cookie_file: Option<PathBuf>,
    },

    /// Show current login status, FFmpeg status, and config summary
    Status,

    /// Logout and remove saved cookies
    Logout,

    /// Convert between AV and BV IDs offline
    ConvertId {
        /// e.g. BV1Yx411w777 or av250000 or 250000
        id: String,
    },

    /// Convert a local Bilibili XML danmaku file into ASS format
    Xml2Ass {
        input: PathBuf,
        output: PathBuf,
        #[arg(long, default_value_t = 1920, value_parser = clap::value_parser!(i32).range(1..))]
        width: i32,
        #[arg(long, default_value_t = 1080, value_parser = clap::value_parser!(i32).range(1..))]
        height: i32,
    },

    /// Check and refresh Bilibili Web Cookie using saved refresh_token (RSA-OAEP)
    RefreshCookie {
        /// Force refresh even if Bilibili reports refresh=false
        #[arg(long)]
        force: bool,
    },

    /// List saved download history entries
    History {
        /// Optional search keyword
        #[arg(short, long)]
        keyword: Option<String>,
    },

    /// Execute a batchDownload.config rule file and wait for enqueued tasks
    Batch {
        /// Path to batchDownload.config
        file: PathBuf,
        /// Optional default quality qn override
        #[arg(short, long)]
        qn: Option<u32>,
        /// Stream mode: all | video (video_only) | audio (audio_only)
        #[arg(long, value_enum)]
        mode: Option<CliMode>,
    },
}

fn parse_clip_indices(raw: &str) -> Result<Vec<usize>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--clips 参数不能为空".to_string());
    }
    let mut indices = Vec::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            return Err(format!("--clips 包含空编号项: {raw}"));
        }
        let idx = token
            .parse::<usize>()
            .map_err(|_| format!("--clips 包含无效编号: {token}"))?;
        if idx == 0 {
            return Err("--clips 分P编号必须从 1 开始".to_string());
        }
        if !indices.contains(&idx) {
            indices.push(idx);
        }
    }
    if indices.is_empty() {
        return Err("--clips 参数未包含有效编号".to_string());
    }
    Ok(indices)
}

fn sanitize_cookie_text(raw: &str, empty_err: &str) -> Result<String, String> {
    if raw.len() as u64 > MAX_COOKIE_INPUT_BYTES {
        return Err(format!(
            "Cookie 内容过大（超过 {} KiB 上限）",
            MAX_COOKIE_INPUT_BYTES / 1024
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(empty_err.to_string());
    }
    if trimmed
        .chars()
        .any(|c| c == '\r' || c == '\n' || c.is_control())
    {
        return Err("Cookie 内容包含非法控制字符或换行符".to_string());
    }
    Ok(trimmed.to_string())
}

fn resolve_cookie_input(
    cookie: Option<String>,
    cookie_stdin: bool,
    cookie_file: Option<PathBuf>,
) -> Result<Option<String>, String> {
    if let Some(raw) = cookie {
        eprintln!(
            "警告: 通过 --cookie 命令行参数传入凭证可能被进程列表或 Shell 历史记录泄露，建议改用 --cookie-stdin 或 --cookie-file。"
        );
        return Ok(Some(sanitize_cookie_text(&raw, "Cookie 内容不能为空")?));
    }
    if cookie_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .take(MAX_COOKIE_INPUT_BYTES + 1)
            .read_to_string(&mut buf)
            .map_err(|e| format!("从标准输入读取 Cookie 失败: {e}"))?;
        return Ok(Some(sanitize_cookie_text(
            &buf,
            "从标准输入读取的 Cookie 为空",
        )?));
    }
    if let Some(path) = cookie_file {
        let file = std::fs::File::open(&path)
            .map_err(|e| format!("读取 Cookie 文件失败 ({}): {e}", path.display()))?;
        let mut content = String::new();
        file.take(MAX_COOKIE_INPUT_BYTES + 1)
            .read_to_string(&mut content)
            .map_err(|e| format!("读取 Cookie 文件失败 ({}): {e}", path.display()))?;
        let empty_err = format!("Cookie 文件为空: {}", path.display());
        return Ok(Some(sanitize_cookie_text(&content, &empty_err)?));
    }
    Ok(None)
}

fn is_active_status(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Queued | TaskStatus::Resolving | TaskStatus::Downloading | TaskStatus::Muxing
    )
}

fn has_batch_rule_error(logs: &[String]) -> bool {
    logs.iter().any(|line| {
        let trimmed = line.trim_start();
        if trimmed.starts_with("! 跳过/冲突:") {
            return true;
        }
        if let Some(rest) = trimmed.strip_prefix("[第 ") {
            if let Some((page, tail)) = rest.split_once(" 页] ") {
                return !page.is_empty()
                    && page.bytes().all(|b| b.is_ascii_digit())
                    && tail.starts_with("解析失败:");
            }
        }
        trimmed.starts_with("解析失败:")
    })
}

fn drain_emitted_ids(
    rx: &mut tokio::sync::broadcast::Receiver<bili_core::model::DownloadTaskSnapshot>,
    emitted_ids: &mut HashSet<String>,
) {
    use tokio::sync::broadcast::error::TryRecvError;
    loop {
        match rx.try_recv() {
            Ok(snap) => {
                emitted_ids.insert(snap.id);
            }
            Err(TryRecvError::Lagged(_)) => continue,
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }
}

fn collect_batch_task_ids(
    before_states: &HashMap<String, TaskStatus>,
    emitted_ids: &HashSet<String>,
    current_tasks: &[bili_core::model::DownloadTaskSnapshot],
) -> HashSet<String> {
    let mut ids = emitted_ids.clone();
    for task in current_tasks {
        match before_states.get(&task.id) {
            None => {
                ids.insert(task.id.clone());
            }
            Some(prev) if *prev == TaskStatus::Paused && task.status != TaskStatus::Paused => {
                ids.insert(task.id.clone());
            }
            Some(_) => {}
        }
    }
    ids
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GracefulPauseOutcome {
    Converged,
    TimedOut {
        active_count: usize,
        muxing_count: usize,
        status_unknown: bool,
    },
}

fn format_graceful_pause_message(outcome: GracefulPauseOutcome, timeout: Duration) -> String {
    match outcome {
        GracefulPauseOutcome::Converged => "已请求暂停所有任务并完成落盘。".to_string(),
        GracefulPauseOutcome::TimedOut {
            status_unknown: true,
            ..
        } => format!(
            "警告: 暂停等待超时（{}s），未能确认任务是否全部停止，可能仍有任务正在落盘或混流。",
            timeout.as_secs()
        ),
        GracefulPauseOutcome::TimedOut {
            active_count,
            muxing_count,
            status_unknown: false,
        } => {
            if muxing_count > 0 {
                format!(
                    "警告: 暂停等待超时（{}s），仍有 {active_count} 个活跃任务（其中 {muxing_count} 个正在混流）未完全收敛，请检查输出文件。",
                    timeout.as_secs()
                )
            } else {
                format!(
                    "警告: 暂停等待超时（{}s），仍有 {active_count} 个活跃任务未完全收敛，请检查任务状态。",
                    timeout.as_secs()
                )
            }
        }
    }
}

async fn wait_for_pause_convergence(
    engine: &BiliEngine,
    timeout: Duration,
) -> GracefulPauseOutcome {
    let converged = tokio::time::timeout(timeout, async {
        let _ = engine.pause_all_tasks().await;
        loop {
            let tasks = engine.list_tasks().await;
            if !tasks.iter().any(|t| is_active_status(t.status)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    match converged {
        Ok(()) => GracefulPauseOutcome::Converged,
        Err(_) => match tokio::time::timeout(Duration::from_millis(200), engine.list_tasks()).await
        {
            Ok(tasks) => GracefulPauseOutcome::TimedOut {
                active_count: tasks.iter().filter(|t| is_active_status(t.status)).count(),
                muxing_count: tasks
                    .iter()
                    .filter(|t| t.status == TaskStatus::Muxing)
                    .count(),
                status_unknown: false,
            },
            Err(_) => GracefulPauseOutcome::TimedOut {
                active_count: 0,
                muxing_count: 0,
                status_unknown: true,
            },
        },
    }
}

async fn graceful_pause_all(engine: &BiliEngine) {
    eprintln!("\n收到中断信号，正在暂停所有下载任务并等待落盘（再次按 Ctrl+C 强制退出）...");
    tokio::select! {
        outcome = wait_for_pause_convergence(engine, GRACEFUL_PAUSE_TIMEOUT) => {
            eprintln!("{}", format_graceful_pause_message(outcome, GRACEFUL_PAUSE_TIMEOUT));
        }
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\n再次收到中断信号，强制退出。");
            std::process::exit(EXIT_CODE_INTERRUPTED);
        }
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let cli = Cli::parse();
    match run(cli).await {
        Ok(CliExit::Ok) => {}
        Ok(CliExit::Failed(msg)) => {
            eprintln!("错误: {msg}");
            std::process::exit(EXIT_CODE_FAILURE);
        }
        Ok(CliExit::Interrupted) => {
            std::process::exit(EXIT_CODE_INTERRUPTED);
        }
        Err(err) => {
            eprintln!("错误: {err}");
            std::process::exit(EXIT_CODE_FAILURE);
        }
    }
}

async fn run(cli: Cli) -> bili_core::error::Result<CliExit> {
    match cli.command {
        Commands::ConvertId { id } => {
            if id.starts_with("BV") || id.starts_with("bv") {
                let normalized = format!("BV{}", &id[2..]);
                let av = bv_to_av(&normalized)?;
                println!("{normalized} -> av{av}");
            } else {
                let bv = av_str_to_bv(&id)?;
                println!("{id} -> {bv}");
            }
            return Ok(CliExit::Ok);
        }
        Commands::Xml2Ass {
            input,
            output,
            width,
            height,
        } => {
            let xml = std::fs::read_to_string(&input)?;
            let count = write_danmaku_ass_file(&xml, &output, width, height)?;
            println!("转换完成: 共 {count} 条弹幕 -> {}", output.display());
            return Ok(CliExit::Ok);
        }
        _ => {}
    }

    let engine = BiliEngine::init(&cli.config_dir).await?;

    match cli.command {
        Commands::Parse { input, page, json } => {
            let info = engine.parse(&input, page).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                println!("标题: {} [{}]", info.video_name, info.video_id);
                println!("作者: {} (UID: {})", info.author, info.author_id);
                println!(
                    "解析器: {} | 分P数量: {}",
                    info.parser_name,
                    info.clips.len()
                );
                println!("------------------------------------------------------------");
                for (idx, clip) in info.clips.iter().enumerate() {
                    let qns: Vec<String> = clip
                        .available_qualities
                        .iter()
                        .map(|q| {
                            let req = match q.requirement {
                                bili_core::model::QualityRequirement::Vip => "/大会员",
                                bili_core::model::QualityRequirement::Login => "/需登录",
                                bili_core::model::QualityRequirement::Guest => "",
                            };
                            let lock = match q.available_now {
                                Some(false) => "/无权限",
                                _ => "",
                            };
                            format!("{}({}{}{})", q.label, q.qn, req, lock)
                        })
                        .collect();
                    println!(
                        "#{:<3} P{:<3} {} [cid={}]  可选: {}",
                        idx + 1,
                        clip.page,
                        clip.title,
                        clip.cid,
                        qns.join(", ")
                    );
                }
            }
            Ok(CliExit::Ok)
        }

        Commands::Download {
            input,
            qn,
            page,
            clips,
            format,
            mode,
            danmaku,
            subtitle,
            cover,
        } => {
            let selected_indices = match clips.as_deref().map(parse_clip_indices).transpose() {
                Ok(v) => v,
                Err(msg) => return Ok(CliExit::Failed(msg)),
            };
            let cfg = engine.get_config().await;
            let target_qn = qn.unwrap_or(cfg.default_qn);
            let parsed_format: Option<DownloadFormat> = format.map(Into::into);
            let parsed_mode: Option<DownloadMode> = mode.map(Into::into);

            let info = engine.parse(&input, page).await?;
            println!(
                "已解析: {} ({} 个分P)，目标清晰度: {} ({})",
                info.video_name,
                info.clips.len(),
                VideoQuality::description(target_qn),
                target_qn
            );

            let mut matched_clips = Vec::new();
            for (idx, clip) in info.clips.into_iter().enumerate() {
                let one_based = idx + 1;
                if let Some(ref only) = selected_indices {
                    if !only.contains(&one_based) {
                        continue;
                    }
                }
                matched_clips.push((one_based, clip));
            }

            if matched_clips.is_empty() {
                return Ok(CliExit::Failed(
                    "未匹配到任何分P（请检查 --clips 参数）".into(),
                ));
            }

            let mut failed_count = 0usize;
            for (one_based, clip) in matched_clips {
                println!(
                    "-> 开始下载 #{one_based}: {} (cid={})",
                    clip.title, clip.cid
                );
                let req = DownloadRequest {
                    clip,
                    qn: target_qn,
                    format: parsed_format,
                    mode: parsed_mode,
                    download_danmaku: danmaku,
                    download_subtitle: subtitle,
                    download_cover: cover,
                };
                let dl_engine = engine.clone();
                let mut dl_task =
                    tokio::spawn(async move { dl_engine.download_and_wait(req).await });
                let dl_result = tokio::select! {
                    joined = &mut dl_task => joined,
                    _ = tokio::signal::ctrl_c() => {
                        dl_task.abort();
                        let _ = tokio::time::timeout(Duration::from_millis(200), &mut dl_task).await;
                        graceful_pause_all(&engine).await;
                        return Ok(CliExit::Interrupted);
                    }
                };
                match dl_result {
                    Ok(Ok(snap)) => {
                        if let Some(ref notice) = snap.notice {
                            println!("   [提示] {notice}");
                        }
                        if snap.status == TaskStatus::Failed {
                            failed_count += 1;
                            eprintln!(
                                "   [失败] {} -> {}",
                                snap.title,
                                snap.error.unwrap_or(snap.stage_label)
                            );
                        } else {
                            println!(
                                "   [{}] {} -> {}",
                                snap.stage_label,
                                snap.title,
                                snap.output_path.unwrap_or_else(|| "(skipped)".into())
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        failed_count += 1;
                        eprintln!("   [失败] {e}");
                    }
                    Err(e) => {
                        failed_count += 1;
                        eprintln!("   [失败] 下载任务异常终止: {e}");
                    }
                }
            }

            if failed_count > 0 {
                Ok(CliExit::Failed(format!("有 {failed_count} 个下载任务失败")))
            } else {
                Ok(CliExit::Ok)
            }
        }

        Commands::Login {
            cookie,
            cookie_stdin,
            cookie_file,
        } => {
            let resolved_cookie = match resolve_cookie_input(cookie, cookie_stdin, cookie_file) {
                Ok(v) => v,
                Err(msg) => return Ok(CliExit::Failed(msg)),
            };
            if let Some(raw_cookie) = resolved_cookie {
                let user = engine.set_cookies(&raw_cookie).await?;
                match user {
                    Some(u) => {
                        println!("Cookie 登录成功: {} (UID: {})", u.name, u.uid);
                        Ok(CliExit::Ok)
                    }
                    None => Ok(CliExit::Failed(
                        "Cookie 未能验证登录态，未保存（请检查 SESSDATA）。".into(),
                    )),
                }
            } else {
                let session = engine.generate_qr_login().await?;
                println!("请使用哔哩哔哩手机客户端扫描下方二维码登录，或打开链接：");
                println!("{}\n", session.url);
                if let Ok(code) = bili_core::qrcode_ascii(&session.url) {
                    println!("{code}");
                }
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        _ = tokio::signal::ctrl_c() => {
                            eprintln!("\n收到中断信号，已取消扫码登录。");
                            return Ok(CliExit::Interrupted);
                        }
                    }
                    match engine.poll_qr_login(&session.qrcode_key).await? {
                        QrPollStatus::Waiting => {}
                        QrPollStatus::Scanned => println!("已扫码，请在手机上确认登录..."),
                        QrPollStatus::Expired => {
                            return Ok(CliExit::Failed(
                                "二维码已过期，请重新运行 bili login。".into(),
                            ));
                        }
                        QrPollStatus::Success { user } => {
                            println!("登录成功！欢迎 {} (UID: {})", user.name, user.uid);
                            return Ok(CliExit::Ok);
                        }
                        QrPollStatus::Error { code, message } => {
                            return Ok(CliExit::Failed(format!(
                                "登录失败 (code={code}): {message}"
                            )));
                        }
                    }
                }
            }
        }

        Commands::Status => {
            let cfg = engine.get_config().await;
            println!("配置目录: {}", cfg.config_dir);
            println!("下载目录: {}", cfg.save_path);
            println!("命名模板: {}", cfg.name_format);
            println!("去重仓库记录数: {}", engine.repo_count().await);
            match engine.check_ffmpeg().await {
                Ok(ver) => println!("FFmpeg: 可用 ({ver})"),
                Err(e) => println!("FFmpeg: 不可用 ({e})"),
            }
            match engine.get_user_info().await {
                Ok(Some(u)) => {
                    println!(
                        "登录状态: 已登录 - {} (UID: {}, VIP: {})",
                        u.name,
                        u.uid,
                        if u.is_vip {
                            &u.vip_label
                        } else {
                            "普通用户"
                        }
                    );
                }
                Ok(None) => println!("登录状态: 未登录"),
                Err(e) => println!("登录状态: 查询失败 ({e})"),
            }
            Ok(CliExit::Ok)
        }

        Commands::Logout => {
            engine.logout().await?;
            println!("已退出登录并清除本地 Cookie。");
            Ok(CliExit::Ok)
        }

        Commands::RefreshCookie { force } => {
            use bili_core::model::CookieRefreshResult;
            match engine.check_and_refresh_cookie(force).await? {
                CookieRefreshResult::NotLoggedIn => {
                    println!("当前未登录，无法刷新 Cookie。");
                    Ok(CliExit::Ok)
                }
                CookieRefreshResult::NoRefreshToken => {
                    println!("当前凭证缺少 refresh_token（仅扫码登录支持自动刷新）。");
                    Ok(CliExit::Ok)
                }
                CookieRefreshResult::NotNeeded => {
                    println!("当前 Cookie 仍有效，无需刷新。");
                    Ok(CliExit::Ok)
                }
                CookieRefreshResult::Refreshed { user } => {
                    println!(
                        "Cookie 刷新成功！当前账号: {} (UID: {})",
                        user.name, user.uid
                    );
                    Ok(CliExit::Ok)
                }
                CookieRefreshResult::Failed { reason } => {
                    Ok(CliExit::Failed(format!("Cookie 刷新失败: {reason}")))
                }
            }
        }

        Commands::History { keyword } => {
            let list = engine.list_history(keyword.as_deref()).await;
            println!("共 {} 条下载历史记录:", list.len());
            for item in list.iter().take(50) {
                println!(
                    "- [{} P{} QN {}] {} - {} -> {}",
                    item.av_id, item.page, item.qn, item.av_title, item.title, item.output_path
                );
            }
            Ok(CliExit::Ok)
        }

        Commands::Batch { file, qn, mode } => {
            let content = std::fs::read_to_string(&file)?;
            let parsed_mode: Option<DownloadMode> = mode.map(Into::into);
            let before_states: HashMap<String, TaskStatus> = engine
                .list_tasks()
                .await
                .into_iter()
                .map(|t| (t.id, t.status))
                .collect();
            let mut rx = engine.subscribe_downloads();
            let mut emitted_ids = HashSet::new();

            let batch_engine = engine.clone();
            let mut batch_task = tokio::spawn(async move {
                batch_engine
                    .run_batch_resumable(&content, qn, parsed_mode)
                    .await
            });
            let report = loop {
                tokio::select! {
                    joined = &mut batch_task => {
                        break joined.map_err(|e| bili_core::error::BiliError::Other(e.to_string()))??;
                    }
                    event = rx.recv() => {
                        if let Ok(snap) = event {
                            emitted_ids.insert(snap.id);
                        }
                    }
                    _ = tokio::signal::ctrl_c() => {
                        batch_task.abort();
                        let _ = tokio::time::timeout(Duration::from_millis(200), &mut batch_task).await;
                        graceful_pause_all(&engine).await;
                        return Ok(CliExit::Interrupted);
                    }
                }
            };

            drain_emitted_ids(&mut rx, &mut emitted_ids);

            for line in &report.logs {
                println!("{line}");
            }
            println!(
                "批量扫描完成：共 {} 条规则，扫描 {} 页，匹配 {} 项，已提交 {} 个下载任务。",
                report.total_rules,
                report.pages_scanned,
                report.clips_matched,
                report.tasks_enqueued
            );

            let has_rule_error = has_batch_rule_error(&report.logs);
            let mut batch_task_ids =
                collect_batch_task_ids(&before_states, &emitted_ids, &engine.list_tasks().await);

            let failed_tasks = loop {
                drain_emitted_ids(&mut rx, &mut emitted_ids);
                let all_tasks = engine.list_tasks().await;
                batch_task_ids.extend(collect_batch_task_ids(
                    &before_states,
                    &emitted_ids,
                    &all_tasks,
                ));
                let batch_tasks: Vec<_> = all_tasks
                    .into_iter()
                    .filter(|t| batch_task_ids.contains(&t.id))
                    .collect();
                let active = batch_tasks.iter().any(|t| is_active_status(t.status));
                if !active {
                    let mut failed = 0usize;
                    for t in batch_tasks {
                        if t.status == TaskStatus::Failed {
                            failed += 1;
                        }
                        println!(
                            "  [{}] {} -> {}",
                            t.stage_label,
                            t.title,
                            t.output_path.or(t.error).unwrap_or_else(|| "-".into())
                        );
                    }
                    break failed;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    _ = tokio::signal::ctrl_c() => {
                        graceful_pause_all(&engine).await;
                        return Ok(CliExit::Interrupted);
                    }
                }
            };

            if failed_tasks > 0 || has_rule_error {
                let mut reasons = Vec::new();
                if has_rule_error {
                    reasons.push("存在规则解析失败或入队冲突");
                }
                if failed_tasks > 0 {
                    reasons.push("存在失败的下载任务");
                }
                Ok(CliExit::Failed(format!(
                    "批量执行未完全成功（{}，失败任务数: {failed_tasks}）",
                    reasons.join("、")
                )))
            } else {
                Ok(CliExit::Ok)
            }
        }

        Commands::ConvertId { .. } | Commands::Xml2Ass { .. } => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bili_core::model::DownloadTaskSnapshot;

    fn sample_task(id: &str, status: TaskStatus) -> DownloadTaskSnapshot {
        DownloadTaskSnapshot {
            id: id.to_string(),
            av_id: "BV1Yx411w777".into(),
            cid: 1,
            page: 1,
            title: format!("task-{id}"),
            requested_qn: 80,
            real_qn: 80,
            mode: DownloadMode::All,
            status,
            stage_label: String::new(),
            downloaded_bytes: 0,
            total_bytes: 0,
            speed_bytes_per_sec: 0,
            progress: 0.0,
            output_path: None,
            content_uri: None,
            notice: None,
            error: None,
        }
    }

    #[test]
    fn parse_clip_indices_accepts_valid_and_deduplicates() {
        assert_eq!(parse_clip_indices("1, 3, 2, 3").unwrap(), vec![1, 3, 2]);
        assert_eq!(parse_clip_indices("5").unwrap(), vec![5]);
    }

    #[test]
    fn parse_clip_indices_rejects_invalid_inputs() {
        for bad in ["", "   ", "0", "1,0,2", "-1", "abc", "1,,2", ",1", "1,"] {
            assert!(
                parse_clip_indices(bad).is_err(),
                "expected error for input {bad:?}"
            );
        }
    }

    #[test]
    fn cli_mode_accepts_aliases() {
        let cli = Cli::try_parse_from([
            "bili",
            "download",
            "BV1Yx411w777",
            "--format",
            "mp4",
            "--mode",
            "video_only",
        ])
        .unwrap();
        match cli.command {
            Commands::Download { format, mode, .. } => {
                assert_eq!(DownloadFormat::from(format.unwrap()), DownloadFormat::Mp4);
                assert_eq!(DownloadMode::from(mode.unwrap()), DownloadMode::VideoOnly);
            }
            _ => panic!("unexpected command"),
        }

        let batch =
            Cli::try_parse_from(["bili", "batch", "rules.config", "--mode", "audio_only"]).unwrap();
        match batch.command {
            Commands::Batch { mode, .. } => {
                assert_eq!(DownloadMode::from(mode.unwrap()), DownloadMode::AudioOnly);
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn cli_rejects_invalid_format_mode_page_and_dimensions() {
        assert!(Cli::try_parse_from(["bili", "parse", "BV1Yx411w777", "--page", "0"]).is_err());
        assert!(Cli::try_parse_from(["bili", "download", "BV1Yx411w777", "--page", "0"]).is_err());
        assert!(
            Cli::try_parse_from(["bili", "download", "BV1Yx411w777", "--format", "avi"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["bili", "download", "BV1Yx411w777", "--mode", "invalid"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["bili", "xml2-ass", "in.xml", "out.ass", "--width", "0"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["bili", "xml2-ass", "in.xml", "out.ass", "--height", "-5"])
                .is_err()
        );
    }

    #[test]
    fn login_cookie_flags_are_mutually_exclusive() {
        assert!(
            Cli::try_parse_from(["bili", "login", "--cookie", "a=1", "--cookie-stdin"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["bili", "login", "--cookie-stdin", "--cookie-file", "c.txt"])
                .is_err()
        );
    }

    #[test]
    fn resolve_cookie_input_reads_file_and_rejects_empty() {
        let dir = std::env::temp_dir().join(format!("bili-cli-cookie-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cookie.txt");
        std::fs::write(&file, "  SESSDATA=demo_value; bili_jct=demo  \n").unwrap();

        let got = resolve_cookie_input(None, false, Some(file.clone())).unwrap();
        assert_eq!(got.as_deref(), Some("SESSDATA=demo_value; bili_jct=demo"));

        std::fs::write(&file, "   \n").unwrap();
        assert!(resolve_cookie_input(None, false, Some(file.clone())).is_err());
        assert!(resolve_cookie_input(Some("  ".into()), false, None).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_batch_task_ids_excludes_unrelated_paused_tasks() {
        let mut before = HashMap::new();
        before.insert("old-paused".into(), TaskStatus::Paused);
        before.insert("resumed-paused".into(), TaskStatus::Paused);

        let emitted = HashSet::new();
        let current = vec![
            sample_task("old-paused", TaskStatus::Paused),
            sample_task("resumed-paused", TaskStatus::Queued),
            sample_task("new-task", TaskStatus::Downloading),
        ];

        let ids = collect_batch_task_ids(&before, &emitted, &current);
        assert!(!ids.contains("old-paused"));
        assert!(ids.contains("resumed-paused"));
        assert!(ids.contains("new-task"));
    }

    #[test]
    fn has_batch_rule_error_detects_parse_and_conflict_logs() {
        assert!(!has_batch_rule_error(&["+ 已加入队列: BV1 - a".into()]));
        assert!(!has_batch_rule_error(&[
            "+ 已加入队列: BV1 - 教程：解析失败: 常见原因".into()
        ]));
        assert!(!has_batch_rule_error(&[
            "+ 已加入队列: BV1 - ! 跳过/冲突: 标题演示".into()
        ]));
        assert!(has_batch_rule_error(&["  [第 1 页] 解析失败: boom".into()]));
        assert!(has_batch_rule_error(&[
            "  [第 12 页] 解析失败: timeout".into()
        ]));
        assert!(has_batch_rule_error(&[
            "  ! 跳过/冲突: BV1 - a (dup)".into()
        ]));
        assert!(has_batch_rule_error(&["解析失败: invalid".into()]));
    }

    #[test]
    fn resolve_cookie_input_enforces_size_and_control_char_limits() {
        let dir = std::env::temp_dir().join(format!(
            "bili-cli-cookie-limits-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cookie.txt");

        // Trailing CRLF is trimmed and allowed.
        std::fs::write(&file, "SESSDATA=ok; bili_jct=ok\r\n").unwrap();
        assert_eq!(
            resolve_cookie_input(None, false, Some(file.clone()))
                .unwrap()
                .as_deref(),
            Some("SESSDATA=ok; bili_jct=ok")
        );

        // Embedded CR/LF and control characters must be rejected.
        for bad in [
            "SESSDATA=a\nSESSDATA=b",
            "SESSDATA=a\r\nX-Inject: 1",
            "SESSDATA=a\0b",
        ] {
            std::fs::write(&file, bad).unwrap();
            assert!(
                resolve_cookie_input(None, false, Some(file.clone())).is_err(),
                "expected error for cookie {bad:?}"
            );
            assert!(resolve_cookie_input(Some(bad.into()), false, None).is_err());
        }

        // Oversized (> 64 KiB) cookie file must be rejected.
        let huge = format!("SESSDATA={}", "a".repeat(MAX_COOKIE_INPUT_BYTES as usize));
        std::fs::write(&file, huge).unwrap();
        assert!(resolve_cookie_input(None, false, Some(file.clone())).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drain_emitted_ids_continues_past_lagged() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(2);
        let _ = tx.send(sample_task("1", TaskStatus::Queued));
        let _ = tx.send(sample_task("2", TaskStatus::Queued));
        let _ = tx.send(sample_task("3", TaskStatus::Queued));
        let _ = tx.send(sample_task("4", TaskStatus::Queued));

        let mut emitted = HashSet::new();
        drain_emitted_ids(&mut rx, &mut emitted);
        assert!(emitted.contains("3"));
        assert!(emitted.contains("4"));
    }

    #[test]
    fn graceful_pause_message_never_claims_flushed_on_timeout() {
        let converged =
            format_graceful_pause_message(GracefulPauseOutcome::Converged, Duration::from_secs(5));
        assert!(converged.contains("完成落盘"));

        let timed_out_muxing = format_graceful_pause_message(
            GracefulPauseOutcome::TimedOut {
                active_count: 2,
                muxing_count: 1,
                status_unknown: false,
            },
            Duration::from_secs(5),
        );
        assert!(!timed_out_muxing.contains("完成落盘"));
        assert!(timed_out_muxing.contains("混流"));

        let timed_out_unknown = format_graceful_pause_message(
            GracefulPauseOutcome::TimedOut {
                active_count: 0,
                muxing_count: 0,
                status_unknown: true,
            },
            Duration::from_secs(5),
        );
        assert!(!timed_out_unknown.contains("完成落盘"));
        assert!(timed_out_unknown.contains("超时"));
    }
}
