use crate::error::{BiliError, Result};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use uuid::Uuid;

const FFMPEG_CHECK_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const FFMPEG_PROCESS_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_STDERR_TAIL_BYTES: usize = 64 * 1024;

/// Strip Windows verbatim prefix safely, converting `\\?\UNC\server\share` to `\\server\share`
/// and `\\?\C:\path` to `C:\path`.
pub(crate) fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Resolve a configured FFmpeg path by checking (in strict order):
/// 1. Explicit absolute path if it exists as a file on disk.
/// 2. Bundled binary alongside `current_exe()` (including `resources/` and `release/`).
/// 3. Falls back to the configured bare command name (e.g. `"ffmpeg"`) for `PATH` lookup.
///
/// Never scans arbitrary CWD parent directories to avoid untrusted binary hijacking.
pub fn resolve_ffmpeg_path(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        let candidate = Path::new(trimmed);
        if candidate.is_absolute() && candidate.is_file() {
            return candidate.to_path_buf();
        }
    }

    let relative_names: &[&str] =
        if trimmed.is_empty() || trimmed == "ffmpeg" || trimmed == "ffmpeg.exe" {
            &[
                "ffmpeg.exe",
                "ffmpeg",
                "resources/ffmpeg.exe",
                "resources/ffmpeg",
                "release/ffmpeg.exe",
                "release/ffmpeg",
            ]
        } else {
            &[
                "resources/ffmpeg.exe",
                "resources/ffmpeg",
                "release/ffmpeg.exe",
                "release/ffmpeg",
                "ffmpeg.exe",
                "ffmpeg",
            ]
        };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            if !trimmed.is_empty() && !Path::new(trimmed).is_absolute() {
                let direct = exe_dir.join(trimmed);
                if direct.is_file() {
                    return direct;
                }
            }
            for rel in relative_names {
                let p = exe_dir.join(rel);
                if p.is_file() {
                    return p;
                }
            }
        }
    }

    PathBuf::from(if trimmed.is_empty() {
        "ffmpeg"
    } else {
        trimmed
    })
}

fn ffmpeg_command(resolved: &Path) -> Command {
    let mut cmd = Command::new(resolved);
    cmd.kill_on_drop(true);
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Ensures that if the FFmpeg future is dropped or unwound by a panic before normal exit,
/// the child process is killed AND waited to full OS exit BEFORE `on_drop_guard` (the task's
/// `ActiveWriterGuard`) drops — so `ExecutorDropGuard` never releases `WorkspaceLease` or emits
/// `TaskStatus::Failed` while FFmpeg is still alive (R2-10).
struct ChildReapGuard {
    child: Option<tokio::process::Child>,
    stderr_task: Option<tokio::task::JoinHandle<Vec<u8>>>,
    on_drop_guard: Option<Box<dyn Send + 'static>>,
}

impl Drop for ChildReapGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let stderr_task = self.stderr_task.take();
            let writer_guard = self.on_drop_guard.take();
            let _ = child.start_kill();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    if let Some(t) = stderr_task {
                        let _ = t.await;
                    }
                    drop(writer_guard);
                });
            } else {
                let _ = child.try_wait();
                drop(stderr_task);
                drop(writer_guard);
            }
        }
    }
}

