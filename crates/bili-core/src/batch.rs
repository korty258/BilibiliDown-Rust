use crate::error::{BiliError, Result};
use crate::model::{ClipInfo, DownloadMode, DownloadRequest, DownloadTaskSnapshot, TaskStatus};
use crate::repo::DownloadRepo;
use crate::BiliEngine;
use chrono::{NaiveDate, TimeZone, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchCondition {
    pub left: String,
    pub operator: String,
    pub right: String,
}

impl BatchCondition {
    pub fn parse(expr: &str) -> Result<Self> {
        let trimmed = expr.trim();
        let op_idx = trimmed
            .find([':', '!', '<', '>'])
            .ok_or_else(|| BiliError::Config(format!("无效的条件表达式: {trimmed}")))?;
        let left = trimmed[..op_idx].trim().to_string();
        let operator = trimmed[op_idx..op_idx + 1].to_string();
        let right = trimmed[op_idx + 1..].trim().to_string();

        if !matches!(
            left.as_str(),
            "_" | "page" | "bv" | "favTime" | "cTime" | "avTitle" | "clipTitle"
        ) {
            return Err(BiliError::Config(format!("不支持的条件左值: {left}")));
        }
        if right.is_empty() {
            return Err(BiliError::Config(format!("条件右值不能为空: {trimmed}")));
        }
        Ok(Self {
            left,
            operator,
            right,
        })
    }

    pub fn matches(&self, clip: &ClipInfo, page: u32, repo: &DownloadRepo, target_qn: u32) -> bool {
        match self.left.as_str() {
            "_" => {
                let val = match self.right.as_str() {
                    "_" => true,
                    "downloaded" => {
                        let rec = DownloadRepo::make_record(&clip.av_id, target_qn, clip.page);
                        repo.contains(&rec)
                    }
                    _ => false,
                };
                if self.operator == "!" {
                    !val
                } else {
                    val
                }
            }
            "page" => {
                let Ok(expected) = self.right.parse::<u32>() else {
                    return false;
                };
                match self.operator.as_str() {
                    ":" => page == expected,
                    ">" => page > expected,
                    "<" => page < expected,
                    "!" => page != expected,
                    _ => false,
                }
            }
            "bv" => match self.operator.as_str() {
                ":" => clip.av_id == self.right,
                "!" => clip.av_id != self.right,
                _ => false,
            },
            "favTime" => match_date(clip.fav_time_ms, &self.operator, &self.right),
            "cTime" => match_date(clip.ctime_ms, &self.operator, &self.right),
            "avTitle" => match_regex(&clip.av_title, &self.operator, &self.right),
            "clipTitle" => match_regex(&clip.title, &self.operator, &self.right),
            _ => false,
        }
    }
}

fn match_date(ts_ms: Option<i64>, op: &str, date_str: &str) -> bool {
    let Some(actual) = ts_ms else {
        return false;
    };
    let Ok(date) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") else {
        return false;
    };
    let Some(dt) = date.and_hms_opt(0, 0, 0) else {
        return false;
    };
    let bound_ms = Utc.from_utc_datetime(&dt).timestamp_millis();
    match op {
        ">" => actual > bound_ms,
        "<" => actual < bound_ms,
        _ => false,
    }
}

