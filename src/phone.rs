//! Photos from an iPhone to MEGA.
//!
//! The phone is found by its USB id. GVFS (`gvfs-afc`) mounts it as a normal
//! folder, so it can be browsed, and photos go from the phone to MEGA without
//! filling this disk. Nothing on the phone is changed or deleted.
//!
//! An import only takes what is new. A log per phone holds every file that
//! is safely on MEGA; whatever is not in it is looked up on MEGA by its
//! original name and size, so photos that got there another way are not sent
//! twice. The upload itself is a media plan, run by the code of the MCP
//! server, in a process of its own (`beefile --import-phone`): closing the
//! window does not stop it, and it shows on the Tasks page.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::cloud::{self, Mega};
use crate::format::format_size;
use crate::mcp;
use crate::media::{self, MediaKind, Plan, PlanOptions, Scan, Status, Taken};

/// The job kind, and how its id starts, on the Tasks page.
pub const JOB: &str = "phone_import";
const PATTERN: &str = "{year}/{month}";
const DEFAULT_DEST: &str = "mega:/Photos";
/// Time to unlock the phone and tap Trust.
const MOUNT_WAIT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// The phone

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Phone {
    pub udid: String,
    /// iPhone, iPad
    pub name: String,
}

/// iPhones and iPads on USB. A few small reads in /sys: cheap to call often.
pub fn connected() -> Vec<Phone> {
    connected_in(Path::new("/sys/bus/usb/devices"))
}

fn connected_in(devices: &Path) -> Vec<Phone> {
    let Ok(entries) = std::fs::read_dir(devices) else { return Vec::new() };
    let mut out: Vec<Phone> = entries
        .flatten()
        .filter_map(|entry| {
            let read = |name: &str| {
                std::fs::read_to_string(entry.path().join(name)).map(|text| text.trim().to_string()).ok()
            };
            if read("idVendor")? != "05ac" {
                return None;
            }
            let name = read("product")?;
            if !["iPhone", "iPad", "iPod"].iter().any(|kind| name.starts_with(kind)) {
                return None;
            }
            Some(Phone { udid: udid(&read("serial")?), name })
        })
        .collect();
    out.sort_by(|a, b| a.udid.cmp(&b.udid));
    out
}

/// USB leaves out the dash that newer ids have after the first 8 digits.
fn udid(serial: &str) -> String {
    if serial.len() == 24 && serial.is_ascii() {
        format!("{}-{}", &serial[..8], &serial[8..])
    } else {
        serial.to_string()
    }
}

fn gvfs_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        // SAFETY: getuid has no preconditions.
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() })))
        .join("gvfs")
}

/// The phone's folder when it is mounted. Other `port=` mounts of the same
/// phone are the documents of its apps.
fn mounted_in(gvfs: &Path, udid: &str) -> Option<PathBuf> {
    std::fs::read_dir(gvfs).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        let mut parts = name.strip_prefix("afc:")?.split(',');
        let ours = parts.next()?.strip_prefix("host=")?.eq_ignore_ascii_case(udid);
        (ours && parts.all(|part| !part.starts_with("port=") || part == "port=1")).then(|| entry.path())
    })
}

