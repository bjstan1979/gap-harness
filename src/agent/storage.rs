//! Lightweight cleanup of expired finished background job directories.
//! Conversations themselves are never removed.

use anyhow::{Context, Result, ensure};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_secs(86_400);
const DEFAULT_JOB_RETENTION_DAYS: f64 = 7.0;
const STAMP: &str = ".last-job-prune";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub jobs: usize,
    pub freed: u64,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "removed {} expired job(s), freed {:.1} MB",
            self.jobs,
            self.freed as f64 / 1e6
        )
    }
}

fn job_retention_from_env() -> Result<Option<Duration>> {
    let Ok(raw) = std::env::var("GAP_JOB_RETENTION_DAYS") else {
        return Ok(Some(DAY.mul_f64(DEFAULT_JOB_RETENTION_DAYS)));
    };
    let days: f64 = raw
        .trim()
        .parse()
        .with_context(|| format!("Invalid GAP_JOB_RETENTION_DAYS={raw}"))?;
    ensure!(
        days.is_finite() && (0.0..=1e6).contains(&days),
        "Invalid GAP_JOB_RETENTION_DAYS={raw}"
    );
    Ok((days > 0.0).then(|| DAY.mul_f64(days)))
}

fn base_dir() -> Result<PathBuf> {
    Ok(crate::agent::home_dir()
        .context("Could not determine home directory")?
        .join(".gap-harness"))
}

/// Once a day, when a process ends. Never affects the outcome of a run.
pub fn prune_if_due() -> Option<String> {
    let base = base_dir().ok()?;
    let stamp = base.join(STAMP);
    let recent = fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < DAY));
    if recent {
        return None;
    }
    let retention = job_retention_from_env().ok()??;
    let report = prune_jobs(&base.join("sessions"), retention, SystemTime::now()).ok()?;
    let _ = fs::write(&stamp, []);
    (report.jobs > 0).then(|| format!("[storage] {report}"))
}

/// `--prune`: clean expired job logs now and print a summary.
pub fn prune_now() -> Result<String> {
    let Some(retention) = job_retention_from_env()? else {
        return Ok("Nothing done: job cleanup is turned off (GAP_JOB_RETENTION_DAYS=0).".into());
    };
    let base = base_dir()?;
    let report = prune_jobs(&base.join("sessions"), retention, SystemTime::now())?;
    let _ = fs::write(base.join(STAMP), []);
    Ok(report.to_string())
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            total = total.saturating_add(dir_size(&entry.path()));
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn prune_jobs(sessions_root: &Path, retention: Duration, now: SystemTime) -> Result<Report> {
    let mut report = Report::default();
    if !sessions_root.is_dir() {
        return Ok(report);
    }
    let cutoff = now.checked_sub(retention).unwrap_or(SystemTime::UNIX_EPOCH);
    for ws in fs::read_dir(sessions_root)?.flatten() {
        if !ws.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        for item in fs::read_dir(ws.path())?.flatten() {
            let path = item.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jobs") || !path.is_dir() {
                continue;
            }
            for job in fs::read_dir(&path)?.flatten() {
                let job_path = job.path();
                if !job_path.is_dir()
                    || uuid::Uuid::parse_str(&job.file_name().to_string_lossy()).is_err()
                {
                    continue;
                }
                let Ok(true) = super::jobs::is_inactive_dir(&job_path) else {
                    continue;
                };
                let modified = fs::metadata(job_path.join("status.json"))
                    .and_then(|m| m.modified())
                    .unwrap_or(now);
                if modified <= cutoff {
                    let bytes = dir_size(&job_path);
                    if fs::remove_dir_all(&job_path).is_ok() {
                        report.jobs += 1;
                        report.freed = report.freed.saturating_add(bytes);
                    }
                }
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prunes_only_expired_inactive_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path().join("sessions/ws/s.jobs");
        let id = uuid::Uuid::new_v4().to_string();
        let job = jobs.join(&id);
        fs::create_dir_all(&job).unwrap();
        fs::write(
            job.join("status.json"),
            br#"{"id":"x","status":"completed","exit_code":0}"#,
        )
        .unwrap();
        fs::write(job.join("output.log"), b"hello world").unwrap();

        let report = prune_jobs(
            &dir.path().join("sessions"),
            Duration::from_secs(0),
            SystemTime::now() + Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(report.jobs, 1);
        assert!(report.freed > 0);
        assert!(!job.exists());
    }
}