fn match_regex(text: &str, op: &str, pattern: &str) -> bool {
    let Ok(re) = Regex::new(pattern) else {
        return false;
    };
    let matched = re.is_match(text);
    if op == "!" {
        !matched
    } else {
        matched
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchRule {
    pub url: String,
    pub start_page: u32,
    pub max_pages: u32,
    pub qn: Option<u32>,
    pub include_bounds_bv: bool,
    pub stop_conditions: Vec<Vec<BatchCondition>>,
    pub download_conditions: Vec<Vec<BatchCondition>>,
}

impl BatchRule {
    pub fn should_stop(&self, clip: &ClipInfo, page: u32, repo: &DownloadRepo, qn: u32) -> bool {
        self.stop_conditions
            .iter()
            .any(|and_group| and_group.iter().all(|c| c.matches(clip, page, repo, qn)))
    }

    pub fn should_download(
        &self,
        clip: &ClipInfo,
        page: u32,
        repo: &DownloadRepo,
        qn: u32,
    ) -> bool {
        if self.download_conditions.is_empty() {
            return true;
        }
        self.download_conditions
            .iter()
            .any(|and_group| and_group.iter().all(|c| c.matches(clip, page, repo, qn)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchRunReport {
    pub total_rules: usize,
    pub pages_scanned: usize,
    pub clips_matched: usize,
    pub tasks_enqueued: usize,
    pub logs: Vec<String>,
}

/// Parse Java-compatible `batchDownload.config` text into structured `BatchRule` list.
pub fn parse_batch_config(content: &str) -> Result<Vec<BatchRule>> {
    let mut rules: Vec<BatchRule> = Vec::new();
    let mut current: Option<BatchRule> = None;

    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if let Some(prev) = current.take() {
                rules.push(prev);
            }
            let inner = &line[1..line.len() - 1];
            let url = inner
                .strip_prefix("url:")
                .or_else(|| inner.strip_prefix("favorite:"))
                .unwrap_or(inner)
                .trim()
                .to_string();
            current = Some(BatchRule {
                url,
                start_page: 1,
                max_pages: 10,
                qn: None,
                include_bounds_bv: false,
                stop_conditions: Vec::new(),
                download_conditions: Vec::new(),
            });
            continue;
        }

        let Some(rule) = current.as_mut() else {
            continue;
        };
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();

        match key {
            "stop.condition" => {
                let group = parse_condition_group(val)?;
                if !group.is_empty() {
                    rule.stop_conditions.push(group);
                }
            }
            "download.condition" => {
                let group = parse_condition_group(val)?;
                if !group.is_empty() {
                    rule.download_conditions.push(group);
                }
            }
            "start.page" => {
                if let Ok(p) = val.parse::<u32>() {
                    rule.start_page = p.max(1);
                }
            }
            "max.pages" => {
                if let Ok(p) = val.parse::<u32>() {
                    rule.max_pages = p.max(1);
                }
            }
            "qn" => {
                if let Ok(q) = val.parse::<u32>() {
                    rule.qn = Some(q);
                }
            }
            "stop.bv.bounds" => {
                rule.include_bounds_bv = val.eq_ignore_ascii_case("include");
            }
            _ => {}
        }
    }

    if let Some(last) = current {
        rules.push(last);
    }
    Ok(rules)
}

fn parse_condition_group(raw: &str) -> Result<Vec<BatchCondition>> {
    let mut group = Vec::new();
    for token in raw.split(',') {
        let t = token.trim();
        if !t.is_empty() {
            group.push(BatchCondition::parse(t)?);
        }
    }
    Ok(group)
}

async fn enqueue_batch_clip(
    engine: &BiliEngine,
    clip: &ClipInfo,
    qn: u32,
    default_mode: Option<DownloadMode>,
    resume_matching_paused: bool,
    report: &mut BatchRunReport,
) -> DownloadTaskSnapshot {
    let req = DownloadRequest {
        clip: clip.clone(),
        qn,
        format: None,
        mode: default_mode,
        download_danmaku: false,
        download_subtitle: false,
        download_cover: false,
    };
    let snap = if resume_matching_paused {
        engine.enqueue_download_or_resume_paused(req).await
    } else {
        engine.enqueue_download(req).await
    };
    if snap.status == TaskStatus::Failed {
        report.logs.push(format!(
            "  ! 跳过/冲突: {} - {} ({})",
            clip.av_id,
            clip.title,
            snap.error
                .clone()
                .unwrap_or_else(|| snap.stage_label.clone())
        ));
    } else {
        report.tasks_enqueued += 1;
        if snap.stage_label == "等待继续下载" {
            report.logs.push(format!(
                "  + 已继续队列任务: {} - {}",
                clip.av_id, clip.title
            ));
        } else {
            report
                .logs
                .push(format!("  + 已加入队列: {} - {}", clip.av_id, clip.title));
        }
    }
    snap
}

/// Execute all rules from a `batchDownload.config` text and enqueue matching clips.
pub async fn run_batch_config(
    engine: &BiliEngine,
    config_text: &str,
    default_qn: Option<u32>,
    default_mode: Option<DownloadMode>,
    resume_matching_paused: bool,
) -> Result<BatchRunReport> {
    let rules = parse_batch_config(config_text)?;
    let cfg = engine.get_config().await;
    let fallback_qn = default_qn.unwrap_or(cfg.default_qn);

    let mut report = BatchRunReport {
        total_rules: rules.len(),
        pages_scanned: 0,
        clips_matched: 0,
        tasks_enqueued: 0,
        logs: Vec::new(),
    };

    for (idx, rule) in rules.iter().enumerate() {
        let qn = rule.qn.unwrap_or(fallback_qn);
        report.logs.push(format!(
            "[规则 #{}] 开始扫描: {} (起始页 {}, 目标清晰度 QN {})",
            idx + 1,
            rule.url,
            rule.start_page,
            qn
        ));

        let mut page = rule.start_page;
        let end_page = rule
            .start_page
            .saturating_add(rule.max_pages)
            .saturating_sub(1);

        while page <= end_page {
            report.pages_scanned += 1;
            let info = match engine.parse(&rule.url, page).await {
                Ok(v) => v,
                Err(e) => {
                    report.logs.push(format!("  [第 {page} 页] 解析失败: {e}"));
                    break;
                }
            };

            if info.clips.is_empty() {
                report
                    .logs
                    .push(format!("  [第 {page} 页] 无更多内容，停止。"));
                break;
            }

            let mut hit_stop = false;
            for clip in info.clips {
                let (is_stop, is_dl) = {
                    let repo_guard = engine.repo.read().await;
                    (
                        rule.should_stop(&clip, page, &repo_guard, qn),
                        rule.should_download(&clip, page, &repo_guard, qn),
                    )
                };

                if is_stop {
                    hit_stop = true;
                    if rule.include_bounds_bv && is_dl {
                        report.clips_matched += 1;
                        enqueue_batch_clip(
                            engine,
                            &clip,
                            qn,
                            default_mode,
                            resume_matching_paused,
                            &mut report,
                        )
                        .await;
                    }
                    report.logs.push(format!(
                        "  [第 {page} 页] 在 {} ({}) 命中停止条件，结束当前规则。",
                        clip.av_id, clip.title
                    ));
                    break;
                }

                if is_dl {
                    report.clips_matched += 1;
                    enqueue_batch_clip(
                        engine,
                        &clip,
                        qn,
                        default_mode,
                        resume_matching_paused,
                        &mut report,
                    )
                    .await;
                }
            }

            if hit_stop || !info.has_more {
                break;
            }
            page += 1;
        }
    }

    Ok(report)
}

pub const DEFAULT_BATCH_TEMPLATE: &str = r#"# BilibiliDown 批量规则配置示例（兼容原版 batchDownload.config）
# 每段以 [url:<链接>] 开头，同一行多个条件用逗号分隔表示 AND，多行表示 OR
# 支持字段: _ (:_, :downloaded), page (:, >, <), bv (:), avTitle (:, !), clipTitle (:, !), cTime (>, <), favTime (>, <)

# [url:https://space.bilibili.com/378034/video]
# start.page = 1
# max.pages = 3
# qn = 80
# stop.condition = _:downloaded
# stop.condition = page>2
# download.condition = avTitle:.*教程.*
# stop.bv.bounds = exclude
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloader::{DownloadManager, TestHooks};
    use crate::platform::DesktopPlatform;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn sample_clip() -> ClipInfo {
        ClipInfo {
            av_id: "BV1Yx411w777".into(),
            cid: 1001,
            av_title: "Rust 异步并发教程".into(),
            title: "第一讲".into(),
            page: 1,
            remark: 1,
            pic_preview: String::new(),
            up_name: "UP".into(),
            up_id: "1".into(),
            list_name: None,
            list_owner_name: None,
            list_owner_id: None,
            fav_time_ms: None,
            ctime_ms: Some(1_735_689_600_000), // 2025-01-01T00:00:00Z
            duration_sec: Some(60),
            available_qualities: vec![],
            links: BTreeMap::new(),
        }
    }

    #[test]
    fn parses_and_evaluates_batch_rules() {
        let text = r#"
            # test batch config
            [url:https://space.bilibili.com/123/video]
            start.page = 1
            max.pages = 5
            qn = 80
            stop.condition = page>2
            stop.condition = _:downloaded
            download.condition = avTitle:Rust, cTime>2024-06-01
            stop.bv.bounds = include
        "#;

        let rules = parse_batch_config(text).unwrap();
        assert_eq!(rules.len(), 1);
        let rule = &rules[0];
        assert_eq!(rule.url, "https://space.bilibili.com/123/video");
        assert_eq!(rule.qn, Some(80));
        assert!(rule.include_bounds_bv);

        let dir = tempdir().unwrap();
        let repo = DownloadRepo::open(dir.path().join("repo.config"), false).unwrap();
        let clip = sample_clip();

        assert!(!rule.should_stop(&clip, 1, &repo, 80));
        assert!(rule.should_stop(&clip, 3, &repo, 80));
        assert!(rule.should_download(&clip, 1, &repo, 80));

        repo.insert_and_save("BV1Yx411w777-80-p1").unwrap();
        assert!(rule.should_stop(&clip, 1, &repo, 80));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn enqueue_batch_clip_counts_resumed_and_skips_conflicts() {
        let dir = tempdir().unwrap();
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let save_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&save_dir).unwrap();
        let engine = BiliEngine::init_with_defaults(&config_dir, Some(&save_dir))
            .await
            .unwrap();
        let hooks = TestHooks {
            resolve_override: Some(Arc::new(|_c, _q, _f, _m| {
                Box::pin(async move {
                    std::future::pending::<()>().await;
                    unreachable!()
                })
            })),
            ..TestHooks::default()
        };
        let downloads = DownloadManager::new_with_platform(
            engine.client.clone(),
            engine.config.clone(),
            engine.repo.clone(),
            engine.history.clone(),
            2,
            Arc::new(DesktopPlatform),
        )
        .with_test_hooks(hooks);
        downloads
            .enable_persistence(engine.config.read().await.queue_file_path())
            .await
            .unwrap();
        let engine = BiliEngine {
            downloads,
            ..engine
        };

        let mut report = BatchRunReport {
            total_rules: 0,
            pages_scanned: 0,
            clips_matched: 0,
            tasks_enqueued: 0,
            logs: Vec::new(),
        };
        let clip = sample_clip();

        let snap1 = enqueue_batch_clip(&engine, &clip, 80, None, false, &mut report).await;
        assert_eq!(snap1.status, TaskStatus::Queued);
        assert_eq!(report.tasks_enqueued, 1);
        assert!(report
            .logs
            .last()
            .unwrap()
            .contains("+ 已加入队列: BV1Yx411w777 - 第一讲"));

        let conflict = enqueue_batch_clip(&engine, &clip, 80, None, false, &mut report).await;
        assert_eq!(conflict.status, TaskStatus::Failed);
        assert_eq!(
            report.tasks_enqueued, 1,
            "conflict must NOT increment tasks_enqueued"
        );
        let conflict_log = report.logs.last().unwrap();
        assert!(
            conflict_log.contains("! 跳过/冲突: BV1Yx411w777 - 第一讲"),
            "unexpected log: {conflict_log}"
        );
        assert!(
            conflict_log.contains("相同任务正在下载或已暂停"),
            "unexpected log: {conflict_log}"
        );

        assert!(engine.pause_task(&snap1.id).await);
        let paused = engine
            .list_tasks()
            .await
            .into_iter()
            .find(|t| t.id == snap1.id)
            .expect("paused task");
        assert_eq!(paused.status, TaskStatus::Paused);

        let resumed = enqueue_batch_clip(&engine, &clip, 80, None, true, &mut report).await;
        assert_eq!(resumed.id, snap1.id);
        assert_ne!(resumed.status, TaskStatus::Failed);
        assert_eq!(resumed.stage_label, "等待继续下载");
        assert_eq!(report.tasks_enqueued, 2);
        assert!(report
            .logs
            .last()
            .unwrap()
            .contains("+ 已继续队列任务: BV1Yx411w777 - 第一讲"));

        engine.cancel_all_tasks().await;
        engine.clear_finished_tasks().await;
        engine.cancel_all_tasks().await;
    }
}
