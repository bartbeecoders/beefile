//! MEGA cloud storage. Paths under `mega:` are MEGA's Cloud Drive:
//! `mega:` itself is its root and `mega:/Photos/a.jpg` a file in it. Such a
//! path never exists on disk, so local file calls fail on it rather than act.
//!
//! The MEGA client runs on its own tokio runtime. The whole file tree is kept
//! in memory after it loads, so listing a folder is a lookup. A background
//! task follows MEGA's change feed and keeps the tree current.
//!
//! The session (not the password) is kept in the desktop keyring through
//! `secret-tool`, so a later start resumes it without logging in again.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::RwLock;
use tokio_util::compat::TokioAsyncWriteCompatExt;

use crate::model::{Entry, Kind};

pub const ROOT: &str = "mega:";

/// Files at or under this size are downloaded for the preview pane.
pub const PREVIEW_LIMIT: u64 = 16 * 1024 * 1024;

pub fn root() -> PathBuf {
    PathBuf::from(ROOT)
}

pub fn is_remote(path: &Path) -> bool {
    path.as_os_str().as_bytes().starts_with(ROOT.as_bytes())
}

pub fn is_root(path: &Path) -> bool {
    path.as_os_str() == OsStr::new(ROOT) || path.as_os_str() == OsStr::new("mega:/")
}

/// Names below the root, in order.
fn names(path: &Path) -> Vec<String> {
    path.components()
        .skip(1)
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not connected. `saved` is true when the keyring holds a session.
    Off { saved: bool },
    Connecting,
    /// Logged in; the file tree is being read.
    Loading,
    Ready,
    /// The login needs a 2FA code.
    NeedsCode,
    Failed(String),
}

struct Shared {
    status: Mutex<Status>,
    client: Mutex<Option<Arc<mega::Client>>>,
    nodes: RwLock<Option<mega::Nodes>>,
    quota: Mutex<Option<(u64, u64)>>,
    /// Stops the change feed task of the current connection.
    stop: Mutex<Arc<AtomicBool>>,
    /// Told whenever the tree or the status changes.
    changed: async_channel::Sender<()>,
}

impl Shared {
    fn set_status(&self, status: Status) {
        *self.status.lock().unwrap() = status;
        self.bump();
    }

    fn bump(&self) {
        let _ = self.changed.try_send(());
    }
}

pub struct Mega {
    runtime: tokio::runtime::Runtime,
    shared: Arc<Shared>,
}

/// A file or folder in the tree, as much as the browser needs.
#[derive(Clone, Debug)]
pub struct Item {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

impl Mega {
    /// Starts the runtime. Nothing is sent to MEGA until `connect` or `login`.
    pub fn new() -> (Self, async_channel::Receiver<()>) {
        let (tx, rx) = async_channel::bounded(16);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("beefile-mega")
            .enable_all()
            .build()
            .expect("tokio runtime for MEGA");
        let saved = keyring_lookup().is_some();
        let shared = Arc::new(Shared {
            status: Mutex::new(Status::Off { saved }),
            client: Mutex::new(None),
            nodes: RwLock::new(None),
            quota: Mutex::new(None),
            stop: Mutex::new(Arc::new(AtomicBool::new(false))),
            changed: tx,
        });
        (Self { runtime, shared }, rx)
    }

    pub fn status(&self) -> Status {
        self.shared.status.lock().unwrap().clone()
    }

    /// (used, total) bytes.
    pub fn quota(&self) -> Option<(u64, u64)> {
        *self.shared.quota.lock().unwrap()
    }

