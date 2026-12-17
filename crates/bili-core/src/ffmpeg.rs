use crate::error::{BiliError, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;
use uuid::Uuid;

const FFMPEG_CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const FFMPEG_PROCESS_TIMEOUT: Duration = Duration::from_secs(30 * 60);

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Resolve a configured FFmpeg path by checking:
/// 1. Direct path if it exists on disk.
/// 2. Ancestor directories of current working directory.
/// 3. Executable directory (including bundled `resources/ffmpeg.exe`).
/// 4. Falls back to the configured string (e.g. `"ffmpeg"` on `PATH`).
pub fn resolve_ffmpeg_path(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    let candidate = Path::new(trimmed);
    if !trimmed.is_empty() && candidate.exists() {
        return candidate.to_path_buf();
    }

    let relative_names: Vec<&str> =
        if trimmed.is_empty() || trimmed == "ffmpeg" || trimmed == "ffmpeg.exe" {
            vec![
                "resources/ffmpeg.exe",
                "release/ffmpeg.exe",
                "release/ffmpeg",
                "ffmpeg.exe",
                "ffmpeg",
            ]
        } else {
            vec![
                trimmed,
                "resources/ffmpeg.exe",
                "release/ffmpeg.exe",
                "release/ffmpeg",
                "ffmpeg.exe",
            ]
        };

    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors().take(7) {
            for rel in &relative_names {
                let p = ancestor.join(rel);
                if p.is_file() {
                    return p;
                }
            }
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            for ancestor in exe_dir.ancestors().take(5) {
                for rel in &relative_names {
                    let p = ancestor.join(rel);
                    if p.is_file() {
                        return p;
                    }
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

async fn run_ffmpeg_with_timeout(
    mut cmd: Command,
    resolved: &Path,
    timeout_dur: Duration,
    op_name: &str,
) -> Result<std::process::Output> {
    let output = tokio::time::timeout(timeout_dur, cmd.output())
        .await
        .map_err(|_| {
            BiliError::Ffmpeg(format!(
                "FFmpeg {op_name} timed out after {}s",
                timeout_dur.as_secs()
            ))
        })?
        .map_err(|e| {
            BiliError::Ffmpeg(format!(
                "Failed to launch FFmpeg '{}': {e}",
                resolved.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BiliError::Ffmpeg(format!(
            "FFmpeg {op_name} failed (status={}): {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok(output)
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

    let output = run_ffmpeg_with_timeout(cmd, &resolved, FFMPEG_CHECK_TIMEOUT, "version check")
        .await
        .map_err(|e| {
            BiliError::Ffmpeg(format!(
                "Cannot execute '{}' (resolved: '{}'): {e}",
                ffmpeg_path,
                resolved.display()
            ))
        })?;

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

    run_ffmpeg_with_timeout(cmd, &resolved, FFMPEG_PROCESS_TIMEOUT, "mux").await?;
    verify_output_nonempty(output_path, "mux").await
}

/// Remux a single video or audio stream into the target container (`-c copy`).
pub async fn remux_single(
    ffmpeg_path: &str,
    input_path: &Path,
    output_path: &Path,
    audio_only: bool,
) -> Result<()> {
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

    run_ffmpeg_with_timeout(cmd, &resolved, FFMPEG_PROCESS_TIMEOUT, "remux").await?;
    verify_output_nonempty(output_path, "remux").await
}

/// Concatenate multiple FLV/MP4 segments via FFmpeg concat demuxer with safe path escaping & RAII cleanup.
pub async fn concat_segments(
    ffmpeg_path: &str,
    segments: &[PathBuf],
    output_path: &Path,
) -> Result<()> {
    if let Some(parent) = output_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let parent_dir = output_path.parent().unwrap_or_else(|| Path::new("."));
    let list_path = parent_dir.join(format!(".concat-{}.txt", Uuid::new_v4().simple()));
    let _cleanup_guard = RemoveOnDrop(list_path.clone());

    let mut list_content = String::new();
    for seg in segments {
        let abs = std::fs::canonicalize(seg).unwrap_or_else(|_| seg.clone());
        let normalized = abs
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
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

    run_ffmpeg_with_timeout(cmd, &resolved, FFMPEG_PROCESS_TIMEOUT, "concat").await?;
    verify_output_nonempty(output_path, "concat").await
}