/// Spawn an FFmpeg child process, drain stdout/stderr concurrently, and explicitly
/// `kill().await` + `wait().await` on timeout, cancellation, or drop/panic unwind so OS
/// handles and child PIDs are fully reaped before returning or releasing `writer_guard`.
async fn run_ffmpeg_cancellable<F>(
    mut cmd: Command,
    resolved: &Path,
    timeout_dur: Duration,
    op_name: &str,
    cancel_fut: F,
    writer_guard: Option<Box<dyn Send + 'static>>,
) -> Result<()>
where
    F: Future<Output = BiliError>,
{
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        BiliError::Ffmpeg(format!(
            "Failed to launch FFmpeg '{}': {e}",
            resolved.display()
        ))
    })?;

    let stderr_task = child.stderr.take().map(|mut err_pipe| {
        tokio::spawn(async move {
            // Drain stderr completely so FFmpeg never blocks on a full pipe,
            // while retaining only the trailing 64 KiB in memory.
            let mut tail: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match err_pipe.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if n >= MAX_STDERR_TAIL_BYTES {
                            tail.clear();
                            tail.extend_from_slice(&chunk[n - MAX_STDERR_TAIL_BYTES..n]);
                        } else {
                            let overflow = (tail.len() + n).saturating_sub(MAX_STDERR_TAIL_BYTES);
                            if overflow > 0 {
                                tail.drain(..overflow);
                            }
                            tail.extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }
            tail
        })
    });

    let mut reap_guard = ChildReapGuard {
        child: Some(child),
        stderr_task,
        on_drop_guard: writer_guard,
    };

    tokio::pin!(cancel_fut);
    let sleep = tokio::time::sleep(timeout_dur);
    tokio::pin!(sleep);

    enum Outcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        TimedOut,
        Cancelled(BiliError),
    }

    let outcome = {
        let child = reap_guard.child.as_mut().expect("child present");
        tokio::select! {
            biased;
            err = &mut cancel_fut => Outcome::Cancelled(err),
            _ = &mut sleep => Outcome::TimedOut,
            res = child.wait() => Outcome::Exited(res),
        }
    };

    // Keep `child` INSIDE `reap_guard` until BOTH `kill().await` and `wait().await` complete
    // so dropping/cancelling this future mid-reap still guarantees cleanup before releasing `on_drop_guard`.
    let result = match outcome {
        Outcome::Cancelled(err) => {
            if let Some(child) = reap_guard.child.as_mut() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            reap_guard.child = None;
            if let Some(t) = reap_guard.stderr_task.take() {
                let _ = t.await;
            }
            Err(err)
        }
        Outcome::TimedOut => {
            if let Some(child) = reap_guard.child.as_mut() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            reap_guard.child = None;
            if let Some(t) = reap_guard.stderr_task.take() {
                let _ = t.await;
            }
            Err(BiliError::Ffmpeg(format!(
                "FFmpeg {op_name} timed out after {}s",
                timeout_dur.as_secs()
            )))
        }
        Outcome::Exited(status_res) => {
            reap_guard.child = None;
            let status = status_res.map_err(|e| {
                BiliError::Ffmpeg(format!(
                    "Failed waiting for FFmpeg '{}': {e}",
                    resolved.display()
                ))
            })?;
            let stderr_bytes = match reap_guard.stderr_task.take() {
                Some(t) => t.await.unwrap_or_default(),
                None => Vec::new(),
            };
            if !status.success() {
                let stderr = String::from_utf8_lossy(&stderr_bytes);
                Err(BiliError::Ffmpeg(format!(
                    "FFmpeg {op_name} failed (status={status}): {}",
                    stderr.trim()
                )))
            } else {
                Ok(())
            }
        }
    };
    drop(reap_guard.on_drop_guard.take());
    result
}

async fn verify_output_nonempty(output_path: &Path, op_name: &str) -> Result<()> {
    let meta = tokio::fs::metadata(output_path).await.map_err(|e| {
        BiliError::Ffmpeg(format!(
            "FFmpeg {op_name} output missing at '{}': {e}",
            output_path.display()
        ))
    })?;
    if meta.len() == 0 {
        let _ = tokio::fs::remove_file(output_path).await;
        return Err(BiliError::Ffmpeg(format!(
            "FFmpeg {op_name} produced an empty output file"
        )));
    }
    Ok(())
}

