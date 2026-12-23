//! What BeeFile is doing in the background, for the Tasks page (Shift-T).
//!
//! Work in the window registers a `Task` here: copies, moves, uploads,
//! downloads, encryption, deletes, folder sizing. Jobs of the MCP server run
//! in their own `beefile --mcp` process; it writes them to a small JSON file
//! in the runtime folder, one per process, which the window reads. A cancel
//! asked for in the window is a file next to it that the server picks up.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Finished tasks stay listed this long, and at most this many.
const KEEP_FINISHED: Duration = Duration::from_secs(15 * 60);
const MAX_FINISHED: usize = 20;

static TASKS: LazyLock<Mutex<Vec<Arc<Task>>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// How a task is stopped.
#[derive(Clone)]
pub enum Stop {
    /// The one copy, move or transfer at a time: `fsops::request_cancel`.
    Global,
    /// Its own flag.
    Flag(Arc<AtomicBool>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum End {
    Done(String),
    Failed(String),
    Cancelled,
}

pub struct Task {
    pub id: u64,
    pub title: String,
    pub started: Instant,
    detail: Mutex<String>,
    stop: Mutex<Option<Stop>>,
    stopping: AtomicBool,
    /// Its progress is the window's running transfer (MEGA's, or encryption).
    follows: AtomicBool,
    end: Mutex<Option<(End, Instant)>>,
}

impl Task {
    pub fn follow_transfer(&self) {
        self.follows.store(true, Ordering::Relaxed);
    }

    pub fn follows_transfer(&self) -> bool {
        self.follows.load(Ordering::Relaxed)
    }

    pub fn set_detail(&self, detail: impl Into<String>) {
        *self.detail.lock().unwrap() = detail.into();
    }

    pub fn detail(&self) -> String {
        self.detail.lock().unwrap().clone()
    }

    pub fn set_stop(&self, stop: Option<Stop>) {
        *self.stop.lock().unwrap() = stop;
    }

    /// Running, with a way to stop it, and not already stopping.
    pub fn can_stop(&self) -> bool {
        self.is_running() && !self.is_stopping() && self.stop.lock().unwrap().is_some()
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    /// Ask the work to stop. It ends, cancelled, when it notices.
    pub fn stop(&self) {
        let Some(stop) = self.stop.lock().unwrap().clone() else {
            return;
        };
        self.stopping.store(true, Ordering::Relaxed);
        match stop {
            Stop::Global => crate::fsops::request_cancel(),
            Stop::Flag(flag) => flag.store(true, Ordering::Relaxed),
        }
    }

    pub fn is_running(&self) -> bool {
        self.end.lock().unwrap().is_none()
    }

    /// How it ended, and how long ago it started and ended.
    pub fn end(&self) -> Option<(End, Instant)> {
        self.end.lock().unwrap().clone()
    }

    /// Time it ran, or runs so far.
    pub fn elapsed(&self) -> Duration {
        match &*self.end.lock().unwrap() {
            Some((_, at)) => at.duration_since(self.started),
            None => self.started.elapsed(),
        }
    }

    /// Mark it finished. A second call changes nothing.
    pub fn finish(&self, end: End) {
        let mut slot = self.end.lock().unwrap();
        if slot.is_none() {
            *slot = Some((end, Instant::now()));
        }
    }

    /// Finish from a work result, the way `spawn_work` reports one.
    pub fn finish_with(&self, result: &Result<String, String>) {
        self.finish(match result {
            Ok(message) => End::Done(message.clone()),
            Err(err) if err == crate::fsops::CANCELLED => End::Cancelled,
            Err(err) => End::Failed(err.clone()),
        });
    }
}

/// Register a running task.
pub fn start(title: impl Into<String>) -> Arc<Task> {
    let task = Arc::new(Task {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        title: title.into(),
        started: Instant::now(),
        detail: Mutex::new(String::new()),
        stop: Mutex::new(None),
        stopping: AtomicBool::new(false),
        follows: AtomicBool::new(false),
        end: Mutex::new(None),
    });
    let mut tasks = TASKS.lock().unwrap();
    prune(&mut tasks);
    tasks.push(Arc::clone(&task));
    task
}

/// Running tasks first, oldest first; then finished ones, newest first.
pub fn list() -> Vec<Arc<Task>> {
    let mut tasks = TASKS.lock().unwrap();
    prune(&mut tasks);
    let mut running: Vec<Arc<Task>> = tasks.iter().filter(|t| t.is_running()).cloned().collect();
    running.sort_by_key(|t| t.started);
    let mut finished: Vec<Arc<Task>> = tasks.iter().filter(|t| !t.is_running()).cloned().collect();
    finished.sort_by_key(|t| std::cmp::Reverse(t.end().map(|(_, at)| at)));
    running.extend(finished);
    running
}

pub fn running_count() -> usize {
    TASKS.lock().unwrap().iter().filter(|t| t.is_running()).count()
}

/// Forget the finished tasks.
pub fn clear_finished() {
    TASKS.lock().unwrap().retain(|t| t.is_running());
}

fn prune(tasks: &mut Vec<Arc<Task>>) {
    tasks.retain(|t| match t.end() {
        Some((_, at)) => at.elapsed() < KEEP_FINISHED,
        None => true,
    });
    let finished = tasks.iter().filter(|t| !t.is_running()).count();
    if finished > MAX_FINISHED {
        let mut ends: Vec<Instant> = tasks.iter().filter_map(|t| t.end().map(|(_, at)| at)).collect();
        ends.sort();
        let cutoff = ends[finished - MAX_FINISHED];
        tasks.retain(|t| t.end().is_none_or(|(_, at)| at >= cutoff));
    }
}

// ---------------------------------------------------------------------------
// Jobs of other BeeFile processes (the MCP server)

/// A job as another process publishes it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Remote {
    /// The process that runs it; set by the reader from the file name.
    #[serde(default)]
    pub pid: u32,
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    /// running, cancelling, done, failed
    pub state: String,
    #[serde(default)]
    pub fraction: Option<f32>,
    /// Seconds since the Unix epoch.
    pub started: u64,
    #[serde(default)]
    pub ended: Option<u64>,
}

impl Remote {
    pub fn is_running(&self) -> bool {
        self.state == "running" || self.state == "cancelling"
    }
}

/// `$XDG_RUNTIME_DIR/beefile/tasks`, or a per-user folder in /tmp.
pub fn shared_dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| {
            // SAFETY: getuid has no preconditions.
            PathBuf::from(format!("/tmp/beefile-{}", unsafe { libc::getuid() }))
        });
    base.join("beefile").join("tasks")
}

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Unix time of an `Instant` in the past.
pub fn unix_at(at: Instant) -> u64 {
    unix_now().saturating_sub(at.elapsed().as_secs())
}