/// The phone as a folder, mounted when it is not yet. Blocking.
pub fn mount(phone: &Phone) -> Result<PathBuf, String> {
    let gvfs = gvfs_dir();
    if let Some(root) = mounted_in(&gvfs, &phone.udid) {
        // A mount left from before the phone was unplugged does not list.
        if root.join("DCIM").is_dir() {
            return Ok(root);
        }
    }
    let mut child = Command::new("gio")
        .args(["mount", &format!("afc://{}/", phone.udid)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("Opening the {} needs gio (packages glib2 and gvfs-afc): {err}", phone.name))?;
    let deadline = Instant::now() + MOUNT_WAIT;
    while child.try_wait().map_err(|err| err.to_string())?.is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(unlock_hint(phone, "no answer"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let mut said = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut said);
    }
    // "Already mounted" is an error to gio; the folder decides.
    let Some(root) = mounted_in(&gvfs, &phone.udid) else {
        if said.to_lowercase().contains("not supported") {
            return Err(format!("Opening the {} needs the gvfs-afc package", phone.name));
        }
        return Err(unlock_hint(phone, said.trim()));
    };
    if !root.join("DCIM").is_dir() {
        return Err(unlock_hint(phone, "its photos cannot be read"));
    }
    Ok(root)
}

fn unlock_hint(phone: &Phone, why: &str) -> String {
    format!("Unlock the {}, tap Trust if it asks, then try again ({why})", phone.name)
}

// ---------------------------------------------------------------------------
// What is on it

#[derive(Clone, Debug)]
pub struct Found {
    pub path: PathBuf,
    /// Below the phone's root: DCIM/100APPLE/IMG_0001.HEIC
    rel: String,
    pub size: u64,
    mtime: i64,
}

impl Found {
    fn key(&self) -> Key {
        (self.rel.clone(), self.size, self.mtime)
    }
}

/// Every photo and video:
/// - DCIM: the camera roll, with the video half of Live Photos.
/// - PhotoData/CPLAssets: iCloud photos taken on other devices.
/// - PhotoData/Mutations: the edited version of an edited photo.
///
/// A folder that cannot be read is an error, never fewer photos.
fn photos(root: &Path) -> Result<Vec<Found>, String> {
    let mut out = Vec::new();
    for (folder, edits) in [("DCIM", false), ("PhotoData/CPLAssets", false), ("PhotoData/Mutations", true)] {
        let top = root.join(folder);
        if folder != "DCIM" && !top.is_dir() {
            continue;
        }
        let mut stack = vec![top];
        while let Some(dir) = stack.pop() {
            let failed = |err: std::io::Error| format!("Reading {}: {err}", dir.display());
            for entry in std::fs::read_dir(&dir).map_err(failed)? {
                let entry = entry.map_err(failed)?;
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let meta = entry.metadata().map_err(failed)?;
                if name.starts_with('.') {
                    continue;
                }
                if meta.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !meta.is_file() || meta.len() == 0 || media::media_kind(&path) == MediaKind::Other {
                    continue;
                }
                if edits && !name.starts_with("FullSizeRender.") {
                    continue;
                }
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |age| age.as_secs() as i64);
                let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned();
                out.push(Found { path, rel, size: meta.len(), mtime });
            }
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(out)
}

/// The name a photo goes by. An edit is called FullSizeRender in a folder
/// named after its photo: …/IMG_0012/Adjustments/FullSizeRender.heic.
fn known_as(path: &Path) -> PathBuf {
    let edit_of = path
        .file_stem()
        .filter(|stem| *stem == "FullSizeRender")
        .and_then(|_| path.parent()?.parent()?.file_name());
    match edit_of {
        Some(photo) => {
            PathBuf::from(format!("{}_edited.{}", photo.to_string_lossy(), media::extension(path)))
        }
        None => PathBuf::from(path.file_name().unwrap_or_default()),
    }
}

// ---------------------------------------------------------------------------
// The log of what is on MEGA

type Key = (String, u64, i64);

#[derive(Serialize, Deserialize)]
struct Line {
    path: String,
    size: u64,
    mtime: i64,
    dest: String,
}

/// One JSON line per file, written as soon as it is on MEGA, so a run that
/// is cut off loses nothing.
struct Log {
    file: File,
    done: HashSet<Key>,
}

fn phone_dir() -> PathBuf {
    cloud::state_dir().join("phone")
}

fn log_file(udid: &str) -> PathBuf {
    phone_dir().join(format!("{}.jsonl", udid.replace(['/', '.'], "_")))
}

fn read_log(path: &Path) -> Result<HashSet<Key>, String> {
    let text = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    Ok(text
        .lines()
        .filter_map(|line| serde_json::from_str::<Line>(line).ok())
        .map(|line| (line.path, line.size, line.mtime))
        .collect())
}

impl Log {
    /// Locked while open: one import per phone at a time.
    fn open(path: &Path) -> Result<Self, String> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        let failed = |err: std::io::Error| format!("{}: {err}", path.display());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(failed)?;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        let mut file = File::options().read(true).append(true).create(true).open(path).map_err(failed)?;
        // SAFETY: the descriptor is open for as long as `file` lives.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("An import from this phone is already running".into());
        }
        // A line cut off by a crash must not swallow the next one.
        let mut last = [b'\n'];
        if file.seek(SeekFrom::End(-1)).is_ok() {
            file.read_exact(&mut last).map_err(failed)?;
        }
        if last != [b'\n'] {
            file.write_all(b"\n").map_err(failed)?;
        }
        let done = read_log(path)?;
        Ok(Self { file, done })
    }

    fn add(&mut self, key: &Key, dest: &Path) -> Result<(), String> {
        if !self.done.insert(key.clone()) {
            return Ok(());
        }
        let line = Line {
            path: key.0.clone(),
            size: key.1,
            mtime: key.2,
            dest: dest.display().to_string(),
        };
        let text = serde_json::to_string(&line).map_err(|err| err.to_string())? + "\n";
        self.file.write_all(text.as_bytes()).map_err(|err| format!("The import log: {err}"))
    }
}

