//! Persistence helpers for strategy run logs.

use crate::error::VulcanError;
use crate::strategy::types::{
    StrategyControlRequest, StrategyRunLedger, StrategyRunReport, StrategyRunSummary, StrategyTick,
};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

pub fn default_strategy_runs_dir(vulcan_dir: &Path) -> PathBuf {
    vulcan_dir.join("strategy-runs")
}

pub fn run_log_path(runs_dir: &Path, run_id: &str) -> PathBuf {
    runs_dir.join(format!("{run_id}.jsonl"))
}

pub fn run_summary_path(runs_dir: &Path, run_id: &str) -> PathBuf {
    runs_dir.join(format!("{run_id}.summary.json"))
}

pub fn run_ledger_path(runs_dir: &Path, run_id: &str) -> PathBuf {
    runs_dir.join(format!("{run_id}.ledger.json"))
}

pub fn run_control_path(runs_dir: &Path, run_id: &str) -> PathBuf {
    runs_dir.join(format!("{run_id}.control.json"))
}

pub fn run_lock_path(runs_dir: &Path, run_id: &str) -> PathBuf {
    runs_dir.join(format!("{run_id}.lock"))
}

pub fn write_tick(runs_dir: &Path, tick: &StrategyTick) -> Result<(), VulcanError> {
    fs::create_dir_all(runs_dir)
        .map_err(|e| VulcanError::io("STRATEGY_RUN_DIR_FAILED", e.to_string()))?;
    let path = run_log_path(runs_dir, &tick.run_id);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| VulcanError::io("STRATEGY_RUN_LOG_OPEN_FAILED", e.to_string()))?;
    let line = serde_json::to_string(tick)
        .map_err(|e| VulcanError::internal("STRATEGY_TICK_SERIALIZE_FAILED", e.to_string()))?;
    writeln!(file, "{line}")
        .map_err(|e| VulcanError::io("STRATEGY_RUN_LOG_WRITE_FAILED", e.to_string()))?;
    set_private_permissions(&path);
    Ok(())
}

pub fn write_run_report(runs_dir: &Path, report: &StrategyRunReport) -> Result<(), VulcanError> {
    fs::create_dir_all(runs_dir)
        .map_err(|e| VulcanError::io("STRATEGY_RUN_DIR_FAILED", e.to_string()))?;
    let path = run_summary_path(runs_dir, &report.run_id);
    let text = serde_json::to_string_pretty(report)
        .map_err(|e| VulcanError::internal("STRATEGY_REPORT_SERIALIZE_FAILED", e.to_string()))?;
    fs::write(&path, text)
        .map_err(|e| VulcanError::io("STRATEGY_REPORT_WRITE_FAILED", e.to_string()))?;
    set_private_permissions(&path);
    Ok(())
}

pub fn write_run_ledger(runs_dir: &Path, ledger: &StrategyRunLedger) -> Result<(), VulcanError> {
    fs::create_dir_all(runs_dir)
        .map_err(|e| VulcanError::io("STRATEGY_RUN_DIR_FAILED", e.to_string()))?;
    let path = run_ledger_path(runs_dir, &ledger.run_id);
    let text = serde_json::to_string_pretty(ledger)
        .map_err(|e| VulcanError::internal("STRATEGY_LEDGER_SERIALIZE_FAILED", e.to_string()))?;
    fs::write(&path, text)
        .map_err(|e| VulcanError::io("STRATEGY_LEDGER_WRITE_FAILED", e.to_string()))?;
    set_private_permissions(&path);
    Ok(())
}

pub fn write_control_request(
    runs_dir: &Path,
    run_id: &str,
    request: &StrategyControlRequest,
) -> Result<(), VulcanError> {
    fs::create_dir_all(runs_dir)
        .map_err(|e| VulcanError::io("STRATEGY_RUN_DIR_FAILED", e.to_string()))?;
    let path = run_control_path(runs_dir, run_id);
    let text = serde_json::to_string_pretty(request)
        .map_err(|e| VulcanError::internal("STRATEGY_CONTROL_SERIALIZE_FAILED", e.to_string()))?;
    fs::write(&path, text)
        .map_err(|e| VulcanError::io("STRATEGY_CONTROL_WRITE_FAILED", e.to_string()))?;
    set_private_permissions(&path);
    Ok(())
}