fn jobs_file(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.json"))
}

fn cancel_file(dir: &Path, pid: u32, id: &str) -> PathBuf {
    let safe: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    dir.join(format!("{pid}.{safe}.cancel"))
}

/// Write this process's jobs, or remove the file when there are none.
pub fn publish(jobs: &[Remote]) {
    publish_in(&shared_dir(), std::process::id(), jobs);
}

fn publish_in(dir: &Path, pid: u32, jobs: &[Remote]) {
    let file = jobs_file(dir, pid);
    if jobs.is_empty() {
        let _ = std::fs::remove_file(&file);
        return;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let Ok(text) = serde_json::to_string(jobs) else { return };
    let tmp = dir.join(format!(".{pid}.json.tmp"));
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, &file);
    }
}

/// Remove this process's file, at exit.
pub fn unpublish() {
    let _ = std::fs::remove_file(jobs_file(&shared_dir(), std::process::id()));
}

/// Jobs this process was asked to stop. Each request is taken once.
pub fn take_cancels(ids: &[String]) -> Vec<String> {
    let dir = shared_dir();
    let pid = std::process::id();
    ids.iter()
        .filter(|id| std::fs::remove_file(cancel_file(&dir, pid, id)).is_ok())
        .cloned()
        .collect()
}

/// Ask another process to stop one of its jobs.
pub fn request_remote_cancel(pid: u32, id: &str) -> Result<(), String> {
    let dir = shared_dir();
    std::fs::create_dir_all(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    let file = cancel_file(&dir, pid, id);
    std::fs::write(&file, b"").map_err(|err| format!("{}: {err}", file.display()))
}

/// The jobs of other live BeeFile processes. Files left by processes that
/// are gone are removed.
pub fn read_remote() -> Vec<Remote> {
    read_remote_in(&shared_dir(), std::process::id(), pid_alive)
}

fn read_remote_in(dir: &Path, own: u32, alive: impl Fn(u32) -> bool) -> Vec<Remote> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_suffix(".json").and_then(|p| p.parse::<u32>().ok()) else {
            // Cancel requests for processes that are gone.
            if let Some(pid) = name.split('.').next().and_then(|p| p.parse::<u32>().ok()) {
                if name.ends_with(".cancel") && !alive(pid) {
                    let _ = std::fs::remove_file(&path);
                }
            }
            continue;
        };
        if pid == own {
            continue;
        }
        if !alive(pid) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Ok(jobs) = serde_json::from_str::<Vec<Remote>>(&text) else { continue };
        out.extend(jobs.into_iter().map(|job| Remote { pid, ..job }));
    }
    out.sort_by(|a, b| b.is_running().cmp(&a.is_running()).then(a.started.cmp(&b.started)));
    out
}

