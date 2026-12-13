//! mega-probe: logs in to MEGA with the `mega` and `megalib` crates and times
//! what BeeFile would need: login, loading the whole file tree, listing a
//! folder, and (optionally) downloading one file.
//!
//! Read-only. It never creates, changes, or deletes anything in the account.
//! The password is asked for without echo and never written anywhere.
//!
//!   cargo run --release -- [--lib mega|megalib|both] [--email you@example.com]
//!                          [--mfa] [--download "Folder/file.bin"] [--workers N]

use std::io::Write;
use std::time::{Duration, Instant};

const USAGE: &str = "\
usage: mega-probe [--lib mega|megalib|both] [--email ADDRESS] [--mfa]
                  [--download PATH] [--workers N] [--logout]

  --lib        which crate to test (default: both, one after the other)
  --email      account email (asked for when missing)
  --mfa        ask for a 2FA code (only the mega crate supports 2FA)
  --download   a file path inside the Cloud Drive, such as Photos/a.jpg,
               downloaded to ./probe-downloads to measure speed
  --workers    parallel transfer workers for megalib (default 4)
  --logout     end the saved sessions and delete them, then stop

The first run logs in with your password (asked for without echo) and saves
the session in ~/.local/state/mega-probe/, readable only by you. Later runs
reuse it and do not log in again. Repeated logins can make MEGA block the
account for a while (error -16).";

struct Args {
    lib: String,
    email: Option<String>,
    mfa: bool,
    download: Option<String>,
    workers: usize,
    logout: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        lib: "both".into(),
        email: None,
        mfa: false,
        download: None,
        workers: 4,
        logout: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--lib" => args.lib = value("--lib")?,
            "--email" => args.email = Some(value("--email")?),
            "--mfa" => args.mfa = true,
            "--logout" => args.logout = true,
            "--download" => args.download = Some(value("--download")?),
            "--workers" => {
                args.workers = value("--workers")?
                    .parse()
                    .map_err(|_| "--workers needs a number".to_string())?
            }
            "-h" | "--help" => return Err(String::new()),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if !matches!(args.lib.as_str(), "mega" | "megalib" | "both") {
        return Err("--lib must be mega, megalib, or both".into());
    }
    Ok(args)
}

/// What one crate managed, for the summary table.
#[derive(Default)]
struct Report {
    lib: &'static str,
    login: Option<Duration>,
    tree: Option<Duration>,
    files: u64,
    folders: u64,
    bytes: u64,
    root_children: usize,
    list_root: Option<Duration>,
    /// megalib only: time to apply changes after the cached snapshot, and whether it got there.
    catch_up: Option<(Duration, bool)>,
    rss_growth_mb: Option<f64>,
    quota: Option<(u64, u64)>,
    download: Option<(u64, Duration)>,
    error: Option<String>,
}

#[tokio::main]
async fn main() {
    let args = match parse_args() {
        Ok(args) => args,
        Err(err) => {
            if !err.is_empty() {
                eprintln!("{err}\n");
            }
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    let mut creds = Creds {
        email: args.email.clone(),
        password: None,
        mfa: args.mfa,
    };
    let use_mega = args.lib == "mega" || args.lib == "both";
    let use_megalib = args.lib == "megalib" || args.lib == "both";

    if args.logout {
        if use_mega {
            logout_mega().await;
        }
        if use_megalib {
            logout_megalib();
        }
        return;
    }

    let mut reports = Vec::new();
    if use_mega {
        println!("\n== mega (mega-rs) ==");
        reports.push(probe_mega(&mut creds, args.download.as_deref()).await);
    }
    if use_megalib {
        println!("\n== megalib ==");
        reports.push(probe_megalib(&mut creds, args.download.as_deref(), args.workers).await);
    }
    print_summary(&reports);
}

/// Email and password, asked for only when a crate has no saved session.
struct Creds {
    email: Option<String>,
    password: Option<String>,
    mfa: bool,
}

impl Creds {
    fn get(&mut self) -> (String, String) {
        let email = self
            .email
            .get_or_insert_with(|| prompt("MEGA email: "))
            .clone();
        let password = self
            .password
            .get_or_insert_with(|| {
                rpassword::prompt_password("MEGA password (not shown): ").unwrap_or_default()
            })
            .clone();
        if password.is_empty() {
            eprintln!("No password given.");
            std::process::exit(2);
        }
        (email, password)
    }
}

/// `~/.local/state/mega-probe/<lib>.session`, or under `$XDG_STATE_HOME`.
fn session_file(lib: &str) -> std::path::PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join(".local/state")
        });
    base.join("mega-probe").join(format!("{lib}.session"))
}