    /// Resume the session saved in the keyring. False when there is none.
    pub fn connect(&self) -> bool {
        if matches!(
            self.status(),
            Status::Connecting | Status::Loading | Status::Ready
        ) {
            return true;
        }
        let Some(saved) = keyring_lookup() else {
            self.shared.set_status(Status::Off { saved: false });
            return false;
        };
        self.shared.set_status(Status::Connecting);
        let shared = Arc::clone(&self.shared);
        self.runtime.spawn(async move {
            let mut client = match new_client() {
                Ok(client) => client,
                Err(err) => return shared.set_status(Status::Failed(err)),
            };
            if let Err(err) = client.resume_session(saved.trim()).await {
                // A session MEGA no longer knows is of no use. Ask for a login.
                keyring_clear();
                return shared.set_status(Status::Failed(format!(
                    "The saved MEGA session ended ({}). Log in again.",
                    describe(&err)
                )));
            }
            finish_connect(shared, client).await;
        });
        true
    }

    /// Log in with a password, and save the session in the keyring.
    pub fn login(&self, email: String, password: String, code: Option<String>) {
        self.shared.set_status(Status::Connecting);
        let shared = Arc::clone(&self.shared);
        self.runtime.spawn(async move {
            let mut client = match new_client() {
                Ok(client) => client,
                Err(err) => return shared.set_status(Status::Failed(err)),
            };
            if let Err(err) = client.login(&email, &password, code.as_deref()).await {
                drop(password);
                if matches!(
                    err,
                    mega::Error::MegaError {
                        code: mega::ErrorCode::EMFAREQUIRED
                    }
                ) {
                    return shared.set_status(Status::NeedsCode);
                }
                return shared.set_status(Status::Failed(describe(&err)));
            }
            drop(password);
            match client.serialize_session().await {
                Ok(session) => {
                    if let Err(err) = keyring_store(&session) {
                        eprintln!("beefile: could not save the MEGA session: {err}");
                    }
                }
                Err(err) => eprintln!("beefile: could not save the MEGA session: {err}"),
            }
            finish_connect(shared, client).await;
        });
    }

    /// End the session on MEGA's side, forget it, and drop the tree.
    pub fn logout(&self) {
        self.shared
            .stop
            .lock()
            .unwrap()
            .store(true, Ordering::Relaxed);
        let client = self.shared.client.lock().unwrap().take();
        keyring_clear();
        *self.shared.quota.lock().unwrap() = None;
        let shared = Arc::clone(&self.shared);
        self.runtime.spawn(async move {
            *shared.nodes.write().await = None;
            if let Some(client) = client {
                if let Err(err) = client.end_session().await {
                    eprintln!("beefile: MEGA logout: {}", describe(&err));
                }
            }
            shared.set_status(Status::Off { saved: false });
        });
    }

    /// Read the whole file list again, for when it seems out of date.
    pub fn reload(&self) {
        let client = self.shared.client.lock().unwrap().clone();
        let Some(client) = client else { return };
        let shared = Arc::clone(&self.shared);
        self.runtime.spawn(async move {
            shared.set_status(Status::Loading);
            reload_tree(&shared, &client).await;
            shared.set_status(Status::Ready);
        });
    }

    /// The folder's contents, or None when the path is not a folder in the tree.
    pub fn list(&self, path: &Path) -> Option<Vec<Item>> {
        let guard = self.shared.nodes.blocking_read();
        let nodes = guard.as_ref()?;
        let node = resolve(nodes, path)?;
        if node.kind().is_file() {
            return None;
        }
        let base = if is_root(path) {
            root()
        } else {
            path.to_path_buf()
        };
        Some(
            children(nodes, node)
                .map(|child| item(&base, child))
                .collect(),
        )
    }

    pub fn stat(&self, path: &Path) -> Option<Item> {
        let guard = self.shared.nodes.blocking_read();
        let nodes = guard.as_ref()?;
        let node = resolve(nodes, path)?;
        let parent = path.parent().map(Path::to_path_buf).unwrap_or_else(root);
        Some(item(&parent, node))
    }