/// What an import would do.
#[derive(Clone, Debug)]
pub struct Check {
    pub new: usize,
    pub bytes: u64,
    pub total: usize,
}

/// Mount the phone and count what is not imported yet. Blocking.
pub fn check(phone: &Phone) -> Result<Check, String> {
    let all = photos(&mount(phone)?)?;
    let done = read_log(&log_file(&phone.udid))?;
    let new: Vec<&Found> = all.iter().filter(|found| !done.contains(&found.key())).collect();
    Ok(Check {
        new: new.len(),
        bytes: new.iter().map(|found| found.size).sum(),
        total: all.len(),
    })
}

// ---------------------------------------------------------------------------
// Where it goes

fn dest_file() -> PathBuf {
    crate::fsops::config_dir().join("phone-import")
}

/// The MEGA folder chosen last; before the first import, the folder of the
/// newest photo import plan.
pub fn destination() -> String {
    std::fs::read_to_string(dest_file())
        .ok()
        .and_then(|text| parse_dest(&text).ok())
        .or_else(|| {
            let plans = media::plan_path("x").parent()?.to_path_buf();
            let newest = std::fs::read_dir(plans)
                .ok()?
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                .max()?;
            let plan: Plan = media::load(&newest).ok()?;
            Some(plan.dest_root)
        })
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| DEFAULT_DEST.into())
}

/// `mega:/Fotos`, or just `Fotos`.
pub fn parse_dest(text: &str) -> Result<PathBuf, String> {
    let text = text.trim();
    let below = text.strip_prefix(cloud::ROOT).unwrap_or(text).trim_matches('/');
    if below.is_empty() || below.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return Err("Name a folder on MEGA, such as mega:/Photos".into());
    }
    Ok(cloud::root().join(below))
}

// ---------------------------------------------------------------------------
// The import

/// Dates the way a phone needs them. Videos: the clock where they were
/// recorded, not UTC. The video of a Live Photo: that of its photo, so the
/// two stay side by side. No date inside: the file's time, which the phone
/// keeps, rather than the month in a folder name.
fn fix_dates(scan: &mut Scan) {
    let pair = |path: &Path| path.with_extension("");
    let photos: HashMap<PathBuf, String> = scan
        .files
        .iter()
        .filter(|file| file.kind == MediaKind::Image && file.date_source.as_deref() == Some("exif"))
        .filter_map(|file| Some((pair(&file.path), file.taken.clone()?)))
        .collect();
    for file in &mut scan.files {
        if file.kind == MediaKind::Video {
            let taken = photos.get(&pair(&file.path)).cloned().or_else(|| {
                media::apple_video_taken(&file.path)
                    .or_else(|| media::video_unix(&file.path).and_then(Taken::from_unix_local))
                    .map(|taken| taken.text())
            });
            if taken.is_some() {
                file.taken = taken;
                file.date_source = Some("video".into());
            }
        }
        if matches!(file.date_source.as_deref(), None | Some("folder") | Some("file-time")) {
            let modified = std::fs::metadata(&file.path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .and_then(|age| Taken::from_unix_local(age.as_secs() as i64));
            if let Some(modified) = modified {
                file.taken = Some(modified.text());
                file.date_source = Some("file-time".into());
            }
        }
    }
}

/// Names of the photos and videos under a MEGA folder, by size.
type OnMega = HashMap<u64, Vec<(String, PathBuf)>>;

fn on_mega(mega: &Mega, folder: &Path) -> OnMega {
    let mut out = OnMega::new();
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for item in mega.list(&dir).unwrap_or_default() {
            if item.is_dir {
                stack.push(item.path);
            } else {
                out.entry(item.size).or_default().push((item.name.to_lowercase(), item.path));
            }
        }
    }
    out
}