/// The session file holds keys to the account, so only the owner may read it.
fn lock_down(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).ok();
    }
    if path.exists() {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).ok();
    }
}

fn write_secret(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    lock_down(path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(text.as_bytes())
}

async fn logout_mega() {
    let path = session_file("mega");
    let Ok(saved) = std::fs::read_to_string(&path) else {
        println!("mega: no saved session");
        return;
    };
    match mega::Client::builder().build(reqwest::Client::new()) {
        Ok(mut client) => match client.resume_session(saved.trim()).await {
            Ok(()) => match client.logout().await {
                Ok(()) => println!("mega: logged out, session ended on MEGA"),
                Err(err) => println!("mega: logout failed: {err}"),
            },
            Err(err) => println!("mega: saved session no longer valid ({err})"),
        },
        Err(err) => println!("mega: {err}"),
    }
    std::fs::remove_file(&path).ok();
}

fn logout_megalib() {
    let path = session_file("megalib");
    if std::fs::remove_file(&path).is_ok() {
        println!(
            "megalib: saved session deleted. megalib cannot log out, so close its \
             session on mega.nz under Settings > Security > Sessions."
        );
    } else {
        println!("megalib: no saved session");
    }
}

fn prompt(label: &str) -> String {
    print!("{label}");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).ok();
    line.trim().to_string()
}

