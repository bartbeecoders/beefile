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

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::RwLock;
use tokio_util::compat::TokioAsyncWriteCompatExt;

use crate::model::{Entry, Kind};
use crate::names::{self, NameKey};

pub const ROOT: &str = "mega:";

/// The shortest time between two file list reads asked for by hand.
const RELOAD_GAP: Duration = Duration::from_secs(120);

/// What `Mega::reload` did.
pub enum Reload {
    Started,
    /// One ran recently; this long until the next may.
    TooSoon(Duration),
    NotConnected,
}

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
    /// Goes up with every change, so an operation can wait to see its result.
    version: AtomicU64,
    /// The transfer running now, for the status bar.
    progress: Mutex<Option<Arc<Progress>>>,
    /// When the tree was last written to the cache.
    cache_saved: Mutex<Option<Instant>>,
    /// When the file list was last read again from the menu.
    manual_reload: Mutex<Option<Instant>>,
    /// MEGA answered EBLOCKED: send nothing more.
    blocked: AtomicBool,
    /// Folders and files made by this process that the change feed may not
    /// have brought into the tree yet: path → handle.
    made: Mutex<HashMap<PathBuf, String>>,
    /// The key that reads and writes scrambled names, once derived.
    names: Mutex<Option<Arc<NameKey>>>,
    /// Deriving it was tried with the password saved then.
    names_tried: AtomicBool,
    /// The key is in the keyring (it came from there, or was put there).
    names_kept: AtomicBool,
    names_bytes: Mutex<Option<[u8; 32]>>,
    /// Folders in `made` that were given a scrambled name.
    made_scrambled: Mutex<HashSet<PathBuf>>,
}

impl Shared {
    fn set_status(&self, status: Status) {
        *self.status.lock().unwrap() = status;
        self.bump();
    }