/// Settle every destination before anything is sent. A photo already on
/// MEGA, by original name and size, is marked `Exists`. A name taken by a
/// different photo gets a number: a photo is never dropped over its name.
fn settle(plan: &mut Plan, have: &OnMega) {
    let taken: HashSet<PathBuf> = have.values().flatten().map(|(_, path)| path.clone()).collect();
    let mut used = HashSet::new();
    // One file on MEGA vouches for one photo.
    let mut matched: HashSet<&PathBuf> = HashSet::new();
    for entry in plan.entries.iter_mut().filter(|entry| !entry.skip) {
        let name = known_as(&entry.source);
        let plain = media::file_name_for(&name, None, false).to_lowercase();
        let date = entry.taken.as_deref().and_then(Taken::parse);
        let dir = entry.dest.parent().map(Path::to_path_buf).unwrap_or_else(cloud::root);
        let full = media::file_name_for(&name, date, plan.rename);
        let dated = format!("_{plain}");
        let there = have.get(&entry.size).and_then(|items| {
            items
                .iter()
                .filter(|(_, path)| !matched.contains(path))
                .find(|(have, _)| *have == plain || have.ends_with(&dated) || *have == full.to_lowercase())
        });
        if let Some((_, path)) = there {
            matched.insert(path);
            entry.dest = path.clone();
            entry.status = Status::Exists;
            continue;
        }
        let mut dest = dir.join(&full);
        // A date written into the copy changes its size, so for those the
        // name alone has to do.
        if entry.fix_date && taken.contains(&dest) && !used.contains(&dest) {
            entry.dest = dest;
            entry.status = Status::Exists;
            continue;
        }
        let (stem, ext) = full.rsplit_once('.').unwrap_or((&full, ""));
        let mut n = 2;
        while taken.contains(&dest) || used.contains(&dest) {
            dest = dir.join(format!("{stem}_{n}.{ext}"));
            n += 1;
        }
        used.insert(dest.clone());
        entry.dest = dest;
    }
}

/// `beefile --import-phone [MEGA_FOLDER] [UDID]`
pub fn import_cli(dest: Option<String>, udid: Option<String>) -> Result<(), String> {
    let result = import(dest, udid);
    let (title, text) = match &result {
        Ok(text) => ("iPhone photos on MEGA", text),
        Err(err) => ("iPhone import stopped", err),
    };
    let _ = Command::new("notify-send").args(["-a", "BeeFile", "--", title, text]).status();
    println!("{}", result?);
    Ok(())
}

fn import(dest: Option<String>, udid: Option<String>) -> Result<String, String> {
    let dest = parse_dest(&dest.unwrap_or_else(destination))?;
    let phone = connected()
        .into_iter()
        .find(|phone| udid.as_ref().is_none_or(|udid| *udid == phone.udid))
        .ok_or("No iPhone on USB. Plug it in and unlock it.")?;
    let mut log = Log::open(&log_file(&phone.udid))?;
    stay_awake();
    mcp::run_job(JOB, JOB, true, |job| {
        job.say(format!("Looking for new photos on the {}", phone.name));
        let root = mount(&phone)?;
        let mut new = photos(&root)?;
        new.retain(|found| !log.done.contains(&found.key()));
        if new.is_empty() {
            return Ok("Nothing new: every photo was imported before".to_string());
        }
        std::fs::create_dir_all(crate::fsops::config_dir())
            .and_then(|()| std::fs::write(dest_file(), format!("{}\n", dest.display())))
            .map_err(|err| format!("{}: {err}", dest_file().display()))?;
        job.say("Connecting to MEGA");
        let (mega, _changes) = Mega::new();
        mega.connect_and_wait(Duration::from_secs(120))?;

        job.say("Reading dates");
        let paths = new.iter().map(|found| found.path.clone()).collect();
        let mut scan = media::scan_files(&root, paths, media::new_id("phone"), &job.cancel, &job.counter)?;
        fix_dates(&mut scan);
        // A phone that left during the scan gave no dates: go no further.
        still_there(&root, &phone)?;
        let options = PlanOptions {
            dest_root: dest.clone(),
            folder_pattern: PATTERN.into(),
            rename: true,
            include_videos: true,
            skip_duplicates: true,
            approximate_dates: false,
        };
        let mut plan = media::build_plan(&scan, media::new_id("plan-phone"), &options);
        settle(&mut plan, &on_mega(&mega, &dest));

        let need: u64 = plan
            .entries
            .iter()
            .filter(|entry| !entry.skip && entry.status == Status::Pending)
            .map(|entry| entry.size)
            .sum();
        if let Some((used, total)) = mega.quota() {
            let free = total.saturating_sub(used);
            if need > free {
                return Err(format!(
                    "The new photos need {}, and MEGA has {} free. Nothing was uploaded.",
                    format_size(need),
                    format_size(free)
                ));
            }
        }

        let keys: HashMap<PathBuf, Key> = new.iter().map(|found| (found.path.clone(), found.key())).collect();
        let mut safe: HashMap<PathBuf, PathBuf> = HashMap::new();
        for entry in plan.entries.iter().filter(|entry| !entry.skip && entry.status == Status::Exists) {
            log.add(&keys[&entry.source], &entry.dest)?;
            safe.insert(entry.source.clone(), entry.dest.clone());
        }
        let there = safe.len();
        let copies: Vec<(PathBuf, PathBuf)> = scan
            .files
            .iter()
            .filter_map(|file| Some((file.path.clone(), file.duplicate_of.clone()?)))
            .collect();
        media::save(&media::plan_path(&plan.id), &plan)?;
        let result = mcp::run_plan(plan, &mega, job, &mut |entry| match entry.status {
            Status::Done => {
                safe.insert(entry.source.clone(), entry.dest.clone());
                log.add(&keys[&entry.source], &entry.dest).err()
            }
            Status::Failed => still_there(&root, &phone).err(),
            _ => None,
        })?;
        // A second copy counts as imported once the first one is.
        for (copy, first) in &copies {
            if let Some(dest) = safe.get(first) {
                log.add(&keys[copy], dest)?;
            }
        }
        outcome(&result, there, &dest)
    })
}