async fn probe_mega(creds: &mut Creds, download: Option<&str>) -> Report {
    let mut report = Report {
        lib: "mega",
        ..Report::default()
    };
    let mut client = match mega::Client::builder().build(reqwest::Client::new()) {
        Ok(client) => client,
        Err(err) => {
            report.error = Some(format!("client: {err}"));
            return report;
        }
    };

    let path = session_file("mega");
    let started = Instant::now();
    let resumed = match std::fs::read_to_string(&path) {
        Ok(saved) => match client.resume_session(saved.trim()).await {
            Ok(()) => true,
            Err(err) => {
                println!("saved session no longer valid ({err}), logging in again");
                false
            }
        },
        Err(_) => false,
    };
    if resumed {
        report.login = Some(step("resumed saved session", started));
    } else {
        let (email, password) = creds.get();
        let mfa = creds.mfa.then(|| prompt("2FA code: "));
        let started = Instant::now();
        if let Err(err) = client.login(&email, &password, mfa.as_deref()).await {
            report.error = Some(format!("login: {err}"));
            println!("login failed: {err}");
            return report;
        }
        report.login = Some(step("login", started));
        match client.serialize_session().await {
            Ok(saved) => match write_secret(&path, &saved) {
                Ok(()) => println!("session saved to {}", path.display()),
                Err(err) => println!("could not save the session: {err}"),
            },
            Err(err) => println!("could not serialize the session: {err}"),
        }
    }

    if let Ok(quota) = client.get_storage_quotas().await {
        report.quota = Some((quota.memory_used, quota.memory_total));
    }

    let rss_before = rss_mb();
    let started = Instant::now();
    let nodes = match client.fetch_own_nodes().await {
        Ok(nodes) => nodes,
        Err(err) => {
            report.error = Some(format!("fetch tree: {err}"));
            println!("fetching the tree failed: {err}");
            return report;
        }
    };
    report.tree = Some(step("load whole file tree", started));
    report.rss_growth_mb = rss_before.zip(rss_mb()).map(|(a, b)| b - a);

    for node in nodes.iter() {
        if node.kind().is_folder() {
            report.folders += 1;
        } else if node.kind().is_file() {
            report.files += 1;
            report.bytes += node.size();
        }
    }

    if let Some(root) = nodes.cloud_drive() {
        let started = Instant::now();
        let mut names: Vec<(&str, bool)> = root
            .children()
            .iter()
            .filter_map(|handle| nodes.get_node_by_handle(handle))
            .map(|node| (node.name(), node.kind().is_folder()))
            .collect();
        names.sort();
        report.list_root = Some(started.elapsed());
        report.root_children = names.len();
        print_root(names.iter().map(|(name, dir)| (name.to_string(), *dir)));

        if let Some(path) = download {
            // Same matching as for megalib: exact name first, then ignoring case.
            let mut node = root;
            let mut reached = "Cloud Drive".to_string();
            let mut missing: Option<Vec<String>> = None;
            for name in path.trim_matches('/').split('/') {
                let children: Vec<&mega::Node> = node
                    .children()
                    .iter()
                    .filter_map(|handle| nodes.get_node_by_handle(handle))
                    .collect();
                let child = children
                    .iter()
                    .find(|child| child.name() == name)
                    .or_else(|| children.iter().find(|child| child.name().eq_ignore_ascii_case(name)));
                match child {
                    Some(child) => {
                        reached = format!("{reached}/{}", child.name());
                        node = child;
                    }
                    None => {
                        missing = Some(children.iter().map(|child| format!("{:?}", child.name())).collect());
                        break;
                    }
                }
            }
            let found = if let Some(names) = missing {
                println!("download: nothing named like that inside {reached}");
                println!("  it holds {} items: {}", names.len(), names.iter().take(20).cloned().collect::<Vec<_>>().join(", "));
                None
            } else {
                Some(node)
            };
            match found {
                Some(node) if node.kind().is_file() => {
                    let out = out_path("mega", node.name());
                    let started = Instant::now();
                    let result = async {
                        let file = tokio::fs::File::create(&out).await?;
                        use tokio_util::compat::TokioAsyncWriteCompatExt;
                        client
                            .download_node(node, file.compat_write())
                            .await
                            .map_err(std::io::Error::other)
                    }
                    .await;
                    match result {
                        Ok(()) => {
                            let took = started.elapsed();
                            println!(
                                "downloaded {} in {} ({})",
                                size(node.size()),
                                secs(took),
                                rate(node.size(), took)
                            );
                            report.download = Some((node.size(), took));
                        }
                        Err(err) => println!("download failed: {err}"),
                    }
                }
                Some(node) => println!("download: {} is a folder, not a file", node.name()),
                None => {}
            }
        }
    }

    // The session stays open for the next run. `--logout` ends it.
    report
}

/// Walks a Cloud Drive path in megalib's tree, one name at a time, ignoring
/// case. On a miss it returns the names it found in the last folder it reached.
async fn find_megalib(
    session: &megalib::SessionHandle,
    path: &str,
) -> Result<megalib::Node, (String, Vec<String>)> {
    use megalib::NodeType;
    let root = session
        .root_nodes()
        .await
        .ok()
        .and_then(|roots| roots.into_iter().find(|node| node.node_type == NodeType::Root))
        .ok_or_else(|| ("Cloud Drive".to_string(), Vec::new()))?;
    let mut node = root;
    let mut reached = "Cloud Drive".to_string();
    for name in path.trim_matches('/').split('/') {
        let children = session
            .children_by_handle(&node.handle)
            .await
            .unwrap_or_default();
        let found = children
            .iter()
            .find(|child| child.name == name)
            .or_else(|| children.iter().find(|child| child.name.eq_ignore_ascii_case(name)))
            .cloned();
        match found {
            Some(child) => {
                reached = format!("{reached}/{}", child.name);
                node = child;
            }
            None => {
                let names = children.iter().map(|child| format!("{:?}", child.name)).collect();
                return Err((reached, names));
            }
        }
    }
    Ok(node)
}

async fn stat_path(session: &megalib::SessionHandle, path: &str) -> bool {
    find_megalib(session, path).await.is_ok()
}

/// megalib prints MEGA's -16 (blocked) as "Over quota". Say what it is.
fn describe_megalib_error(err: &megalib::MegaError) -> String {
    let text = err.to_string();
    if text.contains("-16") {
        format!(
            "{text} — MEGA code -16 means the account or login is blocked (EBLOCKED), \
             often after many logins. Log in at mega.nz and check your email."
        )
    } else {
        text
    }
}