    /// The listing as browser entries, with folder sizes when `sizes` is set.
    pub fn entries(&self, path: &Path, sizes: bool) -> Option<Vec<Entry>> {
        let guard = self.shared.nodes.blocking_read();
        let nodes = guard.as_ref()?;
        let node = resolve(nodes, path)?;
        if node.kind().is_file() {
            return None;
        }
        let base = if is_root(path) {
            root()
        } else {
            path.to_path_buf()
        };
        Some(
            children(nodes, node)
                .map(|child| {
                    let is_dir = !child.kind().is_file();
                    Entry {
                        name: child.name().to_string(),
                        path: base.join(child.name()),
                        kind: if is_dir { Kind::Dir } else { Kind::File },
                        size: if !is_dir {
                            Some(child.size())
                        } else if sizes {
                            Some(subtree_bytes(nodes, child))
                        } else {
                            None
                        },
                        modified: modified(child),
                        link_target: None,
                    }
                })
                .collect(),
        )
    }

    /// Download one file to `dest`. Blocking: call it off the UI thread.
    pub fn download_file(&self, path: &Path, dest: &Path) -> Result<(), String> {
        let (client, node) = self.file_for(path)?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|err| format!("{}: {err}", parent.display()))?;
        }
        let dest = dest.to_path_buf();
        self.runtime.handle().block_on(async move {
            // Into a side file first, so a failed download leaves no half file.
            let partial = dest.with_extension("beefile-part");
            let file = tokio::fs::File::create(&partial)
                .await
                .map_err(|err| format!("{}: {err}", partial.display()))?;
            if let Err(err) = client.download_node(&node, file.compat_write()).await {
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(format!("Downloading {}: {}", node.name(), describe(&err)));
            }
            tokio::fs::rename(&partial, &dest)
                .await
                .map_err(|err| format!("{}: {err}", dest.display()))
        })
    }

    /// Copy files and folders from MEGA into the local folder `into`.
    /// Names already taken there are left alone. Blocking.
    pub fn download_into(&self, sources: &[PathBuf], into: &Path) -> Result<String, String> {
        let mut plan: Vec<(PathBuf, PathBuf)> = Vec::new();
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut skipped = 0usize;
        {
            let guard = self.shared.nodes.blocking_read();
            let nodes = guard.as_ref().ok_or("MEGA is not connected")?;
            for source in sources {
                let node = resolve(nodes, source)
                    .ok_or_else(|| format!("Not on MEGA: {}", source.display()))?;
                let target = into.join(node.name());
                if target.exists() {
                    skipped += 1;
                    continue;
                }
                collect(nodes, node, source.clone(), target, &mut plan, &mut dirs);
            }
        }
        for dir in &dirs {
            std::fs::create_dir_all(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
        }
        let total = plan.len();
        for (remote, local) in plan {
            self.download_file(&remote, &local)?;
        }
        let mut message = format!(
            "Downloaded {total} {} from MEGA",
            if total == 1 { "file" } else { "files" }
        );
        if skipped > 0 {
            message.push_str(&format!(", {skipped} skipped: name already taken"));
        }
        Ok(message)
    }

    fn file_for(&self, path: &Path) -> Result<(Arc<mega::Client>, mega::Node), String> {
        let client = self
            .shared
            .client
            .lock()
            .unwrap()
            .clone()
            .ok_or("MEGA is not connected")?;
        let guard = self.shared.nodes.blocking_read();
        let nodes = guard.as_ref().ok_or("MEGA is not connected")?;
        let node = resolve(nodes, path).ok_or_else(|| format!("Not on MEGA: {}", path.display()))?;
        if !node.kind().is_file() {
            return Err(format!("{} is a folder", node.name()));
        }
        Ok((client, node.clone()))
    }
}

fn new_client() -> Result<mega::Client, String> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .build()
        .map_err(|err| err.to_string())?;
    mega::Client::builder()
        .timeout(None)
        .build(http)
        .map_err(|err| err.to_string())
}