pub fn read_control_request(
    runs_dir: &Path,
    run_id: &str,
) -> Result<Option<StrategyControlRequest>, VulcanError> {
    let path = run_control_path(runs_dir, run_id);
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(&path)
        .map_err(|e| VulcanError::io("STRATEGY_CONTROL_READ_FAILED", e.to_string()))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| VulcanError::io("STRATEGY_CONTROL_PARSE_FAILED", e.to_string()))
}

pub fn clear_control_request(runs_dir: &Path, run_id: &str) -> Result<(), VulcanError> {
    let path = run_control_path(runs_dir, run_id);
    if path.exists() {
        fs::remove_file(&path)
            .map_err(|e| VulcanError::io("STRATEGY_CONTROL_CLEAR_FAILED", e.to_string()))?;
    }
    Ok(())
}

pub fn load_run_ledger(runs_dir: &Path, run_id: &str) -> Result<StrategyRunLedger, VulcanError> {
    let path = run_ledger_path(runs_dir, run_id);
    let text = fs::read_to_string(&path)
        .map_err(|e| VulcanError::io("STRATEGY_LEDGER_READ_FAILED", e.to_string()))?;
    serde_json::from_str(&text)
        .map_err(|e| VulcanError::io("STRATEGY_LEDGER_PARSE_FAILED", e.to_string()))
}

pub fn load_run_report(runs_dir: &Path, run_id: &str) -> Result<StrategyRunReport, VulcanError> {
    let path = run_summary_path(runs_dir, run_id);
    let text = fs::read_to_string(&path)
        .map_err(|e| VulcanError::io("STRATEGY_REPORT_READ_FAILED", e.to_string()))?;
    serde_json::from_str(&text)
        .map_err(|e| VulcanError::io("STRATEGY_REPORT_PARSE_FAILED", e.to_string()))
}

pub fn read_run_ticks(runs_dir: &Path, run_id: &str) -> Result<Vec<StrategyTick>, VulcanError> {
    let path = run_log_path(runs_dir, run_id);
    let file = File::open(&path)
        .map_err(|e| VulcanError::io("STRATEGY_RUN_LOG_READ_FAILED", e.to_string()))?;
    let reader = BufReader::new(file);
    let mut ticks = Vec::new();
    for line in reader.lines() {
        let line =
            line.map_err(|e| VulcanError::io("STRATEGY_RUN_LOG_READ_FAILED", e.to_string()))?;
        if line.trim().is_empty() {
            continue;
        }
        let tick = serde_json::from_str(&line)
            .map_err(|e| VulcanError::io("STRATEGY_RUN_LOG_PARSE_FAILED", e.to_string()))?;
        ticks.push(tick);
    }
    Ok(ticks)
}

pub fn list_run_summaries(
    runs_dir: &Path,
    limit: usize,
) -> Result<Vec<StrategyRunSummary>, VulcanError> {
    if !runs_dir.exists() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(runs_dir)
        .map_err(|e| VulcanError::io("STRATEGY_RUN_DIR_READ_FAILED", e.to_string()))?
    {
        let entry =
            entry.map_err(|e| VulcanError::io("STRATEGY_RUN_DIR_READ_FAILED", e.to_string()))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if !path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.ends_with(".summary.json"))
            .unwrap_or(false)
        {
            continue;
        }
        let text = fs::read_to_string(&path)
            .map_err(|e| VulcanError::io("STRATEGY_REPORT_READ_FAILED", e.to_string()))?;
        let report: StrategyRunReport = serde_json::from_str(&text)
            .map_err(|e| VulcanError::io("STRATEGY_REPORT_PARSE_FAILED", e.to_string()))?;
        entries.push(report.summary);
    }
    entries.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    entries.truncate(limit);
    Ok(entries)
}

