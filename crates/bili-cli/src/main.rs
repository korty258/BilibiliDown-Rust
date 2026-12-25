use bili_core::convert::{av_str_to_bv, bv_to_av};
use bili_core::danmuku::write_danmaku_ass_file;
use bili_core::model::{DownloadFormat, DownloadMode, DownloadRequest, QrPollStatus, VideoQuality};
use bili_core::BiliEngine;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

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
        #[arg(short, long, default_value_t = 1)]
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
        #[arg(short, long, default_value_t = 1)]
        page: u32,
        /// Only download specific clip indices (1-based, comma-separated, e.g. 1,3,5)
        #[arg(long)]
        clips: Option<String>,
        /// Download format: dash | flv | mp4
        #[arg(long)]
        format: Option<String>,
        /// Stream mode: all | video | audio
        #[arg(long)]
        mode: Option<String>,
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
        /// Directly save a Cookie header string instead of QR login
        #[arg(long)]
        cookie: Option<String>,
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
        #[arg(long, default_value_t = 1920)]
        width: i32,
        #[arg(long, default_value_t = 1080)]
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
        /// Stream mode: all | video | audio
        #[arg(long)]
        mode: Option<String>,
    },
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
    if let Err(err) = run(cli).await {
        eprintln!("错误: {err}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> bili_core::error::Result<()> {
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
            return Ok(());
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
            return Ok(());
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
            let cfg = engine.get_config().await;
            let target_qn = qn.unwrap_or(cfg.default_qn);
            let parsed_format = format.as_deref().map(|s| match s.to_lowercase().as_str() {
                "flv" => DownloadFormat::Flv,
                "mp4" => DownloadFormat::Mp4,
                _ => DownloadFormat::Dash,
            });
            let parsed_mode = mode.as_deref().map(|s| match s.to_lowercase().as_str() {
                "video" => DownloadMode::VideoOnly,
                "audio" => DownloadMode::AudioOnly,
                _ => DownloadMode::All,
            });

            let info = engine.parse(&input, page).await?;
            println!(
                "已解析: {} ({} 个分P)，目标清晰度: {} ({})",
                info.video_name,
                info.clips.len(),
                VideoQuality::description(target_qn),
                target_qn
            );

            let selected_indices: Option<Vec<usize>> = clips.map(|s| {
                s.split(',')
                    .filter_map(|part| part.trim().parse::<usize>().ok())
                    .collect()
            });

            for (idx, clip) in info.clips.into_iter().enumerate() {
                let one_based = idx + 1;
                if let Some(ref only) = selected_indices {
                    if !only.contains(&one_based) {
                        continue;
                    }
                }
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
                match engine.download_and_wait(req).await {
                    Ok(snap) => {
                        if let Some(ref notice) = snap.notice {
                            println!("   [提示] {notice}");
                        }
                        println!(
                            "   [{}] {} -> {}",
                            snap.stage_label,
                            snap.title,
                            snap.output_path.unwrap_or_else(|| "(skipped)".into())
                        );
                    }
                    Err(e) => {
                        eprintln!("   [失败] {e}");
                    }
                }
            }
        }

        Commands::Login { cookie } => {
            if let Some(raw_cookie) = cookie {
                let user = engine.set_cookies(&raw_cookie).await?;
                match user {
                    Some(u) => println!("Cookie 登录成功: {} (UID: {})", u.name, u.uid),
                    None => println!("Cookie 已保存，但未能验证登录态（请检查 SESSDATA）。"),
                }
            } else {
                let session = engine.generate_qr_login().await?;
                println!("请使用哔哩哔哩手机客户端扫描下方二维码登录，或打开链接：");
                println!("{}\n", session.url);
                // Render compact ASCII QR for terminal visibility
                if let Ok(code) = bili_core::qrcode_ascii(&session.url) {
                    println!("{code}");
                }
                loop {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    match engine.poll_qr_login(&session.qrcode_key).await? {
                        QrPollStatus::Waiting => {}
                        QrPollStatus::Scanned => println!("已扫码，请在手机上确认登录..."),
                        QrPollStatus::Expired => {
                            println!("二维码已过期，请重新运行 bili login。");
                            break;
                        }
                        QrPollStatus::Success { user } => {
                            println!("登录成功！欢迎 {} (UID: {})", user.name, user.uid);
                            break;
                        }
                        QrPollStatus::Error { code, message } => {
                            eprintln!("登录失败 (code={code}): {message}");
                            break;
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
        }

        Commands::Logout => {
            engine.logout().await?;
            println!("已退出登录并清除本地 Cookie。");
        }

        Commands::RefreshCookie { force } => {
            use bili_core::model::CookieRefreshResult;
            match engine.check_and_refresh_cookie(force).await? {
                CookieRefreshResult::NotLoggedIn => println!("当前未登录，无法刷新 Cookie。"),
                CookieRefreshResult::NoRefreshToken => {
                    println!("当前凭证缺少 refresh_token（仅扫码登录支持自动刷新）。");
                }
                CookieRefreshResult::NotNeeded => println!("当前 Cookie 仍有效，无需刷新。"),
                CookieRefreshResult::Refreshed { user } => {
                    println!(
                        "Cookie 刷新成功！当前账号: {} (UID: {})",
                        user.name, user.uid
                    );
                }
                CookieRefreshResult::Failed { reason } => {
                    eprintln!("Cookie 刷新失败: {reason}");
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
        }

        Commands::Batch { file, qn, mode } => {
            let content = std::fs::read_to_string(&file)?;
            let parsed_mode = mode
                .as_deref()
                .and_then(|s| match s.to_lowercase().as_str() {
                    "video" | "video_only" => Some(DownloadMode::VideoOnly),
                    "audio" | "audio_only" => Some(DownloadMode::AudioOnly),
                    "all" => Some(DownloadMode::All),
                    _ => None,
                });
            let report = engine
                .run_batch_resumable(&content, qn, parsed_mode)
                .await?;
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
            // Wait until all enqueued tasks finish
            loop {
                let tasks = engine.list_tasks().await;
                let active = tasks.iter().any(|t| {
                    matches!(
                        t.status,
                        bili_core::model::TaskStatus::Queued
                            | bili_core::model::TaskStatus::Resolving
                            | bili_core::model::TaskStatus::Downloading
                            | bili_core::model::TaskStatus::Muxing
                    )
                });
                if !active {
                    for t in tasks {
                        println!(
                            "  [{}] {} -> {}",
                            t.stage_label,
                            t.title,
                            t.output_path.or(t.error).unwrap_or_else(|| "-".into())
                        );
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }

        Commands::ConvertId { .. } | Commands::Xml2Ass { .. } => unreachable!(),
    }

    Ok(())
}