/// Read the tree and quota, then follow the change feed until logout.
async fn finish_connect(shared: Arc<Shared>, client: mega::Client) {
    shared.set_status(Status::Loading);
    let client = Arc::new(client);
    if let Ok(quota) = client.get_storage_quotas().await {
        *shared.quota.lock().unwrap() = Some((quota.memory_used, quota.memory_total));
    }
    let nodes = match client.fetch_own_nodes().await {
        Ok(nodes) => nodes,
        Err(err) => {
            return shared.set_status(Status::Failed(format!(
                "Reading the MEGA file list: {}",
                describe(&err)
            )))
        }
    };
    *shared.nodes.write().await = Some(nodes);
    *shared.client.lock().unwrap() = Some(Arc::clone(&client));
    let stop = Arc::new(AtomicBool::new(false));
    *shared.stop.lock().unwrap() = Arc::clone(&stop);
    shared.set_status(Status::Ready);
    follow_changes(shared, client, stop).await;
}

/// Apply MEGA's change feed to the tree. On a gap in the feed, read the whole
/// tree again.
async fn follow_changes(shared: Arc<Shared>, client: Arc<mega::Client>, stop: Arc<AtomicBool>) {
    let mut failures = 0u32;
    while !stop.load(Ordering::Relaxed) {
        // The long wait holds no lock, so browsing and reloads never queue
        // behind it. Only reading the ready batch takes the read lock.
        let cursor = {
            let guard = shared.nodes.read().await;
            let Some(nodes) = guard.as_ref() else { return };
            nodes.event_cursor().to_string()
        };
        let waited = client.wait_for_events(&cursor).await;
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let batch = match waited {
            Ok(()) => {
                let guard = shared.nodes.read().await;
                let Some(nodes) = guard.as_ref() else { return };
                client.wait_events(nodes).await
            }
            Err(err) => Err(err),
        };
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match batch {
            Ok(batch) => {
                failures = 0;
                let applied = {
                    let mut guard = shared.nodes.write().await;
                    match guard.as_mut() {
                        Some(nodes) => nodes.apply_events(batch).is_ok(),
                        None => return,
                    }
                };
                if !applied {
                    reload_tree(&shared, &client).await;
                }
                if let Ok(quota) = client.get_storage_quotas().await {
                    *shared.quota.lock().unwrap() = Some((quota.memory_used, quota.memory_total));
                }
                shared.bump();
            }
            Err(err) => {
                failures += 1;
                if failures >= 3 {
                    reload_tree(&shared, &client).await;
                    failures = 0;
                }
                eprintln!("beefile: MEGA change feed: {}", describe(&err));
                tokio::time::sleep(Duration::from_secs(5 * u64::from(failures.max(1)))).await;
            }
        }
    }
}

async fn reload_tree(shared: &Shared, client: &mega::Client) {
    if let Ok(nodes) = client.fetch_own_nodes().await {
        *shared.nodes.write().await = Some(nodes);
        shared.bump();
    }
}

/// The node at a `mega:` path. With two items of the same name in a folder,
/// the first one wins.
fn resolve<'a>(nodes: &'a mega::Nodes, path: &Path) -> Option<&'a mega::Node> {
    if !is_remote(path) {
        return None;
    }
    let mut node = nodes.cloud_drive()?;
    for name in names(path) {
        node = children(nodes, node).find(|child| child.name() == name)?;
    }
    Some(node)
}

fn children<'a>(
    nodes: &'a mega::Nodes,
    node: &'a mega::Node,
) -> impl Iterator<Item = &'a mega::Node> + 'a {
    node.children()
        .iter()
        .filter_map(|handle| nodes.get_node_by_handle(handle))
}

fn subtree_bytes(nodes: &mega::Nodes, node: &mega::Node) -> u64 {
    let mut total = 0;
    let mut stack = vec![node];
    let mut seen = HashSet::new();
    while let Some(node) = stack.pop() {
        if !seen.insert(node.handle()) {
            continue;
        }
        if node.kind().is_file() {
            total += node.size();
        } else {
            stack.extend(children(nodes, node));
        }
    }
    total
}