    fn bump(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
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
    pub modified: Option<SystemTime>,
    /// MEGA's description ("des") and tags ("t"), as MEGA's apps show them.
    pub description: Option<String>,
    pub tags: Vec<String>,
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
            version: AtomicU64::new(0),
            progress: Mutex::new(None),
            cache_saved: Mutex::new(None),
            manual_reload: Mutex::new(None),
            blocked: AtomicBool::new(false),
            made: Mutex::new(HashMap::new()),
            names: Mutex::new(None),
            names_tried: AtomicBool::new(false),
            names_kept: AtomicBool::new(false),
            names_bytes: Mutex::new(None),
            made_scrambled: Mutex::new(HashSet::new()),
        });
        (Self { runtime, shared }, rx)
    }

    /// After MEGA said the account is blocked, this run of BeeFile sends
    /// nothing more: every attempt would only add to the count.
    fn refuse_when_blocked(&self) -> bool {
        if !self.shared.blocked.load(Ordering::Relaxed) {
            return false;
        }
        self.shared.set_status(Status::Failed(
            "MEGA blocked this account. BeeFile will not contact MEGA again until it restarts. \
             Unblock the account on mega.nz first."
                .into(),
        ));
        true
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
        if self.refuse_when_blocked() {
            return true;
        }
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
            let mut client = match make_client().await {
                Ok(client) => client,
                Err(err) => return shared.set_status(Status::Failed(err)),
            };
            if let Err(err) = client.resume_session(saved.trim()).await {
                if let Some(message) = fatal(&err).filter(|_| is_blocked(&err)) {
                    // Keep the session: logging in again would not help, and
                    // repeated logins are what MEGA blocks for.
                    shared.blocked.store(true, Ordering::Relaxed);
                    return shared.set_status(Status::Failed(message));
                }
                if !matches!(err, mega::Error::MegaError { .. }) {
                    // Offline or a server hiccup: the session may still be good.
                    return shared.set_status(Status::Failed(format!(
                        "Could not reach MEGA ({}). Click MEGA to try again.",
                        describe(&err)
                    )));
                }
                // A session MEGA no longer knows is of no use. Ask for a login.
                keyring_clear();
                forget_cache();
                return shared.set_status(Status::Failed(format!(
                    "The saved MEGA session ended ({}). Log in again.",
                    describe(&err)
                )));
            }
            // The cached tree shows at once; the change feed then catches up
            // from where the cache left off.
            let cached = tokio::task::spawn_blocking(load_cache).await.ok().flatten();
            match cached {
                Some(nodes) => resume_with_cache(shared, client, nodes).await,
                None => finish_connect(shared, client).await,
            }
        });
        true
    }

    /// Log in with a password, and save the session in the keyring.
    pub fn login(&self, email: String, password: String, code: Option<String>) {
        if self.refuse_when_blocked() {
            return;
        }
        self.shared.set_status(Status::Connecting);
        let shared = Arc::clone(&self.shared);
        self.runtime.spawn(async move {
            let mut client = match make_client().await {
                Ok(client) => client,
                Err(err) => return shared.set_status(Status::Failed(err)),
            };
            if let Err(err) = client.login(&email, &password, code.as_deref()).await {
                drop(password);
                if is_blocked(&err) {
                    shared.blocked.store(true, Ordering::Relaxed);
                    return shared.set_status(Status::Failed(fatal(&err).unwrap_or_default()));
                }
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
        forget_cache();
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

    /// The VPN option changed: make a new client for the saved session, so
    /// the next requests go the new way, and follow the change feed with it.
    /// One request to MEGA (resuming the session). The tree stays.
    pub fn renew_client(&self) {
        let Some(old) = self.shared.client.lock().unwrap().clone() else {
            return;
        };
        if self.refuse_when_blocked() {
            return;
        }
        self.shared.stop.lock().unwrap().store(true, Ordering::Relaxed);
        self.shared.set_status(Status::Connecting);
        let shared = Arc::clone(&self.shared);
        self.runtime.spawn(async move {
            let session = match old.serialize_session().await {
                Ok(session) => session,
                Err(err) => return shared.set_status(Status::Failed(describe(&err))),
            };
            drop(old);
            *shared.client.lock().unwrap() = None;
            let mut client = match make_client().await {
                Ok(client) => client,
                Err(err) => return shared.set_status(Status::Failed(err)),
            };
            if let Err(err) = client.resume_session(&session).await {
                if is_blocked(&err) {
                    shared.blocked.store(true, Ordering::Relaxed);
                }
                return shared.set_status(Status::Failed(format!(
                    "Reconnecting to MEGA: {}. Click MEGA to try again.",
                    describe(&err)
                )));
            }
            let client = Arc::new(client);
            *shared.client.lock().unwrap() = Some(Arc::clone(&client));
            let stop = Arc::new(AtomicBool::new(false));
            *shared.stop.lock().unwrap() = Arc::clone(&stop);
            shared.set_status(Status::Ready);
            follow_changes(shared, client, stop).await;
        });
    }

    /// Read the whole file list again, for when it seems out of date. It is
    /// MEGA's heaviest request, so at most one every `RELOAD_GAP`.
    pub fn reload(&self) -> Reload {
        let client = self.shared.client.lock().unwrap().clone();
        let Some(client) = client else { return Reload::NotConnected };
        {
            let mut last = self.shared.manual_reload.lock().unwrap();
            if let Some(at) = *last {
                if let Some(left) = RELOAD_GAP.checked_sub(at.elapsed()) {
                    return Reload::TooSoon(left);
                }
            }
            *last = Some(Instant::now());
        }
        let shared = Arc::clone(&self.shared);
        self.runtime.spawn(async move {
            shared.set_status(Status::Loading);
            if reload_tree(&shared, &client).await {
                save_cache(&shared, true).await;
            }
            shared.set_status(Status::Ready);
        });
        Reload::Started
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
        self.download_file_with(path, dest, true)
    }

    /// For the preview pane: no progress in the status bar.
    pub fn download_quietly(&self, path: &Path, dest: &Path) -> Result<(), String> {
        self.download_file_with(path, dest, false)
    }

    fn download_file_with(&self, path: &Path, dest: &Path, report: bool) -> Result<(), String> {
        let (client, node) = self.file_for(path)?;
        let progress = Progress::new("Downloading", 1, node.size());
        if report {
            self.start_progress(&progress);
        }
        let result = self
            .runtime
            .handle()
            .block_on(fetch(&client, &node, dest, &progress));
        if report {
            self.end_progress();
        }
        if progress.is_cancelled() {
            return Err(crate::fsops::CANCELLED.into());
        }
        result
    }

    /// Prepare a file for playing without downloading it first: one API
    /// call for its address, then mpv reads whatever part it needs straight
    /// from MEGA's storage. Blocking: call it off the UI thread.
    pub fn open_stream(&self, path: &Path) -> Result<crate::player::SourceFactory, String> {
        if self.shared.blocked.load(Ordering::Relaxed) {
            return Err("MEGA blocked this account. Restart BeeFile to try again.".into());
        }
        let (client, node) = self.file_for(path)?;
        let url = self
            .runtime
            .handle()
            .block_on(client.download_url(&node))
            .map_err(|err| {
                if is_blocked(&err) {
                    self.shared.blocked.store(true, Ordering::Relaxed);
                }
                format!("Playing {}: {}", node.name(), describe(&err))
            })?;
        let handle = self.runtime.handle().clone();
        let url: Arc<str> = url.into();
        Ok(Arc::new(move || {
            Ok(Box::new(MegaStream {
                handle: handle.clone(),
                client: Arc::clone(&client),
                url: Arc::clone(&url),
                node: node.clone(),
                pos: 0,
                reader: None,
                cancel: tokio_util::sync::CancellationToken::new(),
            }) as Box<dyn crate::player::ByteSource>)
        }))
    }

    /// Copy MEGA items into another MEGA folder. MEGA's API has no server
    /// side copy in this client, so they pass through a local folder.
    pub fn copy_within(&self, sources: &[PathBuf], into: &Path) -> Result<String, String> {
        let staging = cache_dir().join(format!(".copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging).map_err(|err| format!("{}: {err}", staging.display()))?;
        let result = (|| {
            self.download_into(sources, &staging)?;
            let local: Vec<PathBuf> = std::fs::read_dir(&staging)
                .map_err(|err| err.to_string())?
                .flatten()
                .map(|entry| entry.path())
                .collect();
            self.upload_into(&local, into)
        })();
        let _ = std::fs::remove_dir_all(&staging);
        result.map(|message| message.replace("Uploaded", "Copied").replace(" to MEGA", " on MEGA"))
    }

    /// Copy files and folders from MEGA into the local folder `into`, up to
    /// four files at a time. Names already taken there are left alone. Blocking.
    pub fn download_into(&self, sources: &[PathBuf], into: &Path) -> Result<String, String> {
        let client = self.client()?;
        let mut plan: Vec<(mega::Node, PathBuf)> = Vec::new();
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
                collect(nodes, node, target, &mut plan, &mut dirs);
            }
        }
        for dir in &dirs {
            std::fs::create_dir_all(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
        }
        let total = plan.len();
        let bytes = plan.iter().map(|(node, _)| node.size()).sum();
        let progress = Progress::new("Downloading", total as u64, bytes);
        self.start_progress(&progress);
        let result = self.runtime.handle().block_on(async {
            use futures::stream::TryStreamExt;
            futures::stream::iter(plan.iter().map(Ok::<_, String>))
                .try_for_each_concurrent(4, |(node, local)| {
                    let client = &client;
                    let progress = &progress;
                    async move { fetch(client, node, local, progress).await }
                })
                .await
        });
        self.end_progress();
        if progress.is_cancelled() {
            return Err(crate::fsops::CANCELLED.into());
        }
        result?;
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

/// A MEGA client. With "MEGA only through Mullvad VPN" on, Mullvad is
/// connected first, the sockets are bound to its tunnel, and a request is
/// refused while the tunnel is gone (vpn.rs). Blocking.
fn new_client() -> Result<mega::Client, String> {
    let mut http = reqwest::Client::builder().connect_timeout(Duration::from_secs(20));
    let tunnel = if crate::vpn::enabled() {
        let interface = crate::vpn::ensure_connected()?;
        http = http.interface(&interface);
        Some(interface)
    } else {
        None
    };
    let http = http.build().map_err(|err| err.to_string())?;
    let builder = mega::Client::builder().timeout(None);
    match tunnel {
        Some(interface) => builder.build(mega::GatedHttp::new(http, crate::vpn::gate(interface))),
        None => builder.build(http),
    }
    .map_err(|err| err.to_string())
}

/// `new_client` off the runtime's worker threads: connecting Mullvad can
/// take seconds.
async fn make_client() -> Result<mega::Client, String> {
    tokio::task::spawn_blocking(new_client)
        .await
        .map_err(|err| err.to_string())?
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
    install_tree(&shared, nodes).await;
    save_cache(&shared, true).await;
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
    // A full tree read is the heaviest request there is: at most one per 15 min.
    let mut last_reload: Option<Instant> = None;
    let mut last_quota = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        // Never more than one change-feed round a second, whatever MEGA answers.
        let round = Instant::now();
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
        let need_reload;
        match batch {
            Ok(batch) => {
                failures = 0;
                let applied = {
                    let mut guard = shared.nodes.write().await;
                    match guard.as_mut() {
                        Some(nodes) => {
                            let applied = nodes.apply_events(batch).is_ok();
                            read_names(&shared, nodes);
                            applied
                        }
                        None => return,
                    }
                };
                need_reload = !applied;
                save_cache(&shared, false).await;
                if last_quota.elapsed() > Duration::from_secs(300) {
                    last_quota = Instant::now();
                    if let Ok(quota) = client.get_storage_quotas().await {
                        *shared.quota.lock().unwrap() =
                            Some((quota.memory_used, quota.memory_total));
                    }
                }
                shared.bump();
            }
            Err(mega::Error::Refused(_)) => {
                // The VPN is down: nothing went out. Look again in 5 s,
                // without counting it as MEGA failing.
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            Err(err) => {
                eprintln!("beefile: MEGA change feed: {}", describe(&err));
                if let Some(message) = fatal(&err) {
                    // Blocked, or the session is gone: stop talking to MEGA.
                    if is_blocked(&err) {
                        shared.blocked.store(true, Ordering::Relaxed);
                    }
                    *shared.client.lock().unwrap() = None;
                    shared.set_status(Status::Failed(message));
                    return;
                }
                failures += 1;
                need_reload = matches!(err, mega::Error::MegaError { .. }) || failures >= 3;
                // 10 s, 20 s, 40 s … up to 10 minutes between tries.
                let wait = 10u64 << failures.min(6).saturating_sub(1);
                tokio::time::sleep(Duration::from_secs(wait.min(600))).await;
            }
        }
        if need_reload && last_reload.is_none_or(|at| at.elapsed() > Duration::from_secs(900)) {
            last_reload = Some(Instant::now());
            if reload_tree(&shared, &client).await {
                save_cache(&shared, true).await;
            }
        }
        if let Some(rest) = Duration::from_secs(1).checked_sub(round.elapsed()) {
            tokio::time::sleep(rest).await;
        }
    }
}

fn is_blocked(err: &mega::Error) -> bool {
    matches!(
        err,
        mega::Error::MegaError {
            code: mega::ErrorCode::EBLOCKED
        }
    )
}

/// Errors after which BeeFile must stop sending requests, with what to say.
fn fatal(err: &mega::Error) -> Option<String> {
    let mega::Error::MegaError { code } = err else {
        return None;
    };
    match *code {
        mega::ErrorCode::EBLOCKED => Some(
            "MEGA has blocked this account (-16). BeeFile stopped contacting MEGA. \
             Unblock it on mega.nz before connecting again."
                .into(),
        ),
        mega::ErrorCode::ESID => Some("The MEGA session ended. Connect again to log in.".into()),
        _ => None,
    }
}

/// Read the whole tree again. False when MEGA did not answer with one.
async fn reload_tree(shared: &Arc<Shared>, client: &mega::Client) -> bool {
    match client.fetch_own_nodes().await {
        Ok(nodes) => {
            install_tree(shared, nodes).await;
            shared.bump();
            true
        }
        Err(err) => {
            eprintln!("beefile: reading the MEGA file list: {}", describe(&err));
            if is_blocked(&err) {
                shared.blocked.store(true, Ordering::Relaxed);
            }
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Scrambled names (see names.rs)

/// Put a freshly read tree in place, with its scrambled names read. The key
/// is derived first when the tree or the setting needs it.
async fn install_tree(shared: &Arc<Shared>, mut nodes: mega::Nodes) {
    let needs_key = names::scramble_on()
        || nodes.iter().any(|node| names::is_scrambled(node.stored_name()));
    if needs_key && shared.names.lock().unwrap().is_none() {
        let shared = Arc::clone(shared);
        let _ = tokio::task::spawn_blocking(move || load_name_key(&shared)).await;
    }
    read_names(shared, &mut nodes);
    let opened = any_opened(&nodes);
    *shared.nodes.write().await = Some(nodes);
    if opened {
        let shared = Arc::clone(shared);
        let _ = tokio::task::spawn_blocking(move || keep_name_key(&shared)).await;
    }
}

/// Some scrambled name was read: the key is the right one.
fn any_opened(nodes: &mega::Nodes) -> bool {
    nodes.iter().any(|node| node.name() != node.stored_name())
}

/// Give scrambled names that are not read yet their real name.
fn read_names(shared: &Shared, nodes: &mut mega::Nodes) {
    let Some(key) = shared.names.lock().unwrap().clone() else {
        return;
    };
    nodes.read_names(|stored| key.open(stored));
}

/// The name key in the keyring, base64.
const NAMES_KEY: &str = "mega-names";

/// The name key: the one kept in the keyring, else derived from the saved
/// password. Tried once until `names_tried` is reset. Blocking, and slow
/// when it derives.
fn load_name_key(shared: &Shared) -> Option<Arc<NameKey>> {
    use base64::prelude::{Engine, BASE64_STANDARD};
    let loaded = shared.names.lock().unwrap().clone();
    if loaded.is_some() {
        return loaded;
    }
    if shared.names_tried.swap(true, Ordering::Relaxed) {
        return None;
    }
    let kept = keyring_get(NAMES_KEY)
        .and_then(|text| BASE64_STANDARD.decode(text.trim()).ok())
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
    let bytes = match kept {
        Some(bytes) => {
            shared.names_kept.store(true, Ordering::Relaxed);
            Some(bytes)
        }
        None => crate::crypt::saved_password().and_then(|password| NameKey::derive(&password).ok()),
    };
    let key = bytes.map(|bytes| Arc::new(NameKey::new(&bytes)));
    *shared.names.lock().unwrap() = key.clone();
    *shared.names_bytes.lock().unwrap() = bytes;
    key
}

/// Put a derived key in the keyring once it proved right (it read a name)
/// or is about to scramble one, so a later password change keeps it.
fn keep_name_key(shared: &Shared) {
    use base64::prelude::{Engine, BASE64_STANDARD};
    if shared.names_kept.load(Ordering::Relaxed) {
        return;
    }
    let Some(bytes) = *shared.names_bytes.lock().unwrap() else {
        return;
    };
    match keyring_put(NAMES_KEY, "BeeFile MEGA name key", &BASE64_STANDARD.encode(bytes)) {
        Ok(()) => shared.names_kept.store(true, Ordering::Relaxed),
        Err(err) => eprintln!("beefile: could not keep the MEGA name key: {err}"),
    }
}

/// No saved password, so no key to scramble with.
const NO_NAME_KEY: &str = "Scrambling MEGA names needs the encryption password saved in the keyring. \
                           Turn scrambling on again from the MEGA menu to choose one.";

/// The key to scramble new names with, while scrambling is on.
type Namer = Option<Arc<NameKey>>;

/// The name to store on MEGA for `name`.
fn stored(namer: &Namer, name: &str) -> Result<String, String> {
    let Some(key) = namer else {
        return Ok(name.to_string());
    };
    if name.len() > names::MAX_NAME {
        return Err(format!(
            "{name}: too long to scramble (at most {} bytes)",
            names::MAX_NAME
        ));
    }
    key.seal(name)
}

impl Mega {
    /// A password was saved. Unless a name key is kept already, derive one
    /// from it and read every name again with it. Runs in the background.
    pub fn refresh_names(&self) {
        if self.shared.names_kept.load(Ordering::Relaxed) {
            return;
        }
        let shared = Arc::clone(&self.shared);
        self.runtime.spawn(async move {
            *shared.names.lock().unwrap() = None;
            shared.names_tried.store(false, Ordering::Relaxed);
            let loader = Arc::clone(&shared);
            let _ = tokio::task::spawn_blocking(move || load_name_key(&loader)).await;
            let opened = {
                let mut guard = shared.nodes.write().await;
                match guard.as_mut() {
                    Some(nodes) => {
                        nodes.forget_names();
                        read_names(&shared, nodes);
                        any_opened(nodes)
                    }
                    None => false,
                }
            };
            if opened {
                let keeper = Arc::clone(&shared);
                let _ = tokio::task::spawn_blocking(move || keep_name_key(&keeper)).await;
            }
            shared.bump();
        });
    }

    /// The key to use for a name written now. `force`: scramble even with
    /// the setting off (renaming a name that is scrambled already).
    /// Blocking: may derive the key.
    fn namer(&self, force: bool) -> Result<Namer, String> {
        if !force && !names::scramble_on() {
            return Ok(None);
        }
        // Take the key out first: load_name_key locks `names` itself, and a
        // guard kept alive across it would never be released.
        let loaded = self.shared.names.lock().unwrap().clone();
        let key = match loaded {
            Some(key) => Some(key),
            None => {
                self.shared.names_tried.store(false, Ordering::Relaxed);
                load_name_key(&self.shared)
            }
        };
        let key = key.ok_or_else(|| NO_NAME_KEY.to_string())?;
        keep_name_key(&self.shared);
        Ok(Some(key))
    }

    /// `dir` or a folder above it has a scrambled name on MEGA: what goes
    /// in there is scrambled too, with the setting on or off.
    fn under_scrambled(&self, dir: &Path) -> bool {
        let made = self.shared.made_scrambled.lock().unwrap().clone();
        let guard = self.shared.nodes.blocking_read();
        let nodes = guard.as_ref();
        dir.ancestors()
            .take_while(|path| is_remote(path) && !is_root(path))
            .any(|path| {
                made.contains(path)
                    || nodes
                        .and_then(|nodes| resolve(nodes, path))
                        .is_some_and(|node| names::is_scrambled(node.stored_name()))
            })
    }

    /// The key for a name written into `dir`: scrambled while the setting
    /// is on, or when `dir` sits in a scrambled folder.
    fn namer_for(&self, dir: &Path) -> Result<Namer, String> {
        self.namer(self.under_scrambled(dir))
    }

    /// Scramble (or unscramble) the names of these items and of everything
    /// in them on MEGA, 25 per API call. Names already as asked are left.
    /// Blocking.
    pub fn set_scrambled(&self, paths: &[PathBuf], scramble: bool) -> Result<String, String> {
        let client = self.client()?;
        let key = if scramble {
            self.namer(true)?
        } else {
            self.shared.names.lock().unwrap().clone()
        };
        let mut todo: Vec<(mega::Node, String)> = Vec::new();
        let mut unreadable = 0usize;
        {
            let guard = self.shared.nodes.blocking_read();
            let nodes = guard.as_ref().ok_or("MEGA is not connected")?;
            let mut stack: Vec<&mega::Node> = Vec::new();
            for path in paths {
                if is_root(path) {
                    return Err("Choose folders or files inside MEGA, not the whole drive".into());
                }
                stack.push(resolve(nodes, path).ok_or_else(|| format!("Not on MEGA: {}", path.display()))?);
            }
            let mut seen = HashSet::new();
            while let Some(node) = stack.pop() {
                if !seen.insert(node.handle().to_string()) {
                    continue;
                }
                stack.extend(children(nodes, node));
                let is_scrambled = names::is_scrambled(node.stored_name());
                let readable = node.name() != node.stored_name();
                if scramble && !is_scrambled {
                    let name = stored(&key, node.name())?;
                    todo.push((node.clone(), name));
                } else if !scramble && is_scrambled {
                    if readable {
                        todo.push((node.clone(), node.name().to_string()));
                    } else {
                        unreadable += 1;
                    }
                }
            }
        }
        let verb = if scramble { "Scrambling" } else { "Unscrambling" };
        let progress = Progress::new(verb, todo.len() as u64, 0);
        self.start_progress(&progress);
        let since = self.version();
        let mut done = 0usize;
        let mut failed = Vec::new();
        let mut error = None;
        for (index, chunk) in todo.chunks(25).enumerate() {
            if progress.is_cancelled() {
                break;
            }
            if index > 0 {
                std::thread::sleep(Duration::from_secs(1));
            }
            let renames: Vec<(&mega::Node, String)> =
                chunk.iter().map(|(node, name)| (node, name.clone())).collect();
            match self.runtime.handle().block_on(client.rename_nodes(&renames)) {
                Ok(results) => {
                    for ((node, _), result) in chunk.iter().zip(results) {
                        match result {
                            Ok(()) => done += 1,
                            Err(err) => failed.push(format!("{}: {}", node.name(), describe(&err))),
                        }
                        progress.file_done();
                    }
                }
                Err(err) => {
                    if is_blocked(&err) {
                        self.shared.blocked.store(true, Ordering::Relaxed);
                    }
                    error = Some(format!("{verb} names: {}", describe(&err)));
                    break;
                }
            }
            // Stop when MEGA refuses everything: more calls would not help.
            if failed.len() >= 5 && done == 0 {
                break;
            }
        }
        self.end_progress();
        if done > 0 {
            self.settle(since);
        }
        if let Some(error) = error {
            return Err(if done > 0 { format!("{error} (after {done})") } else { error });
        }
        if progress.is_cancelled() {
            return Err(crate::fsops::CANCELLED.into());
        }
        let mut message = match (scramble, done) {
            (_, 0) if failed.is_empty() && unreadable == 0 => {
                format!("Nothing to {}", if scramble { "scramble" } else { "unscramble" })
            }
            (true, n) => format!("Scrambled {n} {} on MEGA", if n == 1 { "name" } else { "names" }),
            (false, n) => format!("Unscrambled {n} {} on MEGA", if n == 1 { "name" } else { "names" }),
        };
        if unreadable > 0 {
            message.push_str(&format!(
                ", {unreadable} left: they do not open with the saved password"
            ));
        }
        if !failed.is_empty() {
            message.push_str(&format!(", {} failed: {}", failed.len(), failed.join("; ")));
        }
        Ok(message)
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
        // Nodes other clients made without a name have no path to show.
        .filter(|child| !child.name().is_empty())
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
    local: PathBuf,
    plan: &mut Vec<(mega::Node, PathBuf)>,
    dirs: &mut Vec<PathBuf>,
) {
    if node.kind().is_file() {
        plan.push((node.clone(), local));
        return;
    }
    dirs.push(local.clone());
    for child in children(nodes, node) {
        collect(nodes, child, local.join(child.name()), plan, dirs);
    }
}

/// Download one file, into a side file first so a failure leaves no half file.
async fn fetch(
    client: &mega::Client,
    node: &mega::Node,
    dest: &Path,
    progress: &Arc<Progress>,
) -> Result<(), String> {
    if progress.is_cancelled() {
        return Err(crate::fsops::CANCELLED.into());
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| format!("{}: {err}", parent.display()))?;
    }
    let partial = dest.with_extension("beefile-part");
    let file = tokio::fs::File::create(&partial)
        .await
        .map_err(|err| format!("{}: {err}", partial.display()))?;
    let writer = Counted {
        inner: file,
        progress: Some(Arc::clone(progress)),
    };
    if let Err(err) = client.download_node(node, writer.compat_write()).await {
        let _ = tokio::fs::remove_file(&partial).await;
        return Err(format!("Downloading {}: {}", node.name(), describe(&err)));
    }
    tokio::fs::rename(&partial, dest)
        .await
        .map_err(|err| format!("{}: {err}", dest.display()))?;
    progress.files_done.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

fn item(parent: &Path, node: &mega::Node) -> Item {
    Item {
        path: parent.join(node.name()),
        name: node.name().to_string(),
        is_dir: !node.kind().is_file(),
        size: node.size(),
        modified: modified(node),
        description: node.description().map(str::to_string),
        tags: node.tags(),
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

/// A MEGA file read from any position, decrypted on the way, for the player.
/// A seek drops the connection; the next read opens one at the new place.
struct MegaStream {
    handle: tokio::runtime::Handle,
    client: Arc<mega::Client>,
    url: Arc<str>,
    node: mega::Node,
    pos: u64,
    reader: Option<mega::RangeReader>,
    cancel: tokio_util::sync::CancellationToken,
}

impl MegaStream {
    fn read_once(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        const STOPPED: &str = "Stopped";
        let cancel = self.cancel.clone();
        if cancel.is_cancelled() {
            return Err(STOPPED.into());
        }
        if self.reader.is_none() {
            let open = self.client.read_range(&self.url, &self.node, self.pos);
            let reader = self.handle.block_on(async {
                tokio::select! {
                    _ = cancel.cancelled() => Err(STOPPED.to_string()),
                    opened = tokio::time::timeout(Duration::from_secs(30), open) => match opened {
                        Ok(Ok(reader)) => Ok(reader),
                        Ok(Err(err)) => Err(stream_error(&err)),
                        Err(_) => Err("MEGA did not answer".to_string()),
                    },
                }
            })?;
            self.reader = Some(reader);
        }
        let reader = self.reader.as_mut().expect("opened above");
        let count = self.handle.block_on(async {
            tokio::select! {
                _ = cancel.cancelled() => Err(STOPPED.to_string()),
                read = tokio::time::timeout(Duration::from_secs(30), reader.read(buf)) => match read {
                    Ok(Ok(count)) => Ok(count),
                    Ok(Err(err)) => Err(format!("Reading from MEGA: {err}")),
                    Err(_) => Err("MEGA stopped sending".to_string()),
                },
            }
        });
        match count {
            Ok(count) => {
                self.pos += count as u64;
                Ok(count)
            }
            Err(err) => {
                self.reader = None;
                Err(err)
            }
        }
    }
}

impl crate::player::ByteSource for MegaStream {
    fn size(&self) -> u64 {
        self.node.size()
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        if self.pos >= self.node.size() {
            return Ok(0);
        }
        let had_connection = self.reader.is_some();
        match self.read_once(buf) {
            // A connection that sat idle while the movie was paused may be
            // gone. One new connection, never a loop: MEGA blocks accounts
            // that keep asking.
            Err(_) if had_connection && !self.cancel.is_cancelled() => self.read_once(buf),
            other => other,
        }
    }

    fn seek(&mut self, pos: u64) -> Result<(), String> {
        if pos != self.pos {
            self.pos = pos;
            self.reader = None;
        }
        Ok(())
    }

    fn canceller(&self) -> Arc<dyn Fn() + Send + Sync> {
        let cancel = self.cancel.clone();
        Arc::new(move || cancel.cancel())
    }
}

fn stream_error(err: &mega::Error) -> String {
    let text = describe(err);
    if text.contains("509") {
        "MEGA's transfer quota is used up for now. Try again later.".into()
    } else {
        format!("Reading from MEGA: {text}")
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

/// Keyring entries: the session, and the key the cached tree is encrypted with.
const SESSION: &str = "mega";
const CACHE_KEY: &str = "mega-cache";

fn keyring_attrs(service: &str) -> [&str; 4] {
    ["application", "beefile", "service", service]
}

fn keyring_lookup() -> Option<String> {
    keyring_get(SESSION)
}

fn keyring_store(session: &str) -> Result<(), String> {
    keyring_put(SESSION, "BeeFile MEGA session", session)
}

fn keyring_clear() {
    keyring_del(SESSION);
}

pub(crate) fn keyring_get(service: &str) -> Option<String> {
    let out = Command::new("secret-tool")
        .arg("lookup")
        .args(keyring_attrs(service))
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    (out.status.success() && !text.trim().is_empty()).then_some(text)
}

pub(crate) fn keyring_put(service: &str, label: &str, secret: &str) -> Result<(), String> {
    let mut child = Command::new("secret-tool")
        .args(["store", "--label", label])
        .args(keyring_attrs(service))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("secret-tool: {err}"))?;
    child
        .stdin
        .take()
        .ok_or("secret-tool: no stdin")?
        .write_all(secret.as_bytes())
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

pub(crate) fn keyring_del(service: &str) {
    let _ = Command::new("secret-tool")
        .arg("clear")
        .args(keyring_attrs(service))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

// ---------------------------------------------------------------------------
// Connecting from the cache

/// Show the cached tree at once, check it belongs to this account, then
/// follow the change feed from where the cache left off.
async fn resume_with_cache(shared: Arc<Shared>, client: mega::Client, nodes: mega::Nodes) {
    // A cache from another account must not show.
    let owner = nodes.cloud_drive().map(|root| root.owner().to_string());
    let user = client.get_current_user_info().await.ok().map(|info| info.id);
    if owner.is_none() || owner != user {
        forget_cache();
        return finish_connect(shared, client).await;
    }
    let client = Arc::new(client);
    install_tree(&shared, nodes).await;
    *shared.client.lock().unwrap() = Some(Arc::clone(&client));
    let stop = Arc::new(AtomicBool::new(false));
    *shared.stop.lock().unwrap() = Arc::clone(&stop);
    shared.set_status(Status::Ready);
    if let Ok(quota) = client.get_storage_quotas().await {
        *shared.quota.lock().unwrap() = Some((quota.memory_used, quota.memory_total));
        shared.bump();
    }
    follow_changes(shared, client, stop).await;
}

/// `~/.local/state/beefile`, or under `$XDG_STATE_HOME`.
pub fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| crate::fsops::home_dir().join(".local/state"))
        .join("beefile")
}

/// v2: trees cached before moves were applied right (moved folders lost
/// their contents) are not read; the next start reads the list once.
fn cache_file() -> PathBuf {
    state_dir().join("mega-tree-v2.bin")
}

/// Caches of an older format, removed when found.
const OLD_CACHE_FILES: &[&str] = &["mega-tree.bin"];

fn remove_old_caches() {
    for name in OLD_CACHE_FILES {
        let _ = std::fs::remove_file(state_dir().join(name));
    }
}

/// The cache key from the keyring, made on first use.
fn cache_key(create: bool) -> Option<[u8; 32]> {
    use base64::prelude::{Engine, BASE64_STANDARD};
    if let Some(text) = keyring_get(CACHE_KEY) {
        let bytes = BASE64_STANDARD.decode(text.trim()).ok()?;
        return bytes.try_into().ok();
    }
    if !create {
        return None;
    }
    use aes_gcm::aead::{rand_core::RngCore, OsRng};
    let mut key = [0u8; 32];
    OsRng.fill_bytes(&mut key);
    keyring_put(CACHE_KEY, "BeeFile MEGA cache key", &BASE64_STANDARD.encode(key)).ok()?;
    Some(key)
}

/// Write the tree, encrypted, at most every 30 s unless `now`.
async fn save_cache(shared: &Shared, now: bool) {
    {
        let mut saved = shared.cache_saved.lock().unwrap();
        if !now && saved.is_some_and(|at| at.elapsed() < Duration::from_secs(30)) {
            return;
        }
        *saved = Some(Instant::now());
    }
    let json = {
        let guard = shared.nodes.read().await;
        let Some(nodes) = guard.as_ref() else { return };
        match serde_json::to_vec(nodes) {
            Ok(json) => json,
            Err(_) => return,
        }
    };
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(err) = write_cache(&json) {
            eprintln!("beefile: could not cache the MEGA tree: {err}");
        }
    })
    .await;
}

fn write_cache(json: &[u8]) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let key = cache_key(true).ok_or("no keyring")?;
    let sealed = seal(&key, json)?;
    let dir = state_dir();
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok();
    let path = cache_file();
    // Per process: the window and the MCP server may both be saving.
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|err| err.to_string())?;
    file.write_all(&sealed).map_err(|err| err.to_string())?;
    drop(file);
    std::fs::rename(&tmp, &path).map_err(|err| err.to_string())
}

fn load_cache() -> Option<mega::Nodes> {
    remove_old_caches();
    let data = std::fs::read(cache_file()).ok()?;
    let key = cache_key(false)?;
    serde_json::from_slice(&unseal(&key, &data)?).ok()
}

/// AES-256-GCM: a random 12-byte nonce, then the ciphertext and tag.
fn seal(key: &[u8; 32], plain: &[u8]) -> Result<Vec<u8>, String> {
    use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
    let cipher = aes_gcm::Aes256Gcm::new(key.into());
    let nonce = aes_gcm::Aes256Gcm::generate_nonce(&mut OsRng);
    let sealed = cipher.encrypt(&nonce, plain).map_err(|_| "encrypt")?;
    let mut out = nonce.to_vec();
    out.extend_from_slice(&sealed);
    Ok(out)
}

fn unseal(key: &[u8; 32], data: &[u8]) -> Option<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit};
    if data.len() < 12 {
        return None;
    }
    let cipher = aes_gcm::Aes256Gcm::new(key.into());
    let (nonce, sealed) = data.split_at(12);
    cipher.decrypt(aes_gcm::Nonce::from_slice(nonce), sealed).ok()
}

fn forget_cache() {
    remove_old_caches();
    let _ = std::fs::remove_file(cache_file());
    keyring_del(CACHE_KEY);
}

// ---------------------------------------------------------------------------
// Progress

/// A transfer in progress, read by the status bar.
pub struct Progress {
    verb: &'static str,
    files_total: AtomicU64,
    files_done: AtomicU64,
    bytes_total: AtomicU64,
    bytes_done: AtomicU64,
    started: Instant,
}

impl Progress {
    pub fn new(verb: &'static str, files: u64, bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            verb,
            files_total: AtomicU64::new(files),
            files_done: AtomicU64::new(0),
            bytes_total: AtomicU64::new(bytes),
            bytes_done: AtomicU64::new(0),
            started: Instant::now(),
        })
    }

    /// Files done, files in all, bytes done, bytes in all.
    pub fn snapshot(&self) -> (u64, u64, u64, u64) {
        (
            self.files_done.load(Ordering::Relaxed),
            self.files_total.load(Ordering::Relaxed),
            self.bytes_done.load(Ordering::Relaxed),
            self.bytes_total.load(Ordering::Relaxed),
        )
    }

    /// Totals found after the work started, once the files are counted.
    pub fn set_totals(&self, files: u64, bytes: u64) {
        self.files_total.store(files, Ordering::Relaxed);
        self.bytes_total.store(bytes, Ordering::Relaxed);
    }

    pub fn add_bytes(&self, bytes: u64) {
        self.bytes_done.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn file_done(&self) {
        self.files_done.fetch_add(1, Ordering::Relaxed);
    }

    /// Share done, 0.0 to 1.0, by bytes; by files when there are no bytes.
    /// None until the totals are known.
    pub fn fraction(&self) -> Option<f32> {
        let (files_done, files, done, bytes) = self.snapshot();
        let (done, total) = if bytes > 0 { (done, bytes) } else { (files_done, files) };
        (total > 0).then(|| (done as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }

    /// Count a file that was skipped or failed, so totals still add up.
    pub fn skip(&self, bytes: u64) {
        self.files_done.fetch_add(1, Ordering::Relaxed);
        self.bytes_done.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Esc in the browser (`fsops::request_cancel`): the byte counter then
    /// fails the read or write in flight, and no new file starts.
    pub fn is_cancelled(&self) -> bool {
        crate::fsops::cancel_requested()
    }

    fn check(&self) -> std::io::Result<()> {
        if self.is_cancelled() {
            Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"))
        } else {
            Ok(())
        }
    }

    /// `Uploading 3 of 12 · 1.2 GB of 4.0 GB · 85.0 MB/s`
    pub fn text(&self) -> String {
        if self.is_cancelled() {
            return "Cancelling…".into();
        }
        let files_total = self.files_total.load(Ordering::Relaxed);
        let files_done = self.files_done.load(Ordering::Relaxed);
        let done = self.bytes_done.load(Ordering::Relaxed);
        let total = self.bytes_total.load(Ordering::Relaxed);
        let secs = self.started.elapsed().as_secs_f64().max(0.001);
        if files_total == 0 && total == 0 {
            return format!("{}…", self.verb);
        }
        let mut text = self.verb.to_string();
        if files_total > 1 {
            text.push_str(&format!(" {} of {files_total}", (files_done + 1).min(files_total)));
        }
        if total == 0 {
            // Renames: there are no bytes to count.
            return text;
        }
        text.push_str(&format!(
            "  ·  {} of {}",
            crate::format::format_size(done),
            crate::format::format_size(total)
        ));
        if secs > 1.0 {
            text.push_str(&format!(
                "  ·  {}/s",
                crate::format::format_size((done as f64 / secs) as u64)
            ));
        }
        text
    }
}

/// Counts bytes as they pass, for `Progress`.
struct Counted<T> {
    inner: T,
    progress: Option<Arc<Progress>>,
}

impl<T: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Counted<T> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if let Some(Err(err)) = self.progress.as_ref().map(|progress| progress.check()) {
            return std::task::Poll::Ready(Err(err));
        }
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Some(progress) = &self.progress {
            let read = (buf.filled().len() - before) as u64;
            progress.bytes_done.fetch_add(read, Ordering::Relaxed);
        }
        poll
    }
}

impl<T: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Counted<T> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if let Some(Err(err)) = self.progress.as_ref().map(|progress| progress.check()) {
            return std::task::Poll::Ready(Err(err));
        }
        let poll = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
        if let (std::task::Poll::Ready(Ok(written)), Some(progress)) = (&poll, &self.progress) {
            progress.bytes_done.fetch_add(*written as u64, Ordering::Relaxed);
        }
        poll
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

// ---------------------------------------------------------------------------
// Changing MEGA

impl Mega {
    /// The running transfer, for the status bar's bar.
    pub fn progress(&self) -> Option<Arc<Progress>> {
        self.shared.progress.lock().unwrap().clone()
    }

    fn start_progress(&self, progress: &Arc<Progress>) {
        *self.shared.progress.lock().unwrap() = Some(Arc::clone(progress));
    }

    fn end_progress(&self) {
        *self.shared.progress.lock().unwrap() = None;
    }

    fn client(&self) -> Result<Arc<mega::Client>, String> {
        self.shared
            .client
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| "MEGA is not connected".to_string())
    }

    fn node(&self, path: &Path) -> Result<mega::Node, String> {
        let guard = self.shared.nodes.blocking_read();
        let nodes = guard.as_ref().ok_or("MEGA is not connected")?;
        resolve(nodes, path)
            .cloned()
            .ok_or_else(|| format!("Not on MEGA: {}", path.display()))
    }

    fn child_names(&self, dir: &Path) -> HashSet<String> {
        self.list(dir)
            .unwrap_or_default()
            .into_iter()
            .map(|item| item.name)
            .collect()
    }

    /// Wait until the change feed has brought something in after `since`,
    /// so a reload shows the result of an operation. Gives up after 8 s.
    fn settle(&self, since: u64) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while self.shared.version.load(Ordering::Relaxed) == since && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn version(&self) -> u64 {
        self.shared.version.load(Ordering::Relaxed)
    }

    /// Upload local files and folders into the MEGA folder `into`. Names
    /// already taken there are left alone. Links are skipped. Blocking.
    pub fn upload_into(&self, sources: &[PathBuf], into: &Path) -> Result<String, String> {
        let client = self.client()?;
        let parent = self.node(into)?;
        if parent.kind().is_file() {
            return Err(format!("{} is a file", into.display()));
        }
        let taken = self.child_names(into);
        let mut roots = Vec::new();
        let mut skipped = 0usize;
        for source in sources {
            let name = source
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .ok_or_else(|| format!("Cannot upload {}", source.display()))?;
            if taken.contains(&name) {
                skipped += 1;
            } else {
                roots.push((source.clone(), name));
            }
        }
        let (files, bytes) = roots
            .iter()
            .map(|(path, _)| local_totals(path))
            .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        let namer = self.namer_for(into)?;
        let progress = Progress::new("Uploading", files, bytes);
        self.start_progress(&progress);
        let since = self.version();
        let result = self.runtime.handle().block_on(async {
            for (path, name) in &roots {
                if progress.is_cancelled() {
                    break;
                }
                upload_tree(&client, &namer, parent.handle(), path, name, &progress).await?;
            }
            Ok::<(), String>(())
        });
        self.end_progress();
        if progress.is_cancelled() {
            return Err(crate::fsops::CANCELLED.into());
        }
        result?;
        self.settle(since);
        let mut message = format!(
            "Uploaded {files} {} to MEGA",
            if files == 1 { "file" } else { "files" }
        );
        if skipped > 0 {
            message.push_str(&format!(", {skipped} skipped: name already taken"));
        }
        Ok(message)
    }

    pub fn create_folder(&self, dir: &Path, name: &str) -> Result<(), String> {
        let client = self.client()?;
        let parent = self.node(dir)?;
        if self.child_names(dir).contains(name) {
            return Err(format!("{name} already exists"));
        }
        let stored_name = stored(&self.namer_for(dir)?, name)?;
        let since = self.version();
        self.runtime
            .handle()
            .block_on(client.create_folder_by_handle(parent.handle(), &stored_name))
            .map_err(|err| format!("Creating {name}: {}", describe(&err)))?;
        self.settle(since);
        Ok(())
    }

    /// A new empty file.
    pub fn create_file(&self, dir: &Path, name: &str) -> Result<(), String> {
        let client = self.client()?;
        let parent = self.node(dir)?;
        if self.child_names(dir).contains(name) {
            return Err(format!("{name} already exists"));
        }
        let stored_name = stored(&self.namer_for(dir)?, name)?;
        let since = self.version();
        self.runtime
            .handle()
            .block_on(client.upload_by_handle(
                parent.handle(),
                &stored_name,
                0,
                futures_util_empty(),
                mega::LastModified::Now,
            ))
            .map_err(|err| format!("Creating {name}: {}", describe(&err)))?;
        self.settle(since);
        Ok(())
    }

    pub fn rename(&self, path: &Path, name: &str) -> Result<(), String> {
        let client = self.client()?;
        let node = self.node(path)?;
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_else(root);
        if self.child_names(&dir).contains(name) {
            return Err(format!("{name} already exists"));
        }
        // A scrambled name stays scrambled, and so does one in a scrambled folder.
        let force = names::is_scrambled(node.stored_name()) || self.under_scrambled(&dir);
        let stored_name = stored(&self.namer(force)?, name)?;
        let since = self.version();
        self.runtime
            .handle()
            .block_on(client.rename_node(&node, &stored_name))
            .map_err(|err| format!("Renaming: {}", describe(&err)))?;
        self.settle(since);
        Ok(())
    }

    /// Move MEGA items into another MEGA folder, 25 per API call.
    pub fn move_into(&self, sources: &[PathBuf], into: &Path) -> Result<String, String> {
        let client = self.client()?;
        let parent = self.node(into)?;
        if parent.kind().is_file() {
            return Err(format!("{} is a file", into.display()));
        }
        let taken = self.child_names(into);
        let mut nodes = Vec::new();
        let mut skipped = 0usize;
        for source in sources {
            if into.starts_with(source) {
                return Err(format!("Cannot move {} into itself", source.display()));
            }
            if source.parent() == Some(into) {
                continue;
            }
            let node = self.node(source)?;
            if taken.contains(node.name()) {
                skipped += 1;
                continue;
            }
            nodes.push(node);
        }
        let since = self.version();
        let mut moved = 0usize;
        let mut failed = Vec::new();
        for (index, chunk) in nodes.chunks(25).enumerate() {
            if index > 0 {
                std::thread::sleep(Duration::from_secs(1));
            }
            let moves: Vec<(&mega::Node, &str)> =
                chunk.iter().map(|node| (node, parent.handle())).collect();
            let results = self
                .runtime
                .handle()
                .block_on(client.move_nodes(&moves))
                .map_err(|err| format!("Moving: {}", describe(&err)))?;
            for (node, result) in chunk.iter().zip(results) {
                match result {
                    Ok(()) => moved += 1,
                    Err(err) => failed.push(format!("{}: {}", node.name(), describe(&err))),
                }
            }
        }
        if moved > 0 {
            self.settle(since);
        }
        let mut message = format!("Moved {moved}");
        if skipped > 0 {
            message.push_str(&format!(", {skipped} skipped: name already taken"));
        }
        if !failed.is_empty() {
            message.push_str(&format!(", {} failed: {}", failed.len(), failed.join("; ")));
        }
        Ok(message)
    }

    /// Move to MEGA's Rubbish Bin, where MEGA's own apps can restore them.
    pub fn trash(&self, paths: &[PathBuf]) -> Result<String, String> {
        let client = self.client()?;
        let bin = {
            let guard = self.shared.nodes.blocking_read();
            let nodes = guard.as_ref().ok_or("MEGA is not connected")?;
            nodes.rubbish_bin().cloned().ok_or("MEGA has no Rubbish Bin")?
        };
        let since = self.version();
        for path in paths {
            let node = self.node(path)?;
            self.runtime
                .handle()
                .block_on(client.move_node(&node, &bin))
                .map_err(|err| format!("Moving {} to the Rubbish Bin: {}", node.name(), describe(&err)))?;
        }
        self.settle(since);
        Ok(format!(
            "Moved {} to MEGA's Rubbish Bin",
            if paths.len() == 1 { "1 item".to_string() } else { format!("{} items", paths.len()) }
        ))
    }

    /// Delete for good.
    pub fn delete(&self, paths: &[PathBuf]) -> Result<String, String> {
        let client = self.client()?;
        let since = self.version();
        for path in paths {
            let node = self.node(path)?;
            self.runtime
                .handle()
                .block_on(client.delete_node(&node))
                .map_err(|err| format!("Deleting {}: {}", node.name(), describe(&err)))?;
        }
        self.settle(since);
        Ok(format!("Deleted {} from MEGA", paths.len()))
    }

    /// Facts for the Properties dialog.
    pub fn properties(&self, path: &Path) -> Option<crate::props::Properties> {
        let guard = self.shared.nodes.blocking_read();
        let nodes = guard.as_ref()?;
        let node = resolve(nodes, path)?;
        let is_dir = !node.kind().is_file();
        let name = if is_root(path) {
            "MEGA Cloud Drive".to_string()
        } else {
            node.name().to_string()
        };
        let location = path
            .parent()
            .filter(|_| !is_root(path))
            .map(|parent| {
                if is_root(parent) {
                    "MEGA".to_string()
                } else {
                    format!("MEGA/{}", names(parent).join("/"))
                }
            })
            .unwrap_or_default();
        let time = |at: Option<chrono::DateTime<chrono::Utc>>| {
            at.and_then(|at| u64::try_from(at.timestamp()).ok())
                .map(|secs| crate::format::format_mtime(UNIX_EPOCH + Duration::from_secs(secs)))
                .unwrap_or_else(|| "-".into())
        };
        let free = self.quota().map(|(used, total)| total.saturating_sub(used));
        Some(crate::props::Properties {
            path: path.to_path_buf(),
            name,
            location,
            kind: if is_dir { "Folder on MEGA" } else { "File on MEGA" }.into(),
            is_dir,
            link_target: None,
            mime: if is_dir { None } else { crate::openers::mime_type(path) },
            size: (!is_dir).then_some(node.size()),
            mode: "-".into(),
            owner: "-".into(),
            group: "-".into(),
            modified: time(node.modified_at()),
            accessed: "-".into(),
            created: time(node.created_at()),
            inode: 0,
            links: 1,
            free,
        })
    }

    /// Size and counts under a MEGA folder.
    pub fn usage(&self, path: &Path) -> Option<crate::props::Usage> {
        let guard = self.shared.nodes.blocking_read();
        let nodes = guard.as_ref()?;
        let node = resolve(nodes, path)?;
        let mut usage = crate::props::Usage::default();
        let mut stack: Vec<&mega::Node> = children(nodes, node).collect();
        while let Some(node) = stack.pop() {
            if node.kind().is_file() {
                usage.files += 1;
                usage.bytes += node.size();
            } else {
                usage.dirs += 1;
                stack.extend(children(nodes, node));
            }
        }
        Some(usage)
    }
}

// ---------------------------------------------------------------------------
// For the MCP server: bulk work with paths given in full

/// MEGA's limits, from the official SDK (megaapi.h, megaclient.h).
pub const MAX_DESCRIPTION: usize = 3000;
pub const MAX_TAGS: usize = 10;
pub const MAX_TAGS_SIZE: usize = 3000;

/// Check a description and tags against MEGA's rules.
pub fn check_metadata(description: Option<&str>, tags: Option<&[String]>) -> Result<(), String> {
    if let Some(description) = description {
        if description.len() > MAX_DESCRIPTION {
            return Err(format!("A description holds at most {MAX_DESCRIPTION} bytes"));
        }
    }
    if let Some(tags) = tags {
        if tags.len() > MAX_TAGS {
            return Err(format!("At most {MAX_TAGS} tags"));
        }
        if tags.iter().any(|tag| tag.trim().is_empty() || tag.contains(',')) {
            return Err("Tags must not be empty or contain commas".into());
        }
        if tags.iter().map(|tag| tag.len() + 1).sum::<usize>() > MAX_TAGS_SIZE {
            return Err(format!("Tags hold at most {MAX_TAGS_SIZE} bytes together"));
        }
    }
    Ok(())
}

/// Attribute changes for a description and tags. Empty means remove.
fn metadata_updates(
    description: Option<&str>,
    tags: Option<&[String]>,
) -> HashMap<String, Option<String>> {
    let mut updates = HashMap::new();
    if let Some(description) = description {
        let description = description.trim();
        updates.insert(
            "des".to_string(),
            (!description.is_empty()).then(|| description.to_string()),
        );
    }
    if let Some(tags) = tags {
        let joined = tags
            .iter()
            .map(|tag| tag.trim())
            .collect::<Vec<_>>()
            .join(",");
        updates.insert("t".to_string(), (!joined.is_empty()).then_some(joined));
    }
    updates
}

/// A MEGA path with a new description and tags (None: leave as is).
pub type MetadataChange = (PathBuf, Option<String>, Option<Vec<String>>);

/// What happened to one upload.
pub enum Uploaded {
    Done,
    /// The name was already taken at the destination: left alone.
    Exists,
}

impl Mega {
    /// Connect with the saved session and wait for the file list. Never
    /// logs in with a password: that only happens in BeeFile's window.
    pub fn connect_and_wait(&self, timeout: Duration) -> Result<(), String> {
        match self.status() {
            Status::Ready => return Ok(()),
            Status::Off { saved: false } => {
                return Err("MEGA is not connected. Open BeeFile, click MEGA in the sidebar and log in once; \
                            the MCP server then uses the saved session."
                    .into())
            }
            _ => {}
        }
        if !self.connect() {
            return Err("No saved MEGA session. Log in once in BeeFile's window.".into());
        }
        let deadline = Instant::now() + timeout;
        loop {
            match self.status() {
                Status::Ready => return Ok(()),
                Status::Failed(err) => return Err(err),
                Status::NeedsCode | Status::Off { .. } => {
                    return Err("MEGA needs a login. Log in once in BeeFile's window.".into())
                }
                _ if Instant::now() > deadline => {
                    return Err("MEGA is still loading the file list. Try again in a minute.".into())
                }
                _ => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    /// The handle of a folder, from the tree or from what this process made.
    fn folder_handle(&self, path: &Path) -> Option<String> {
        if let Some(handle) = self.shared.made.lock().unwrap().get(path) {
            return Some(handle.clone());
        }
        let guard = self.shared.nodes.blocking_read();
        let node = resolve(guard.as_ref()?, path)?;
        (!node.kind().is_file()).then(|| node.handle().to_string())
    }

    fn name_taken(&self, dir: &Path, name: &str) -> bool {
        let path = dir.join(name);
        self.shared.made.lock().unwrap().contains_key(&path)
            || self.child_names(dir).contains(name)
    }

    /// Make a folder and any missing folders above it (like mkdir -p).
    /// Returns its handle. Blocking.
    pub fn ensure_folder(&self, path: &Path) -> Result<String, String> {
        if !is_remote(path) {
            return Err(format!("Not a MEGA path: {}", path.display()));
        }
        let client = self.client()?;
        let mut current = root();
        let mut handle = self
            .folder_handle(&current)
            .ok_or("MEGA is not connected")?;
        for name in names(path) {
            check_name(&name)?;
            let next = current.join(&name);
            handle = match self.folder_handle(&next) {
                Some(handle) => handle,
                None => {
                    if self.stat(&next).is_some_and(|item| !item.is_dir) {
                        return Err(format!("{} is a file", next.display()));
                    }
                    let namer = self.namer_for(&current)?;
                    let made = self
                        .runtime
                        .handle()
                        .block_on(client.create_folder_by_handle(&handle, &stored(&namer, &name)?))
                        .map_err(|err| format!("Creating {}: {}", next.display(), describe(&err)))?;
                    self.shared.made.lock().unwrap().insert(next.clone(), made.clone());
                    if namer.is_some() {
                        self.shared.made_scrambled.lock().unwrap().insert(next.clone());
                    }
                    made
                }
            };
            current = next;
        }
        Ok(handle)
    }

    /// Upload one local file to the full MEGA path `dest`, making folders
    /// as needed, with an optional description and tags. A taken name is
    /// left alone. Blocking.
    pub fn upload_file_to(
        &self,
        local: &Path,
        dest: &Path,
        description: Option<&str>,
        tags: Option<&[String]>,
        progress: Option<&Arc<Progress>>,
    ) -> Result<Uploaded, String> {
        check_metadata(description, tags)?;
        let dir = dest.parent().map(Path::to_path_buf).unwrap_or_else(root);
        let name = dest
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| format!("No file name in {}", dest.display()))?;
        check_name(&name)?;
        let parent = self.ensure_folder(&dir)?;
        if self.name_taken(&dir, &name) {
            return Ok(Uploaded::Exists);
        }
        let client = self.client()?;
        let stored_name = stored(&self.namer_for(&dir)?, &name)?;
        let extra: HashMap<String, String> = metadata_updates(description, tags)
            .into_iter()
            .filter_map(|(key, value)| value.map(|value| (key, value)))
            .collect();
        let progress = progress.cloned().unwrap_or_else(|| Progress::new("Uploading", 1, 0));
        let handle = self.runtime.handle().block_on(async {
            use tokio_util::compat::TokioAsyncReadCompatExt;
            let meta = tokio::fs::metadata(local)
                .await
                .map_err(|err| format!("{}: {err}", local.display()))?;
            let file = tokio::fs::File::open(local)
                .await
                .map_err(|err| format!("{}: {err}", local.display()))?;
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .and_then(|age| chrono::DateTime::from_timestamp(age.as_secs() as i64, 0))
                .map(mega::LastModified::Set)
                .unwrap_or(mega::LastModified::Now);
            let reader = Counted {
                inner: file,
                progress: Some(Arc::clone(&progress)),
            };
            client
                .upload_with_attributes(&parent, &stored_name, meta.len(), reader.compat(), modified, extra)
                .await
                .map_err(|err| format!("Uploading {name}: {}", describe(&err)))
        })?;
        progress.files_done.fetch_add(1, Ordering::Relaxed);
        self.shared.made.lock().unwrap().insert(dest.to_path_buf(), handle);
        Ok(Uploaded::Done)
    }

    /// Set descriptions and tags on many MEGA items, 25 per API call with
    /// a pause between calls. `None` leaves a field as it is; an empty
    /// value removes it. Returns one result per item. Blocking.
    pub fn set_metadata(
        &self,
        items: &[MetadataChange],
    ) -> Result<Vec<Result<(), String>>, String> {
        let client = self.client()?;
        let mut results: Vec<Result<(), String>> = Vec::with_capacity(items.len());
        for (index, chunk) in items.chunks(25).enumerate() {
            if index > 0 {
                std::thread::sleep(Duration::from_secs(1));
            }
            let mut nodes = Vec::new();
            let mut slots = Vec::new();
            for (path, description, tags) in chunk {
                let checked = check_metadata(description.as_deref(), tags.as_deref())
                    .and_then(|()| self.node(path));
                match checked {
                    Ok(node) => {
                        slots.push(results.len());
                        results.push(Ok(()));
                        nodes.push((node, metadata_updates(description.as_deref(), tags.as_deref())));
                    }
                    Err(err) => results.push(Err(err)),
                }
            }
            if nodes.is_empty() {
                continue;
            }
            let changes: Vec<(&mega::Node, HashMap<String, Option<String>>)> = nodes
                .iter()
                .map(|(node, updates)| (node, updates.clone()))
                .collect();
            let done = self
                .runtime
                .handle()
                .block_on(client.set_attributes(&changes))
                .map_err(|err| describe(&err))?;
            for (slot, result) in slots.into_iter().zip(done) {
                results[slot] = result.map_err(|err| describe(&err));
            }
        }
        Ok(results)
    }
}

/// MEGA allows almost any name; refuse the ones that break paths here.
fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(format!("Not a usable name: {name:?}"));
    }
    Ok(())
}

fn futures_util_empty() -> tokio_util::compat::Compat<tokio::io::Empty> {
    use tokio_util::compat::TokioAsyncReadCompatExt;
    tokio::io::empty().compat()
}

/// Files and bytes under a local path, for progress. Links are not followed.
fn local_totals(path: &Path) -> (u64, u64) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (0, 0);
    };
    if meta.is_file() {
        return (1, meta.len());
    }
    if !meta.is_dir() {
        return (0, 0);
    }
    let mut totals = (0, 0);
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let (files, bytes) = local_totals(&entry.path());
            totals.0 += files;
            totals.1 += bytes;
        }
    }
    totals
}

/// Upload a file, or a folder and everything in it.
async fn upload_tree(
    client: &mega::Client,
    namer: &Namer,
    parent: &str,
    path: &Path,
    name: &str,
    progress: &Arc<Progress>,
) -> Result<(), String> {
    use tokio_util::compat::TokioAsyncReadCompatExt;
    let meta = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|err| format!("{}: {err}", path.display()))?;
    if meta.is_dir() {
        let handle = client
            .create_folder_by_handle(parent, &stored(namer, name)?)
            .await
            .map_err(|err| format!("Creating {name} on MEGA: {}", describe(&err)))?;
        let mut entries = tokio::fs::read_dir(path)
            .await
            .map_err(|err| format!("{}: {err}", path.display()))?;
        let mut children = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            children.push(entry.path());
        }
        for child in children {
            let child_name = child
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if progress.is_cancelled() {
                break;
            }
            Box::pin(upload_tree(client, namer, &handle, &child, &child_name, progress)).await?;
        }
        return Ok(());
    }
    if !meta.is_file() {
        // Links, sockets and devices have no place on MEGA.
        return Ok(());
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|err| format!("{}: {err}", path.display()))?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|age| chrono::DateTime::from_timestamp(age.as_secs() as i64, 0))
        .map(mega::LastModified::Set)
        .unwrap_or(mega::LastModified::Now);
    let reader = Counted {
        inner: file,
        progress: Some(Arc::clone(progress)),
    };
    client
        .upload_by_handle(parent, &stored(namer, name)?, meta.len(), reader.compat(), modified)
        .await
        .map_err(|err| format!("Uploading {name}: {}", describe(&err)))?;
    progress.files_done.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reading a MEGA file from the middle must decrypt as if read from
    /// the start. openssl is the second opinion on AES-128-CTR.
    #[test]
    fn a_range_decrypts_like_the_whole_file() {
        use std::io::Write;
        let plain: Vec<u8> = (0..100_000u32).map(|n| (n * 31 % 251) as u8).collect();
        let key = *b"0123456789abcdef";
        let iv = *b"MEGAnonc";
        let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let child = Command::new("openssl")
            .args(["enc", "-aes-128-ctr", "-K", &hex(&key), "-iv"])
            .arg(format!("{}{}", hex(&iv), "00".repeat(8)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else {
            eprintln!("skipped: no openssl");
            return;
        };
        let mut stdin = child.stdin.take().unwrap();
        let input = plain.clone();
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let cipher = child.wait_with_output().unwrap().stdout;
        writer.join().unwrap().unwrap();
        assert_eq!(cipher.len(), plain.len());
        assert_ne!(cipher, plain);

        // Starts inside a block, on a block edge, at zero and at the end.
        for start in [0usize, 16, 12_345, 65_536 + 7, 99_999, 100_000] {
            let rest = futures::io::Cursor::new(cipher[start..].to_vec());
            let mut reader =
                mega::RangeReader::new(Some(Box::pin(rest)), &key, &iv, start as u64, plain.len() as u64)
                    .unwrap();
            let mut out = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let count = futures::executor::block_on(reader.read(&mut buf)).unwrap();
                if count == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..count]);
            }
            assert_eq!(out, plain[start..], "from byte {start}");
        }
    }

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

    #[test]
    fn cache_seal_round_trip() {
        let key = [7u8; 32];
        let sealed = seal(&key, b"tree").unwrap();
        assert_ne!(&sealed[12..], b"tree");
        assert_eq!(unseal(&key, &sealed).as_deref(), Some(&b"tree"[..]));
        // A wrong key or a changed byte is refused, not misread.
        assert_eq!(unseal(&[8u8; 32], &sealed), None);
        let mut bad = sealed.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert_eq!(unseal(&key, &bad), None);
        assert_eq!(unseal(&key, b"short"), None);
    }

    #[test]
    fn progress_text() {
        let progress = Progress::new("Uploading", 3, 2048);
        progress.bytes_done.store(1024, Ordering::Relaxed);
        progress.files_done.store(1, Ordering::Relaxed);
        let text = progress.text();
        assert!(text.starts_with("Uploading 2 of 3"), "{text}");
        assert!(text.contains(" of 2.0 KB"), "{text}");
    }

    #[test]
    fn local_totals_counts_files_not_links() {
        let dir = std::env::temp_dir().join(format!("beefile-totals-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a"), b"12345").unwrap();
        std::fs::write(dir.join("sub/b"), b"123").unwrap();
        std::os::unix::fs::symlink(dir.join("a"), dir.join("link")).unwrap();
        assert_eq!(local_totals(&dir), (2, 8));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
