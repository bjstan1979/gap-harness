//! Sample only on explicit status requests, never on the TUI's list timer.
use super::*;

#[derive(Default)]
struct Snapshot {
    data: Value,
    cpu_us: u64,
    io: Option<(u64, u64)>,
    #[cfg(target_os = "linux")]
    members: Vec<(i32, u64)>,
}

pub(super) async fn sample(path: &Path, cancel: &mut watch::Receiver<bool>) -> Result<Value> {
    let Some(first) = snapshot(path) else {
        return Ok(json!({"available":false}));
    };
    let start = Instant::now();
    tokio::select! {
        _ = super::super::shell::cancelled(cancel) => anyhow::bail!("Stopped sampling job activity"),
        _ = tokio::time::sleep(Duration::from_millis(200)) => {}
    }
    let Some(mut last) = snapshot(path) else {
        return Ok(json!({"available":false}));
    };
    let elapsed = start.elapsed();
    last.data["sample_ms"] = json!(elapsed.as_millis());
    #[cfg(target_os = "linux")]
    if first.members != last.members {
        last.data["processes_changed"] = json!(true);
        return Ok(last.data);
    }
    if let Some(cpu) = last.cpu_us.checked_sub(first.cpu_us) {
        last.data["cpu_percent"] =
            json!((cpu as f64 / elapsed.as_secs_f64() / 1000.).round() / 10.);
    }
    if let (Some((r0, w0)), Some((r, w))) = (first.io, last.io) {
        last.data["read_bytes_delta"] = json!(r.checked_sub(r0));
        last.data["write_bytes_delta"] = json!(w.checked_sub(w0));
    }
    Ok(last.data)
}

#[cfg(target_os = "linux")]
fn snapshot(path: &Path) -> Option<Snapshot> {
    let sid = saved_session(path).ok()??;
    let mut snap = Snapshot::default();
    let mut states = std::collections::BTreeMap::new();
    let mut ticks = 0u64;
    let mut pages = 0u64;
    let mut totals = Some((0u64, 0u64));
    for pid in session_member_pids(path).ok()? {
        if pid.to_string() == sid {
            continue;
        } // Exclude the worker itself.
        let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
        let fields = std::str::from_utf8(stat.rsplit(|&b| b == b')').next()?)
            .ok()?
            .split_ascii_whitespace()
            .collect::<Vec<_>>();
        // Linux stat fields 3..24, after comm. Recheck session on PID reuse.
        if *fields.get(3)? != sid {
            return None;
        }
        let number = |i: usize| fields.get(i)?.parse::<u64>().ok();
        snap.members.push((pid, number(19)?));
        ticks += number(11)? + number(12)?;
        pages += number(21)?;
        let state = match fields[0] {
            "R" => "runnable",
            "S" => "sleeping",
            "D" => "uninterruptible",
            "T" | "t" => "stopped",
            _ => "other",
        };
        *states.entry(state).or_insert(0usize) += 1;
        totals = totals.and_then(|(read, write)| {
            let io = fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
            let counter = |name: &str| {
                io.lines()
                    .find_map(|line| line.strip_prefix(name))?
                    .trim()
                    .parse::<u64>()
                    .ok()
            };
            Some((
                read + counter("read_bytes:")?,
                write + counter("write_bytes:")?,
            ))
        });
    }
    if snap.members.is_empty() {
        return None;
    }
    snap.members.sort_unstable();
    // SAFETY: sysconf reads process-independent numeric limits.
    let (hz, page) = unsafe {
        (
            libc::sysconf(libc::_SC_CLK_TCK),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    if hz <= 0 || page <= 0 {
        return None;
    }
    snap.cpu_us = ticks.saturating_mul(1_000_000) / hz as u64;
    snap.io = totals;
    snap.data = json!({"processes":snap.members.len(),"states":states,"rss_sum_bytes":pages * page as u64,
        "live_cpu_ms":snap.cpu_us/1000,"io_source":"linux_storage"});
    Some(snap)
}

#[cfg(windows)]
fn snapshot(path: &Path) -> Option<Snapshot> {
    let name = format!("job-{}", path.file_name()?.to_str()?);
    let (info, peak) = super::super::win32_job::activity(&name)?;
    let cpu_us = (info.BasicInfo.TotalUserTime + info.BasicInfo.TotalKernelTime) as u64 / 10;
    Some(Snapshot {
        data: json!({"processes":info.BasicInfo.ActiveProcesses,"peak_job_memory_bytes":peak,
            "job_cpu_ms":cpu_us/1000,"io_source":"windows_job_io"}),
        cpu_us,
        io: Some((
            info.IoInfo.ReadTransferCount,
            info.IoInfo.WriteTransferCount,
        )),
    })
}

#[cfg(not(any(target_os = "linux", windows)))]
fn snapshot(_: &Path) -> Option<Snapshot> {
    None
}