fn collect(
    nodes: &mega::Nodes,
    node: &mega::Node,
    remote: PathBuf,
    local: PathBuf,
    plan: &mut Vec<(PathBuf, PathBuf)>,
    dirs: &mut Vec<PathBuf>,
) {
    if node.kind().is_file() {
        plan.push((remote, local));
        return;
    }
    dirs.push(local.clone());
    for child in children(nodes, node) {
        collect(
            nodes,
            child,
            remote.join(child.name()),
            local.join(child.name()),
            plan,
            dirs,
        );
    }
}

fn item(parent: &Path, node: &mega::Node) -> Item {
    Item {
        path: parent.join(node.name()),
        name: node.name().to_string(),
        is_dir: !node.kind().is_file(),
        size: node.size(),
    }
}

fn modified(node: &mega::Node) -> Option<SystemTime> {
    let at = node.modified_at().or_else(|| node.created_at())?;
    let secs = u64::try_from(at.timestamp()).ok()?;
    Some(UNIX_EPOCH + Duration::from_secs(secs))
}

/// MEGA's error codes in words, for the ones a user can act on.
fn describe(err: &mega::Error) -> String {
    use mega::ErrorCode;
    match err {
        mega::Error::MegaError { code } => match code {
            ErrorCode::ENOENT => "wrong email or password".into(),
            ErrorCode::EBLOCKED => {
                "MEGA has blocked this login for now (often after many logins). \
                 Log in at mega.nz and check your email."
                    .into()
            }
            ErrorCode::ESID => "the session is no longer valid".into(),
            ErrorCode::EMFAREQUIRED => "a 2FA code is needed".into(),
            other => format!("MEGA error {other}"),
        },
        mega::Error::MaxRetriesReached => "MEGA did not answer (no network?)".into(),
        other => other.to_string(),
    }
}

/// Where downloaded copies of MEGA files go for preview and opening.
pub fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| crate::fsops::home_dir().join(".cache"))
        .join("beefile")
        .join("mega")
}

/// The cache file for a MEGA path. The folder part keeps two files of the
/// same name in different folders apart.
pub fn cache_path(path: &Path) -> PathBuf {
    let mut out = cache_dir();
    for name in names(path) {
        out.push(name);
    }
    out
}

const KEYRING_ATTRS: [&str; 4] = ["application", "beefile", "service", "mega"];

fn keyring_lookup() -> Option<String> {
    let out = Command::new("secret-tool")
        .arg("lookup")
        .args(KEYRING_ATTRS)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    (out.status.success() && !text.trim().is_empty()).then_some(text)
}

fn keyring_store(session: &str) -> Result<(), String> {
    let mut child = Command::new("secret-tool")
        .args(["store", "--label", "BeeFile MEGA session"])
        .args(KEYRING_ATTRS)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("secret-tool: {err}"))?;
    child
        .stdin
        .take()
        .ok_or("secret-tool: no stdin")?
        .write_all(session.as_bytes())
        .map_err(|err| format!("secret-tool: {err}"))?;
    let out = child
        .wait_with_output()
        .map_err(|err| format!("secret-tool: {err}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn keyring_clear() {
    let _ = Command::new("secret-tool")
        .arg("clear")
        .args(KEYRING_ATTRS)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mega_paths() {
        assert!(is_remote(Path::new("mega:")));
        assert!(is_remote(Path::new("mega:/Photos/a.jpg")));
        assert!(!is_remote(Path::new("/home/me/mega:")));
        assert!(is_root(Path::new("mega:")));
        assert!(!is_root(Path::new("mega:/Photos")));
        assert_eq!(root().join("Photos"), PathBuf::from("mega:/Photos"));
        assert_eq!(Path::new("mega:/Photos").parent(), Some(Path::new("mega:")));
        assert_eq!(names(Path::new("mega:/Photos/2024/a.jpg")), ["Photos", "2024", "a.jpg"]);
        assert!(names(Path::new("mega:")).is_empty());
        assert!(cache_path(Path::new("mega:/Photos/a.jpg")).ends_with("beefile/mega/Photos/a.jpg"));
    }
}