async fn probe_megalib(creds: &mut Creds, download: Option<&str>, workers: usize) -> Report {
    use megalib::{NodeType, SessionHandle};
    let mut report = Report {
        lib: "megalib",
        ..Report::default()
    };

    let path = session_file("megalib");
    lock_down(&path);
    let started = Instant::now();
    let resumed = match SessionHandle::load(&path).await {
        Ok(Some(session)) => Some(session),
        Ok(None) => None,
        Err(err) => {
            println!("saved session could not be loaded ({err}), logging in again");
            None
        }
    };
    let session = match resumed {
        Some(session) => {
            report.login = Some(step("resumed saved session", started));
            session
        }
        None => {
            let (email, password) = creds.get();
            let started = Instant::now();
            let session = match SessionHandle::login(&email, &password).await {
                Ok(session) => session,
                Err(err) => {
                    report.error = Some(format!("login: {}", describe_megalib_error(&err)));
                    println!("login failed: {}", describe_megalib_error(&err));
                    return report;
                }
            };
            report.login = Some(step("login", started));
            match session.save(&path).await {
                Ok(()) => {
                    lock_down(&path);
                    println!("session saved to {}", path.display());
                }
                Err(err) => println!("could not save the session: {err}"),
            }
            session
        }
    };

    if let Ok(quota) = session.quota().await {
        report.quota = Some((quota.used, quota.total));
    }

    let rss_before = rss_mb();
    let started = Instant::now();
    if let Err(err) = session.fetch_nodes().await {
        report.error = Some(format!("fetch tree: {err}"));
        println!("fetching the tree failed: {err}");
        return report;
    }
    report.tree = Some(step("load whole file tree", started));
    report.rss_growth_mb = rss_before.zip(rss_mb()).map(|(a, b)| b - a);

    // megalib asks for MEGA's cached snapshot ("ca": 1) and then applies the
    // changes since it from the change feed, in the background. Wait for that.
    let started = Instant::now();
    let mut last = session.nodes().await.map(|all| all.len()).unwrap_or(0);
    let mut stable_since = Instant::now();
    let caught_up = loop {
        if let Some(path) = download {
            if stat_path(&session, path).await {
                break true;
            }
        } else if stable_since.elapsed() >= Duration::from_secs(3) {
            break true;
        }
        if started.elapsed() >= Duration::from_secs(60) {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = session.nodes().await.map(|all| all.len()).unwrap_or(0);
        if now != last {
            last = now;
            stable_since = Instant::now();
        }
    };
    let took = started.elapsed();
    if caught_up {
        println!("caught up with recent changes: {}", secs(took));
    } else {
        println!("still not caught up after {}", secs(took));
    }
    report.catch_up = Some((took, caught_up));

    if let Ok(all) = session.nodes().await {
        for node in &all {
            match node.node_type {
                NodeType::Folder => report.folders += 1,
                NodeType::File => {
                    report.files += 1;
                    report.bytes += node.size;
                }
                _ => {}
            }
        }
    }

    let root = session.root_nodes().await.ok().and_then(|roots| {
        roots
            .into_iter()
            .find(|node| node.node_type == NodeType::Root)
    });
    let Some(root) = root else {
        println!("no Cloud Drive root found");
        return report;
    };
    let started = Instant::now();
    let children = session
        .children_by_handle(&root.handle)
        .await
        .unwrap_or_default();
    report.list_root = Some(started.elapsed());
    report.root_children = children.len();
    let mut names: Vec<(String, bool)> = children
        .iter()
        .map(|node| (node.name.clone(), node.node_type == NodeType::Folder))
        .collect();
    names.sort();
    print_root(names.into_iter());

    if let Some(path) = download {
        match find_megalib(&session, path).await {
            Err((reached, names)) => {
                println!("download: nothing named like that inside {reached}");
                println!("  it holds {} items: {}", names.len(), names.iter().take(20).cloned().collect::<Vec<_>>().join(", "));
            }
            Ok(node) if node.node_type == NodeType::File => {
                session.set_workers(workers.max(1)).await.ok();
                let out = out_path("megalib", &node.name);
                let started = Instant::now();
                match session.download_to_file(&node, &out).await {
                    Ok(()) => {
                        let took = started.elapsed();
                        println!(
                            "downloaded {} in {} ({}, {workers} workers)",
                            size(node.size),
                            secs(took),
                            rate(node.size, took)
                        );
                        report.download = Some((node.size, took));
                    }
                    Err(err) => println!("download failed: {err}"),
                }
            }
            Ok(node) => println!("download: {} is a folder, not a file", node.name),
        }
    }
    report
}

fn print_root(names: impl Iterator<Item = (String, bool)>) {
    let names: Vec<_> = names.collect();
    println!("Cloud Drive has {} items at the top:", names.len());
    for (name, dir) in names.iter().take(15) {
        println!("  {}{}", name, if *dir { "/" } else { "" });
    }
    if names.len() > 15 {
        println!("  … {} more", names.len() - 15);
    }
}

fn print_summary(reports: &[Report]) {
    println!("\n== summary ==");
    let opt = |d: Option<Duration>| d.map(secs).unwrap_or_else(|| "-".into());
    let rows: [(&str, Box<dyn Fn(&Report) -> String>); 10] = [
        ("login", Box::new(|r| opt(r.login))),
        ("load file tree", Box::new(|r| opt(r.tree))),
        ("then catch up", Box::new(|r| match r.catch_up {
            Some((took, true)) => secs(took),
            Some((took, false)) => format!("not after {}", secs(took)),
            None => "-".into(),
        })),
        ("list Cloud Drive top", Box::new(|r| {
            r.list_root
                .map(|d| format!("{:.2} ms", d.as_secs_f64() * 1000.0))
                .unwrap_or_else(|| "-".into())
        })),
        ("folders / files", Box::new(|r| format!("{} / {}", r.folders, r.files))),
        ("bytes in files", Box::new(|r| size(r.bytes))),
        ("quota used / total", Box::new(|r| {
            r.quota
                .map(|(used, total)| format!("{} / {}", size(used), size(total)))
                .unwrap_or_else(|| "-".into())
        })),
        ("memory for the tree", Box::new(|r| {
            r.rss_growth_mb
                .map(|mb| format!("~{mb:.0} MB"))
                .unwrap_or_else(|| "-".into())
        })),
        ("download", Box::new(|r| {
            r.download
                .map(|(bytes, took)| format!("{} in {} ({})", size(bytes), secs(took), rate(bytes, took)))
                .unwrap_or_else(|| "-".into())
        })),
        ("error", Box::new(|r| r.error.clone().unwrap_or_else(|| "none".into()))),
    ];
    print!("{:<22}", "");
    for report in reports {
        print!("{:<34}", report.lib);
    }
    println!();
    for (label, cell) in rows.iter() {
        print!("{label:<22}");
        for report in reports {
            print!("{:<34}", cell(report));
        }
        println!();
    }
    println!(
        "\nThe tree was loaded at about {} items/s by the faster crate.",
        reports
            .iter()
            .filter_map(|r| r.tree.map(|t| (r.files + r.folders) as f64 / t.as_secs_f64().max(1e-3)))
            .fold(0.0f64, f64::max)
            .round()
    );
}

fn step(label: &str, started: Instant) -> Duration {
    let took = started.elapsed();
    println!("{label}: {}", secs(took));
    took
}

/// Resident memory of this process, from /proc.
fn rss_mb() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    let kb: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024.0)
}

fn out_path(lib: &str, name: &str) -> std::path::PathBuf {
    let dir = std::path::Path::new("probe-downloads").join(lib);
    std::fs::create_dir_all(&dir).ok();
    dir.join(name.replace('/', "_"))
}

fn secs(d: Duration) -> String {
    format!("{:.2} s", d.as_secs_f64())
}

fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn rate(bytes: u64, took: Duration) -> String {
    format!("{}/s", size((bytes as f64 / took.as_secs_f64().max(1e-3)) as u64))
}

// The vendored crate's own tests need its dev-dependencies, so the hashcash
// tests run from here.
#[cfg(test)]
#[path = "../../../vendor/mega/src/hashcash.rs"]
#[allow(dead_code)]
mod hashcash;