/// Exclusive local runner lock for one strategy run, held as an OS advisory
/// lock on an open handle for the runner's lifetime. The OS releases it when
/// the handle closes (drop or process exit), so a stalled runner keeps it and
/// a crashed one gives it up. The lock file itself is never removed: removing
/// it could unlink a file another runner has since locked.
#[derive(Debug)]
pub(crate) struct StrategyRunLock {
    file: File,
}

impl StrategyRunLock {
    pub(crate) fn acquire(runs_dir: &Path, run_id: &str) -> Result<Self, VulcanError> {
        fs::create_dir_all(runs_dir)
            .map_err(|e| VulcanError::io("STRATEGY_RUN_DIR_FAILED", e.to_string()))?;
        let path = run_lock_path(runs_dir, run_id);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| VulcanError::io("STRATEGY_LOCK_CREATE_FAILED", e.to_string()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(VulcanError::validation(
                    "STRATEGY_RUN_LOCKED",
                    format!(
                        "strategy run {run_id} already has an active local runner; stop that process before resuming"
                    ),
                ));
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(VulcanError::io(
                    "STRATEGY_LOCK_CREATE_FAILED",
                    e.to_string(),
                ));
            }
        }
        set_private_permissions(&path);
        if let Some(legacy_pid) = active_legacy_lock_pid(&file) {
            return Err(VulcanError::validation(
                "STRATEGY_RUN_LOCKED",
                format!(
                    "strategy run {run_id} has a legacy pre-0.7.0 lock owned by live pid {legacy_pid}; stop that process before resuming"
                ),
            ));
        }
        let lock = Self { file };
        lock.write_heartbeat("started_at")
            .map_err(|e| VulcanError::io("STRATEGY_LOCK_WRITE_FAILED", e.to_string()))?;
        Ok(lock)
    }

    /// Record a heartbeat through the locked handle, for status displays.
    pub(crate) fn touch(&self) {
        let _ = self.write_heartbeat("updated_at");
    }

    fn write_heartbeat(&self, label: &str) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom};
        let mut file = &self.file;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        writeln!(
            file,
            "flock=1\npid={}\n{label}={}",
            std::process::id(),
            chrono::Utc::now().to_rfc3339()
        )
    }
}

impl Drop for StrategyRunLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Whether some runner currently holds the run's lock. Probes with a
/// non-blocking lock attempt on a separate handle and releases it at once.
pub(crate) fn run_lock_is_held(runs_dir: &Path, run_id: &str) -> bool {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .open(run_lock_path(runs_dir, run_id))
    else {
        return false;
    };
    match file.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => true,
        Ok(()) => {
            let legacy_held = active_legacy_lock_pid(&file).is_some();
            let _ = file.unlock();
            legacy_held
        }
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

/// Detect a lock file written by a pre-0.7.0 runner (which used `create_new`
/// without an OS advisory lock and did not write `flock=1`) whose PID is still
/// alive, so an upgraded CLI refuses to resume a grid while an older runner is
/// still maintaining it.
fn active_legacy_lock_pid(mut file: &File) -> Option<u32> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut contents = String::new();
    file.read_to_string(&mut contents).ok()?;
    if contents.trim().is_empty() || contents.lines().any(|line| line.trim() == "flock=1") {
        return None;
    }
    let pid = contents
        .lines()
        .find_map(|line| line.trim().strip_prefix("pid="))?
        .parse::<u32>()
        .ok()?;
    legacy_pid_is_alive(pid).then_some(pid)
}

#[cfg(unix)]
fn legacy_pid_is_alive(pid: u32) -> bool {
    let Ok(pid) = std::ffi::c_int::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    extern "C" {
        fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
    }
    let ret = unsafe { kill(pid, 0) };
    if ret == 0 {
        return true;
    }
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
}