fn still_there(root: &Path, phone: &Phone) -> Result<(), String> {
    if root.join("DCIM").is_dir() {
        return Ok(());
    }
    Err(format!(
        "The {} was disconnected. Plug it in and import again: it continues where it stopped.",
        phone.name
    ))
}

/// The run in a sentence. An error when photos are still to do.
fn outcome(result: &serde_json::Value, there: usize, dest: &Path) -> Result<String, String> {
    let count = |key: &str| result[key].as_u64().unwrap_or(0);
    let (done, failed) = (count("uploaded"), count("failed"));
    let mut text = format!("Uploaded {done} to {}", dest.display());
    if there > 0 {
        text.push_str(&format!(", {there} were already there"));
    }
    // Lost a race with another upload to the same name: looked at next time.
    let unsure = count("already_there");
    if failed + unsure > 0 {
        text.push_str(&format!(", {} not uploaded", failed + unsure));
    }
    match result["stopped"].as_str() {
        Some("cancelled") => Ok(format!("Stopped. {text}. Import again to continue")),
        Some(reason) => Err(format!("{reason} {text}")),
        None if failed + unsure > 0 => Err(format!("{text}. Import again to retry")),
        None => Ok(text),
    }
}

/// No sleep while photos upload. Ends by itself with this process.
fn stay_awake() {
    let _ = Command::new("systemd-inhibit")
        .args(["--what=idle:sleep", "--who=BeeFile", "--why=Importing iPhone photos"])
        .args(["tail", "-f", "/dev/null", &format!("--pid={}", std::process::id())])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Start the import in a process of its own, which outlives this window,
/// and wait for it. Returns its last words. Blocking.
pub fn import_apart(phone: &Phone, dest: &Path) -> Result<String, String> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    // After an update the running program's file has been replaced.
    let exe = PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)"));
    std::fs::create_dir_all(phone_dir()).map_err(|err| err.to_string())?;
    // Files, not pipes: a pipe breaks when the window closes.
    let open = |name: &str| File::create(phone_dir().join(name)).map_err(|err| err.to_string());
    let mut command = Command::new(exe);
    command
        .arg("--import-phone")
        .arg(dest)
        .arg(&phone.udid)
        .stdin(Stdio::null())
        .stdout(open("last-result")?)
        .stderr(open("last-progress")?);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let status = command.status().map_err(|err| format!("Starting the import: {err}"))?;
    let last = |name: &str| {
        std::fs::read_to_string(phone_dir().join(name))
            .ok()
            .and_then(|text| text.lines().last().map(str::to_string))
            .unwrap_or_default()
    };
    if status.success() {
        return Ok(last("last-result"));
    }
    let err = last("last-progress");
    Err(match err.strip_prefix("beefile: ") {
        Some(err) => err.to_string(),
        None => format!("The import ended early ({status}). Import again to continue."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A QuickTime file with a movie header (UTC) and Apple's local date.
    fn movie(unix: i64, local: Option<&str>) -> Vec<u8> {
        fn atom(kind: &[u8], body: &[u8]) -> Vec<u8> {
            let mut out = (body.len() as u32 + 8).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            out
        }
        let mut head = vec![0u8; 4];
        head.extend(((unix + 2_082_844_800) as u32).to_be_bytes());
        head.extend([0u8; 92]);
        let mut moov = atom(b"mvhd", &head);
        if let Some(local) = local {
            let mut keys = vec![0, 0, 0, 0, 0, 0, 0, 2];
            keys.extend(atom(b"mdta", b"com.apple.quicktime.make"));
            keys.extend(atom(b"mdta", b"com.apple.quicktime.creationdate"));
            let value = |text: &str| {
                let mut data = vec![0, 0, 0, 1, 0, 0, 0, 0];
                data.extend(text.as_bytes());
                atom(b"data", &data)
            };
            let mut list = atom(&1u32.to_be_bytes(), &value("Apple"));
            list.extend(atom(&2u32.to_be_bytes(), &value(local)));
            let mut meta = atom(b"hdlr", &[0; 24]);
            meta.extend(atom(b"keys", &keys));
            meta.extend(atom(b"ilst", &list));
            moov.extend(atom(b"meta", &meta));
        }
        let mut out = atom(b"ftyp", b"qt  \0\0\0\0qt  ");
        out.extend(atom(b"moov", &moov));
        out
    }

    fn put(root: &Path, rel: &str, body: &[u8]) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn plan_of(root: &Path) -> Plan {
        let paths = photos(root).unwrap().into_iter().map(|found| found.path).collect();
        let mut scan =
            media::scan_files(root, paths, "s".into(), &Default::default(), &Default::default()).unwrap();
        fix_dates(&mut scan);
        let options = PlanOptions {
            dest_root: PathBuf::from("mega:/Fotos"),
            folder_pattern: PATTERN.into(),
            rename: true,
            include_videos: true,
            skip_duplicates: true,
            approximate_dates: false,
        };
        media::build_plan(&scan, "p".into(), &options)
    }

    #[test]
    fn finds_iphones_on_usb() {
        let dir = tempfile::tempdir().unwrap();
        for (name, vendor, product, serial) in [
            ("1-1", "05ac", "iPhone", "00008110001234567890001E"),
            ("1-2", "05ac", "Apple Keyboard", "x"),
            ("1-3", "046d", "iPhone", "y"),
        ] {
            put(dir.path(), &format!("{name}/idVendor"), format!("{vendor}\n").as_bytes());
            put(dir.path(), &format!("{name}/product"), format!("{product}\n").as_bytes());
            put(dir.path(), &format!("{name}/serial"), format!("{serial}\n").as_bytes());
        }
        let phones = connected_in(dir.path());
        assert_eq!(phones, vec![Phone { udid: "00008110-001234567890001E".into(), name: "iPhone".into() }]);
        let old = "a".repeat(40);
        assert_eq!(udid(&old), old);
    }

    #[test]
    fn picks_the_media_mount() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["afc:host=00008110-00AB,port=3", "afc:host=00008110-00AB", "smb-share:server=x"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let found = mounted_in(dir.path(), "00008110-00ab").unwrap();
        assert_eq!(found.file_name().unwrap(), "afc:host=00008110-00AB");
        assert_eq!(mounted_in(dir.path(), "other"), None);
    }

    #[test]
    fn lists_the_camera_roll_icloud_and_edits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(photos(root).is_err(), "no DCIM is an error, not an empty phone");
        for rel in [
            "DCIM/100APPLE/IMG_0001.HEIC",
            "DCIM/100APPLE/IMG_0001.MOV",
            "DCIM/100APPLE/IMG_0001.AAE",
            "DCIM/.MISC/x.jpg/.hidden.jpg",
            "PhotoData/CPLAssets/group1/ABC.JPG",
            "PhotoData/Mutations/DCIM/100APPLE/IMG_0001/Adjustments/FullSizeRender.heic",
            "PhotoData/Mutations/DCIM/100APPLE/IMG_0001/Adjustments/SubstandardFullSizeRender.jpg",
            "PhotoData/Thumbnails/t.jpg",
        ] {
            put(root, rel, rel.as_bytes());
        }
        let rels: Vec<String> = photos(root).unwrap().into_iter().map(|found| found.rel).collect();
        assert_eq!(rels, [
            "DCIM/100APPLE/IMG_0001.HEIC",
            "DCIM/100APPLE/IMG_0001.MOV",
            "PhotoData/CPLAssets/group1/ABC.JPG",
            "PhotoData/Mutations/DCIM/100APPLE/IMG_0001/Adjustments/FullSizeRender.heic",
        ]);
        assert_eq!(known_as(Path::new(&rels[3])), Path::new("IMG_0001_edited.heic"));
    }

    #[test]
    fn videos_get_the_local_date() {
        let dir = tempfile::tempdir().unwrap();
        // 23:30 UTC on 30 April, 01:30 on 1 May where it was recorded.
        put(dir.path(), "DCIM/100APPLE/IMG_0002.MOV", &movie(1_525_131_000, Some("2018-05-01T01:30:00+0200")));
        let plan = plan_of(dir.path());
        assert_eq!(plan.entries[0].taken.as_deref(), Some("2018-05-01T01:30:00"));
        assert_eq!(plan.entries[0].dest, Path::new("mega:/Fotos/2018/05/2018-05-01_013000_IMG_0002.mov"));
        // Without Apple's date the header is used, in local time.
        put(dir.path(), "plain.mov", &movie(1_525_131_000, None));
        let plain = dir.path().join("plain.mov");
        assert_eq!(media::apple_video_taken(&plain), None);
        assert_eq!(media::video_unix(&plain), Some(1_525_131_000));
    }

    #[test]
    fn never_sends_twice_and_never_drops() {
        let dir = tempfile::tempdir().unwrap();
        let clip = |local: &str| movie(1_525_131_000, Some(local));
        put(dir.path(), "DCIM/100APPLE/IMG_0001.MOV", &clip("2018-05-01T01:30:00+0200"));
        put(dir.path(), "DCIM/100APPLE/IMG_0002.MOV", &clip("2018-05-02T01:30:00+0200"));
        let mut plan = plan_of(dir.path());
        let size = plan.entries[0].size;
        let old = PathBuf::from("mega:/Fotos/2018/04/2018-04-30_233000_IMG_0001.mov");
        let clash = PathBuf::from("mega:/Fotos/2018/05/2018-05-02_013000_IMG_0002.mov");
        let name = |path: &Path| path.file_name().unwrap().to_string_lossy().to_lowercase();
        let have = OnMega::from([
            // The first, imported before under its UTC name.
            (size, vec![(name(&old), old.clone())]),
            // Another video, under the name the second would get.
            (size + 1, vec![(name(&clash), clash)]),
        ]);
        settle(&mut plan, &have);
        assert_eq!((&plan.entries[0].status, &plan.entries[0].dest), (&Status::Exists, &old));
        assert_eq!(plan.entries[1].status, Status::Pending);
        assert_eq!(plan.entries[1].dest, Path::new("mega:/Fotos/2018/05/2018-05-02_013000_IMG_0002_2.mov"));
    }

    #[test]
    fn log_survives_a_cut_off_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phone/x.jsonl");
        let key = |name: &str| (name.to_string(), 5, 7);
        let mut log = Log::open(&path).unwrap();
        assert!(Log::open(&path).is_err(), "one import at a time");
        log.add(&key("a"), Path::new("mega:/a")).unwrap();
        log.file.write_all(b"{\"path\":\"b\",\"si").unwrap();
        drop(log);
        let mut log = Log::open(&path).unwrap();
        log.add(&key("c"), Path::new("mega:/c")).unwrap();
        drop(log);
        assert_eq!(read_log(&path).unwrap(), HashSet::from([key("a"), key("c")]));
    }

    #[test]
    fn destinations() {
        assert_eq!(parse_dest(" mega:/Fotos/ \n").unwrap(), Path::new("mega:/Fotos"));
        assert_eq!(parse_dest("Fotos/iPhone").unwrap(), Path::new("mega:/Fotos/iPhone"));
        assert!(parse_dest("mega:").is_err());
        assert!(parse_dest("a/../b").is_err());
    }
}