/// Check whether the configured FFmpeg binary is callable and return its version banner.
pub async fn check_ffmpeg(ffmpeg_path: &str) -> Result<String> {
    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let mut cmd = ffmpeg_command(&resolved);
    cmd.arg("-version");

    let output = tokio::time::timeout(FFMPEG_CHECK_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            BiliError::Ffmpeg(format!(
                "Cannot execute '{}' (resolved: '{}'): FFmpeg version check timed out after {}s",
                ffmpeg_path,
                resolved.display(),
                FFMPEG_CHECK_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| {
            BiliError::Ffmpeg(format!(
                "Cannot execute '{}' (resolved: '{}'): Failed to launch FFmpeg: {e}",
                ffmpeg_path,
                resolved.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BiliError::Ffmpeg(format!(
            "Cannot execute '{}' (resolved: '{}'): status={}: {}",
            ffmpeg_path,
            resolved.display(),
            output.status,
            stderr.trim()
        )));
    }

    let first_line = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("ffmpeg")
        .to_string();
    Ok(format!("{first_line} [{}]", resolved.display()))
}

/// Mux separate DASH video and audio `.m4s` files into a single `.mp4` container without re-encoding.
pub async fn mux_video_audio(
    ffmpeg_path: &str,
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
) -> Result<()> {
    mux_video_audio_with_cancel(
        ffmpeg_path,
        video_path,
        audio_path,
        output_path,
        FFMPEG_PROCESS_TIMEOUT,
        std::future::pending(),
        None,
    )
    .await
}

pub(crate) async fn mux_video_audio_with_cancel<F>(
    ffmpeg_path: &str,
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
    timeout_dur: Duration,
    cancel_fut: F,
    writer_guard: Option<Box<dyn Send + 'static>>,
) -> Result<()>
where
    F: Future<Output = BiliError>,
{
    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let mut cmd = ffmpeg_command(&resolved);
    cmd.args(["-y", "-loglevel", "error", "-i"])
        .arg(video_path)
        .arg("-i")
        .arg(audio_path)
        .args(["-c", "copy"])
        .arg(output_path);

    run_ffmpeg_cancellable(cmd, &resolved, timeout_dur, "mux", cancel_fut, writer_guard).await?;
    verify_output_nonempty(output_path, "mux").await
}

/// Remux a single video or audio stream into the target container (`-c copy`).
pub async fn remux_single(
    ffmpeg_path: &str,
    input_path: &Path,
    output_path: &Path,
    audio_only: bool,
) -> Result<()> {
    remux_single_with_cancel(
        ffmpeg_path,
        input_path,
        output_path,
        audio_only,
        FFMPEG_PROCESS_TIMEOUT,
        std::future::pending(),
        None,
    )
    .await
}

pub(crate) async fn remux_single_with_cancel<F>(
    ffmpeg_path: &str,
    input_path: &Path,
    output_path: &Path,
    audio_only: bool,
    timeout_dur: Duration,
    cancel_fut: F,
    writer_guard: Option<Box<dyn Send + 'static>>,
) -> Result<()>
where
    F: Future<Output = BiliError>,
{
    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let mut cmd = ffmpeg_command(&resolved);
    cmd.args(["-y", "-loglevel", "error", "-i"]).arg(input_path);
    if audio_only {
        cmd.args(["-vn", "-c:a", "copy"]);
    } else {
        cmd.args(["-c", "copy"]);
    }
    // Minimal Windows FFmpeg builds omit the `ipod` muxer normally inferred from `.m4a`;
    // explicitly select the ISO BMFF `mp4` muxer so `.m4a` / `.m4s` remuxes cleanly.
    if let Some(ext) = output_path.extension().and_then(|e| e.to_str()) {
        if ext.eq_ignore_ascii_case("m4a") || ext.eq_ignore_ascii_case("m4s") {
            cmd.args(["-f", "mp4"]);
        }
    }
    cmd.arg(output_path);

    run_ffmpeg_cancellable(
        cmd,
        &resolved,
        timeout_dur,
        "remux",
        cancel_fut,
        writer_guard,
    )
    .await?;
    verify_output_nonempty(output_path, "remux").await
}

/// Concatenate multiple FLV/MP4 segments via FFmpeg concat demuxer with safe path escaping & RAII cleanup.
pub async fn concat_segments(
    ffmpeg_path: &str,
    segments: &[PathBuf],
    output_path: &Path,
) -> Result<()> {
    concat_segments_with_cancel(
        ffmpeg_path,
        segments,
        output_path,
        FFMPEG_PROCESS_TIMEOUT,
        std::future::pending(),
        None,
    )
    .await
}

pub(crate) async fn concat_segments_with_cancel<F>(
    ffmpeg_path: &str,
    segments: &[PathBuf],
    output_path: &Path,
    timeout_dur: Duration,
    cancel_fut: F,
    writer_guard: Option<Box<dyn Send + 'static>>,
) -> Result<()>
where
    F: Future<Output = BiliError>,
{
    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let parent_dir = output_path.parent().unwrap_or_else(|| Path::new("."));
    let list_path = parent_dir.join(format!(".concat-{}.txt", Uuid::new_v4().simple()));
    let _cleanup_guard = RemoveOnDrop(list_path.clone());

    let mut list_content = String::new();
    for seg in segments {
        let abs = std::fs::canonicalize(seg).unwrap_or_else(|_| seg.clone());
        let raw = abs.to_string_lossy();
        if raw.contains(['\n', '\r', '\0']) {
            return Err(BiliError::Config(
                "FFmpeg concat segment path contains invalid control character".into(),
            ));
        }
        let normalized = strip_windows_verbatim_prefix(&raw)
            .replace('\\', "/")
            .replace('\'', "'\\''");
        list_content.push_str(&format!("file '{normalized}'\n"));
    }
    tokio::fs::write(&list_path, list_content).await?;

    let resolved = resolve_ffmpeg_path(ffmpeg_path);
    let mut cmd = ffmpeg_command(&resolved);
    cmd.args([
        "-y",
        "-loglevel",
        "error",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
    ])
    .arg(&list_path)
    .args(["-c", "copy"])
    .arg(output_path);

    run_ffmpeg_cancellable(
        cmd,
        &resolved,
        timeout_dur,
        "concat",
        cancel_fut,
        writer_guard,
    )
    .await?;
    verify_output_nonempty(output_path, "concat").await
}