#[cfg(not(unix))]
fn legacy_pid_is_alive(_pid: u32) -> bool {
    // Fail closed on non-Unix platforms if a pre-0.7.0 lock file is present.
    true
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_lock_is_exclusive_until_dropped_and_leaves_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = StrategyRunLock::acquire(dir.path(), "run").unwrap();
        assert!(run_lock_is_held(dir.path(), "run"));
        let err = StrategyRunLock::acquire(dir.path(), "run").unwrap_err();
        assert_eq!(err.code, "STRATEGY_RUN_LOCKED");

        // A heartbeat must not release or replace the held lock.
        first.touch();
        assert!(StrategyRunLock::acquire(dir.path(), "run").is_err());

        drop(first);
        assert!(run_lock_path(dir.path(), "run").exists());
        // Another test thread's fork can briefly share this lock's open file
        // description until its exec closes it, so allow a short release lag.
        let released = (0..100).any(|_| {
            let free = !run_lock_is_held(dir.path(), "run");
            if !free {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            free
        });
        assert!(released, "dropping the lock must release it");
        let second = StrategyRunLock::acquire(dir.path(), "run").unwrap();
        assert!(StrategyRunLock::acquire(dir.path(), "run").is_err());
        drop(second);
    }

    #[test]
    fn run_lock_held_by_another_process_blocks_acquire_until_it_exits() {
        let dir = tempfile::tempdir().unwrap();
        let path = run_lock_path(dir.path(), "run");
        fs::write(&path, "").unwrap();
        // `flock(1)` is not on macOS, so hold the lock from a child Python.
        let script = "import fcntl,sys,time\nf=open(sys.argv[1],'r+')\nfcntl.flock(f,fcntl.LOCK_EX)\nprint('locked',flush=True)\ntime.sleep(30)\n";
        let Ok(mut child) = std::process::Command::new("python3")
            .args(["-c", script])
            .arg(&path)
            .stdout(std::process::Stdio::piped())
            .spawn()
        else {
            eprintln!("python3 unavailable; skipping cross-process lock test");
            return;
        };
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "locked");

        let err = StrategyRunLock::acquire(dir.path(), "run").unwrap_err();
        assert_eq!(err.code, "STRATEGY_RUN_LOCKED");
        assert!(run_lock_is_held(dir.path(), "run"));

        child.kill().unwrap();
        child.wait().unwrap();
        assert!(StrategyRunLock::acquire(dir.path(), "run").is_ok());
    }

    #[test]
    fn legacy_lock_file_with_live_pid_blocks_acquire_and_dead_pid_is_upgraded() {
        let dir = tempfile::tempdir().unwrap();
        let live_path = run_lock_path(dir.path(), "legacy-live");
        // Pre-0.7.0 format: no `flock=1` marker, owned by a live PID (our own process).
        fs::write(
            &live_path,
            format!(
                "pid={}\nstarted_at=2026-01-01T00:00:00Z\n",
                std::process::id()
            ),
        )
        .unwrap();

        assert!(run_lock_is_held(dir.path(), "legacy-live"));
        let err = StrategyRunLock::acquire(dir.path(), "legacy-live").unwrap_err();
        assert_eq!(err.code, "STRATEGY_RUN_LOCKED");

        // Dead/non-existent PID: upgraded runner takes over and writes `flock=1`.
        let dead_path = run_lock_path(dir.path(), "legacy-dead");
        fs::write(
            &dead_path,
            "pid=99999999\nstarted_at=2026-01-01T00:00:00Z\n",
        )
        .unwrap();
        assert!(!run_lock_is_held(dir.path(), "legacy-dead"));
        let lock = StrategyRunLock::acquire(dir.path(), "legacy-dead").unwrap();
        let contents = fs::read_to_string(&dead_path).unwrap();
        assert!(contents.lines().any(|line| line.trim() == "flock=1"));
        drop(lock);
    }
}