/// A process with this pid runs BeeFile.
fn pid_alive(pid: u32) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|cmd| String::from_utf8_lossy(&cmd).contains("beefile"))
        .unwrap_or(false)
}

/// `3s`, `4m 05s`, `1h 02m`.
pub fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_once_and_list_order() {
        let a = start("first");
        let b = start("second");
        a.finish(End::Done("ok".into()));
        a.finish(End::Failed("late".into()));
        assert_eq!(a.end().map(|(end, _)| end), Some(End::Done("ok".into())));
        let listed = list();
        let pos = |t: &Arc<Task>| listed.iter().position(|x| x.id == t.id).unwrap();
        assert!(pos(&b) < pos(&a), "running tasks come first");
        b.finish_with(&Err(crate::fsops::CANCELLED.to_string()));
        assert_eq!(b.end().map(|(end, _)| end), Some(End::Cancelled));
    }

    #[test]
    fn stop_sets_flag() {
        let flag = Arc::new(AtomicBool::new(false));
        let task = start("sizing");
        assert!(!task.can_stop());
        task.set_stop(Some(Stop::Flag(Arc::clone(&flag))));
        assert!(task.can_stop());
        task.stop();
        assert!(flag.load(Ordering::Relaxed));
        assert!(!task.can_stop());
        task.finish(End::Cancelled);
    }

    #[test]
    fn remote_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let job = Remote {
            pid: 0,
            id: "scan-1".into(),
            title: "Scanning photos".into(),
            detail: "12 of 40".into(),
            state: "running".into(),
            fraction: Some(0.3),
            started: 100,
            ended: None,
        };
        publish_in(dir.path(), 4242, std::slice::from_ref(&job));
        publish_in(dir.path(), 4343, std::slice::from_ref(&job));
        let read = read_remote_in(dir.path(), 1, |pid| pid == 4242);
        assert_eq!(read, vec![Remote { pid: 4242, ..job.clone() }]);
        assert!(!dir.path().join("4343.json").exists(), "stale file removed");
        // Own file is not listed.
        assert!(read_remote_in(dir.path(), 4242, |_| true).is_empty());
        publish_in(dir.path(), 4242, &[]);
        assert!(!dir.path().join("4242.json").exists());
    }

    #[test]
    fn elapsed_text() {
        assert_eq!(format_elapsed(Duration::from_secs(5)), "5s");
        assert_eq!(format_elapsed(Duration::from_secs(245)), "4m 05s");
        assert_eq!(format_elapsed(Duration::from_secs(3720)), "1h 02m");
    }
}
