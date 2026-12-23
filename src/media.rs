//! Photos and videos for the MCP server: when each was taken, which are
//! duplicates, and an import plan that puts them in year/month folders.
//!
//! Nothing here changes the files it scans. Metadata is written only into
//! copies, in a staging folder, just before they are uploaded.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const IMAGE_EXT: &[&str] = &[
    "jpg", "jpeg", "png", "heic", "heif", "gif", "bmp", "tif", "tiff", "webp", "dng", "cr2", "cr3",
    "nef", "arw", "orf", "rw2", "raf",
];
const VIDEO_EXT: &[&str] = &[
    "mov", "mp4", "m4v", "3gp", "avi", "mpg", "mpeg", "mts", "m2ts", "mkv", "wmv",
];
/// Formats exiv2 can write metadata into.
const EDITABLE_EXT: &[&str] = &["jpg", "jpeg", "tif", "tiff", "png", "webp"];

// ---------------------------------------------------------------------------
// Dates

/// When a photo was taken, as precisely as known.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Taken {
    pub year: i32,
    pub month: Option<u32>,
    pub day: Option<u32>,
    pub time: Option<(u32, u32, u32)>,
}

impl Taken {
    fn full(year: i32, month: u32, day: u32, h: u32, m: u32, s: u32) -> Option<Self> {
        let taken = Self {
            year,
            month: Some(month),
            day: Some(day),
            time: Some((h, m, s)),
        };
        taken.valid().then_some(taken)
    }

    fn valid(&self) -> bool {
        (1900..=2100).contains(&self.year)
            && self.month.is_none_or(|m| (1..=12).contains(&m))
            && self.day.is_none_or(|d| (1..=31).contains(&d))
            && self.time.is_none_or(|(h, m, s)| h < 24 && m < 60 && s < 61)
            && !(self.day.is_some() && self.month.is_none())
    }

    fn from_unix(secs: i64) -> Option<Self> {
        let at = chrono::DateTime::from_timestamp(secs, 0)?.naive_local();
        use chrono::{Datelike, Timelike};
        Self::full(at.year(), at.month(), at.day(), at.hour(), at.minute(), at.second())
    }

    /// In this computer's time zone.
    pub fn from_unix_local(secs: i64) -> Option<Self> {
        use chrono::{Datelike, Timelike};
        let at = chrono::DateTime::from_timestamp(secs, 0)?.with_timezone(&chrono::Local);
        Self::full(at.year(), at.month(), at.day(), at.hour(), at.minute(), at.second())
    }

    /// 2018, 2018-04, 2018-04-12 or 2018-04-12T14:35:02.
    pub fn text(&self) -> String {
        let mut out = format!("{:04}", self.year);
        if let Some(month) = self.month {
            out.push_str(&format!("-{month:02}"));
            if let Some(day) = self.day {
                out.push_str(&format!("-{day:02}"));
                if let Some((h, m, s)) = self.time {
                    out.push_str(&format!("T{h:02}:{m:02}:{s:02}"));
                }
            }
        }
        out
    }

    pub fn parse(text: &str) -> Option<Self> {
        let (date, time) = match text.trim().split_once(['T', ' ']) {
            Some((date, time)) => (date, Some(time)),
            None => (text.trim(), None),
        };
        let mut parts = date.split('-');
        let year = parts.next()?.parse().ok()?;
        let month = match parts.next() {
            Some(m) => Some(m.parse().ok()?),
            None => None,
        };
        let day = match parts.next() {
            Some(d) => Some(d.parse().ok()?),
            None => None,
        };
        let time = match time {
            Some(time) => {
                let mut hms = time.split(':').map(|part| part.parse::<u32>());
                Some((hms.next()?.ok()?, hms.next()?.ok()?, hms.next().unwrap_or(Ok(0)).ok()?))
            }
            None => None,
        };
        let taken = Self {
            year,
            month,
            day,
            time: if day.is_some() { time } else { None },
        };
        taken.valid().then_some(taken)
    }

    /// For EXIF: the date in full, filling an unknown day with the 1st and
    /// an unknown time with noon. `approximate` says something was filled.
    fn exif(&self) -> Option<(String, bool)> {
        let month = self.month?;
        let day = self.day.unwrap_or(1);
        let (h, m, s) = self.time.unwrap_or((12, 0, 0));
        let approximate = self.day.is_none() || self.time.is_none();
        Some((
            format!("{:04}:{month:02}:{day:02} {h:02}:{m:02}:{s:02}", self.year),
            approximate,
        ))
    }
}

/// A date in a file or folder name: 201804, 2018-04, 2018_04_12,
/// IMG_20180412_143502, "2012-06-23 Party". A name holding two different
/// years (2015-2016) is a range, not a date.
pub fn date_in_name(name: &str) -> Option<Taken> {
    let bytes = name.as_bytes();
    let digit = |i: usize| bytes.get(i).is_some_and(u8::is_ascii_digit);
    let num = |from: usize, len: usize| -> Option<u32> {
        (from + len <= bytes.len() && (from..from + len).all(digit))
            .then(|| name[from..from + len].parse().ok())
            .flatten()
    };
    let mut years = HashSet::new();
    let mut found: Option<Taken> = None;
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if (i == 0 || !digit(i - 1)) && num(i, 4).is_some_and(|y| (1980..=2039).contains(&y)) {
            let year = num(i, 4).unwrap() as i32;
            years.insert(year);
            if found.is_none() {
                found = Some(date_after_year(name, i + 4, year));
            }
            i += 4;
        } else {
            i += 1;
        }
    }
    if years.len() > 1 {
        return None;
    }
    found
}

fn date_after_year(name: &str, mut at: usize, year: i32) -> Taken {
    let bytes = name.as_bytes();
    let digit = |i: usize| bytes.get(i).is_some_and(u8::is_ascii_digit);
    let two = |at: usize| -> Option<u32> {
        (digit(at) && digit(at + 1)).then(|| name[at..at + 2].parse().ok()).flatten()
    };
    let sep = |at: usize| bytes.get(at).is_some_and(|b| b"-_. ".contains(b));
    let mut taken = Taken {
        year,
        month: None,
        day: None,
        time: None,
    };
    let skip = |at: usize| if sep(at) { at + 1 } else { at };
    at = skip(at);
    let Some(month) = two(at).filter(|m| (1..=12).contains(m)) else {
        return taken;
    };
    if digit(at + 2) && !two(at + 2).is_some_and(|d| (1..=31).contains(&d)) {
        return taken;
    }
    taken.month = Some(month);
    at = skip(at + 2);
    let Some(day) = two(at).filter(|d| (1..=31).contains(d)) else {
        return taken;
    };
    taken.day = Some(day);
    at += 2;
    // A time right after: _143502, -14.35.02, T14:35:02.
    let at = if bytes.get(at).is_some_and(|b| b"-_ T".contains(b)) { at + 1 } else { at };
    let h = two(at);
    let (m_at, s_at) = if bytes.get(at + 2).is_some_and(|b| b".:-".contains(b)) {
        (at + 3, at + 6)
    } else {
        (at + 2, at + 4)
    };
    if let (Some(h), Some(m), Some(s)) = (h, two(m_at), two(s_at)) {
        if h < 24 && m < 60 && s < 61 && !digit(s_at + 2) {
            taken.time = Some((h, m, s));
        }
    }
    taken
}

/// EXIF DateTimeOriginal, else DateTimeDigitized, else DateTime; with the
/// camera model and whether there is a GPS position.
fn exif_facts(path: &Path) -> (Option<Taken>, Option<String>, bool) {
    let Ok(file) = File::open(path) else {
        return (None, None, false);
    };
    let Ok(exif) = exif::Reader::new().read_from_container(&mut BufReader::new(file)) else {
        return (None, None, false);
    };
    let ascii = |tag: exif::Tag| -> Option<Vec<u8>> {
        let field = exif.get_field(tag, exif::In::PRIMARY)?;
        match &field.value {
            exif::Value::Ascii(values) => values.first().cloned(),
            _ => None,
        }
    };
    let taken = [
        exif::Tag::DateTimeOriginal,
        exif::Tag::DateTimeDigitized,
        exif::Tag::DateTime,
    ]
    .into_iter()
    .filter_map(&ascii)
    .filter_map(|bytes| exif::DateTime::from_ascii(&bytes).ok())
    .find_map(|at| {
        Taken::full(
            at.year as i32,
            at.month as u32,
            at.day as u32,
            at.hour as u32,
            at.minute as u32,
            at.second as u32,
        )
        .filter(|taken| taken.year >= 1980)
    });
    let camera = ascii(exif::Tag::Model)
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().trim_matches('\0').to_string())
        .filter(|model| !model.is_empty());
    let gps = exif.get_field(exif::Tag::GPSLatitude, exif::In::PRIMARY).is_some();
    (taken, camera, gps)
}

/// The creation time in a QuickTime or MP4 file's movie header (mvhd).
fn video_taken(path: &Path) -> Option<Taken> {
    Taken::from_unix(video_unix(path)?)
}

/// The same moment in Unix time. The header holds UTC.
pub fn video_unix(path: &Path) -> Option<i64> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let moov = find_atom(&mut file, 0, len, b"moov")?;
    let mvhd = find_atom(&mut file, moov.0, moov.1, b"mvhd")?;
    file.seek(SeekFrom::Start(mvhd.0)).ok()?;
    let mut head = [0u8; 12];
    file.read_exact(&mut head).ok()?;
    let secs = if head[0] == 1 {
        u64::from_be_bytes(head[4..12].try_into().ok()?)
    } else {
        u32::from_be_bytes(head[4..8].try_into().ok()?) as u64
    };
    // Seconds since 1904. Zero and other early values mean "not set".
    let unix = secs as i64 - 2_082_844_800;
    (unix >= 315_532_800).then_some(unix)
}

/// When an iPhone recorded a video, by the clock where it was recorded:
/// `com.apple.quicktime.creationdate`, such as 2018-04-22T08:01:52+0100.
pub fn apple_video_taken(path: &Path) -> Option<Taken> {
    const KEY: &[u8] = b"com.apple.quicktime.creationdate";
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let moov = find_atom(&mut file, 0, len, b"moov")?;
    let meta = find_atom(&mut file, moov.0, moov.1, b"meta")?;
    // MP4 puts four bytes of version and flags first, QuickTime does not.
    let (start, keys) = [meta.0, meta.0 + 4]
        .into_iter()
        .find_map(|start| Some((start, find_atom(&mut file, start, meta.1, b"keys")?)))?;
    let table = read_range(&mut file, keys)?;
    let mut at = 8;
    let mut index = 0u32;
    loop {
        index += 1;
        let size = u32::from_be_bytes(table.get(at..at + 4)?.try_into().ok()?) as usize;
        if size < 8 {
            return None;
        }
        if table.get(at + 8..at + size)? == KEY {
            break;
        }
        at += size;
    }
    let list = find_atom(&mut file, start, meta.1, b"ilst")?;
    let item = find_atom(&mut file, list.0, list.1, &index.to_be_bytes())?;
    let data = find_atom(&mut file, item.0, item.1, b"data")?;
    let value = read_range(&mut file, data)?;
    let text = std::str::from_utf8(value.get(8..)?).ok()?;
    Taken::parse(text.get(..19)?)
}

/// A small atom's body.
fn read_range(file: &mut File, (from, to): (u64, u64)) -> Option<Vec<u8>> {
    let len = to.checked_sub(from).filter(|len| *len <= 1 << 20)?;
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut out = vec![0u8; len as usize];
    file.read_exact(&mut out).ok()?;
    Some(out)
}

/// The body (start, end) of the first atom of `kind` between `from` and `to`.
fn find_atom(file: &mut File, from: u64, to: u64, kind: &[u8; 4]) -> Option<(u64, u64)> {
    let mut at = from;
    while at + 8 <= to {
        file.seek(SeekFrom::Start(at)).ok()?;
        let mut head = [0u8; 8];
        file.read_exact(&mut head).ok()?;
        let mut size = u32::from_be_bytes(head[..4].try_into().ok()?) as u64;
        let mut body = at + 8;
        if size == 1 {
            let mut big = [0u8; 8];
            file.read_exact(&mut big).ok()?;
            size = u64::from_be_bytes(big);
            body = at + 16;
        } else if size == 0 {
            size = to - at;
        }
        if size < 8 {
            return None;
        }
        if &head[4..] == kind {
            return Some((body, (at + size).min(to)));
        }
        at += size;
    }
    None
}

// ---------------------------------------------------------------------------
// Scanning

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Image,
    Video,
    Other,
}

pub fn media_kind(path: &Path) -> MediaKind {
    let ext = extension(path);
    if IMAGE_EXT.contains(&ext.as_str()) {
        MediaKind::Image
    } else if VIDEO_EXT.contains(&ext.as_str()) {
        MediaKind::Video
    } else {
        MediaKind::Other
    }
}

pub fn extension(path: &Path) -> String {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScanFile {
    pub path: PathBuf,
    pub size: u64,
    pub kind: MediaKind,
    /// 2018-04-12T14:35:02, 2018-04, … or none.
    pub taken: Option<String>,
    /// exif, video, filename, folder or file-time (the file's modified
    /// time: least trustworthy, copies often reset it).
    pub date_source: Option<String>,
    pub camera: Option<String>,
    pub gps: bool,
    /// SHA-256, for files that share their size with another file.
    pub sha256: Option<String>,
    /// Set on every copy but one of identical files.
    pub duplicate_of: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Scan {
    pub id: String,
    pub root: PathBuf,
    pub created: String,
    pub files: Vec<ScanFile>,
}

/// Counters a running job shows.
#[derive(Default)]
pub struct Counter {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub bytes: AtomicU64,
}

/// Read every file under `root`: dates, cameras, duplicates. Links are not
/// followed. Changes nothing.
pub fn scan(root: &Path, id: String, cancel: &AtomicBool, counter: &Counter) -> Result<Scan, String> {
    let mut paths = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                paths.push(entry.path());
            }
        }
    }
    paths.sort();
    scan_files(root, paths, id, cancel, counter)
}

/// The same for files already listed.
pub fn scan_files(
    root: &Path,
    paths: Vec<PathBuf>,
    id: String,
    cancel: &AtomicBool,
    counter: &Counter,
) -> Result<Scan, String> {
    counter.total.store(paths.len() as u64, Ordering::Relaxed);
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        files.push(scan_file(root, &path));
        counter.done.fetch_add(1, Ordering::Relaxed);
    }
    mark_duplicates(&mut files, cancel, counter)?;
    Ok(Scan {
        id,
        root: root.to_path_buf(),
        created: now_text(),
        files,
    })
}

fn scan_file(root: &Path, path: &Path) -> ScanFile {
    let meta = std::fs::metadata(path).ok();
    let size = meta.as_ref().map(|meta| meta.len()).unwrap_or(0);
    let kind = media_kind(path);
    let mut taken = None;
    let mut source = None;
    let mut camera = None;
    let mut gps = false;
    let mut found = |date: Option<Taken>, from: &str| {
        if taken.is_none() {
            if let Some(date) = date {
                taken = Some(date);
                source = Some(from.to_string());
            }
        }
    };
    if kind == MediaKind::Image {
        let (date, model, has_gps) = exif_facts(path);
        camera = model;
        gps = has_gps;
        found(date, "exif");
    }
    if kind == MediaKind::Video {
        found(video_taken(path), "video");
    }
    if kind != MediaKind::Other {
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        found(date_in_name(&stem).filter(|t| t.month.is_some()), "filename");
        found(folder_date(root, path), "folder");
        let mtime = meta
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|age| Taken::from_unix(age.as_secs() as i64));
        found(mtime, "file-time");
    }
    ScanFile {
        path: path.to_path_buf(),
        size,
        kind,
        taken: taken.map(|taken| taken.text()),
        date_source: source,
        camera,
        gps,
        sha256: None,
        duplicate_of: None,
    }
}

/// The date in the nearest folder name above the file, up to and
/// including the scanned folder.
fn folder_date(root: &Path, path: &Path) -> Option<Taken> {
    let mut dir = path.parent();
    while let Some(current) = dir {
        if let Some(date) = current.file_name().and_then(|name| date_in_name(&name.to_string_lossy())) {
            return Some(date);
        }
        if current == root {
            break;
        }
        dir = current.parent();
    }
    None
}

/// Identical photos and videos: same size, then same SHA-256. The copy
/// kept is the one with the best date, then the shortest path.
fn mark_duplicates(files: &mut [ScanFile], cancel: &AtomicBool, counter: &Counter) -> Result<(), String> {
    let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    for (index, file) in files.iter().enumerate() {
        if file.kind != MediaKind::Other && file.size > 0 {
            by_size.entry(file.size).or_default().push(index);
        }
    }
    let candidates: Vec<usize> = by_size.into_values().filter(|group| group.len() > 1).flatten().collect();
    counter.total.fetch_add(candidates.len() as u64, Ordering::Relaxed);
    for &index in &candidates {
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        files[index].sha256 = sha256(&files[index].path).ok();
        counter.bytes.fetch_add(files[index].size, Ordering::Relaxed);
        counter.done.fetch_add(1, Ordering::Relaxed);
    }
    let mut by_hash: HashMap<String, Vec<usize>> = HashMap::new();
    for &index in &candidates {
        if let Some(hash) = &files[index].sha256 {
            by_hash.entry(hash.clone()).or_default().push(index);
        }
    }
    for mut group in by_hash.into_values().filter(|group| group.len() > 1) {
        group.sort_by_key(|&index| {
            let file = &files[index];
            (
                source_rank(file.date_source.as_deref()),
                file.path.as_os_str().len(),
                file.path.clone(),
            )
        });
        let keep = files[group[0]].path.clone();
        for &index in &group[1..] {
            files[index].duplicate_of = Some(keep.clone());
        }
    }
    Ok(())
}

fn source_rank(source: Option<&str>) -> u8 {
    match source {
        Some("exif") => 0,
        Some("video") => 1,
        Some("filename") => 2,
        Some("folder") => 3,
        Some("file-time") => 4,
        _ => 5,
    }
}

fn sha256(path: &Path) -> std::io::Result<String> {
    use sha2::Digest;
    let mut file = File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// What a scan found, for the agent and the person reading along.
pub fn scan_summary(scan: &Scan) -> serde_json::Value {
    let mut kinds: HashMap<&str, (u64, u64)> = HashMap::new();
    let mut sources: HashMap<String, u64> = HashMap::new();
    let mut years: std::collections::BTreeMap<String, u64> = Default::default();
    let mut other_ext: HashMap<String, u64> = HashMap::new();
    let mut duplicates = (0u64, 0u64);
    for file in &scan.files {
        let kind = match file.kind {
            MediaKind::Image => "images",
            MediaKind::Video => "videos",
            MediaKind::Other => "other",
        };
        let entry = kinds.entry(kind).or_default();
        entry.0 += 1;
        entry.1 += file.size;
        if file.kind == MediaKind::Other {
            *other_ext.entry(extension(&file.path)).or_default() += 1;
            continue;
        }
        *sources.entry(file.date_source.clone().unwrap_or_else(|| "none".into())).or_default() += 1;
        let year = file.taken.as_deref().map(|t| t[..4].to_string()).unwrap_or_else(|| "unknown".into());
        *years.entry(year).or_default() += 1;
        if file.duplicate_of.is_some() {
            duplicates.0 += 1;
            duplicates.1 += file.size;
        }
    }
    let count = |kind: &str| {
        let (files, bytes) = kinds.get(kind).copied().unwrap_or_default();
        serde_json::json!({ "files": files, "size": crate::format::format_size(bytes) })
    };
    serde_json::json!({
        "scan_id": scan.id,
        "folder": scan.root,
        "images": count("images"),
        "videos": count("videos"),
        "other_files": { "count": kinds.get("other").map(|k| k.0).unwrap_or(0), "by_extension": other_ext },
        "date_sources": sources,
        "per_year": years,
        "duplicates": { "extra_copies": duplicates.0, "size": crate::format::format_size(duplicates.1) },
    })
}

// ---------------------------------------------------------------------------
// Import plans

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pending,
    /// Uploaded.
    Done,
    /// The destination name was already taken (often: done in an earlier run).
    Exists,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlanEntry {
    pub source: PathBuf,
    /// Full MEGA path, such as mega:/Photos/2018/04/2018-04-12_143502_IMG_1234.jpg
    pub dest: PathBuf,
    pub size: u64,
    pub kind: MediaKind,
    pub taken: Option<String>,
    pub date_source: Option<String>,
    /// Write `taken` into the uploaded copy's EXIF (the photo had no date).
    pub fix_date: bool,
    pub skip: bool,
    pub skip_reason: Option<String>,
    /// MEGA description, also written into the copy (EXIF/XMP) for photos.
    pub description: Option<String>,
    /// MEGA tags, also written into the copy as keywords for photos.
    pub tags: Vec<String>,
    pub status: Status,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plan {
    pub id: String,
    pub scan_id: String,
    pub source_root: PathBuf,
    pub dest_root: PathBuf,
    pub folder_pattern: String,
    pub rename: bool,
    pub created: String,
    pub entries: Vec<PlanEntry>,
}

pub struct PlanOptions {
    pub dest_root: PathBuf,
    /// Tokens {year}, {month}, {day}. Default {year}/{month}.
    pub folder_pattern: String,
    /// 2018-04-12_143502_IMG_1234.jpg instead of IMG_1234.jpg.
    pub rename: bool,
    pub include_videos: bool,
    pub skip_duplicates: bool,
    /// Write approximate dates (day 1, noon) when only year and month are known.
    pub approximate_dates: bool,
}

pub fn build_plan(scan: &Scan, id: String, options: &PlanOptions) -> Plan {
    let mut used: HashSet<PathBuf> = HashSet::new();
    let mut entries = Vec::with_capacity(scan.files.len());
    for file in &scan.files {
        let taken = file.taken.as_deref().and_then(Taken::parse);
        let mut skip_reason = None;
        if file.kind == MediaKind::Other {
            skip_reason = Some("not a photo or video".to_string());
        } else if file.kind == MediaKind::Video && !options.include_videos {
            skip_reason = Some("videos left out".to_string());
        } else if let Some(original) = file.duplicate_of.as_ref().filter(|_| options.skip_duplicates) {
            skip_reason = Some(format!("duplicate of {}", original.display()));
        }
        let dir = options.dest_root.join(folder_for(&options.folder_pattern, taken));
        let name = file_name_for(&file.path, taken, options.rename);
        let mut dest = dir.join(&name);
        if skip_reason.is_none() {
            let mut n = 2;
            while used.contains(&dest) {
                let path = Path::new(&name);
                let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
                dest = dir.join(format!("{stem}_{n}{ext}"));
                n += 1;
            }
            used.insert(dest.clone());
        }
        let editable = EDITABLE_EXT.contains(&extension(&file.path).as_str());
        let fix_date = editable
            && file.kind == MediaKind::Image
            && file.date_source.as_deref() != Some("exif")
            && file.date_source.as_deref() != Some("file-time")
            && taken.is_some_and(|t| t.day.is_some() || (options.approximate_dates && t.month.is_some()));
        entries.push(PlanEntry {
            source: file.path.clone(),
            dest,
            size: file.size,
            kind: file.kind.clone(),
            taken: file.taken.clone(),
            date_source: file.date_source.clone(),
            fix_date,
            skip: skip_reason.is_some(),
            skip_reason,
            description: None,
            tags: Vec::new(),
            status: Status::Pending,
            error: None,
        });
    }
    Plan {
        id,
        scan_id: scan.id.clone(),
        source_root: scan.root.clone(),
        dest_root: options.dest_root.clone(),
        folder_pattern: options.folder_pattern.clone(),
        rename: options.rename,
        created: now_text(),
        entries,
    }
}

/// The folder for a date, or "Unknown date" when the pattern needs more
/// than is known.
pub fn folder_for(pattern: &str, taken: Option<Taken>) -> PathBuf {
    let Some(taken) = taken else {
        return PathBuf::from("Unknown date");
    };
    let needs = |token: &str| pattern.contains(token);
    if (needs("{month}") && taken.month.is_none()) || (needs("{day}") && taken.day.is_none()) {
        return PathBuf::from(format!("{:04}", taken.year)).join("Unknown month");
    }
    let folder = pattern
        .replace("{year}", &format!("{:04}", taken.year))
        .replace("{month}", &taken.month.map(|m| format!("{m:02}")).unwrap_or_default())
        .replace("{day}", &taken.day.map(|d| format!("{d:02}")).unwrap_or_default());
    folder
        .split('/')
        .filter(|part| !part.is_empty() && *part != "." && *part != "..")
        .collect()
}

/// 2018-04-12_143502_IMG_1234.jpg; the original name when there is no
/// date or `rename` is off. Extensions in lower case, jpeg as jpg.
pub fn file_name_for(path: &Path, taken: Option<Taken>, rename: bool) -> String {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut ext = extension(path);
    if ext == "jpeg" {
        ext = "jpg".into();
    }
    let ext = if ext.is_empty() { String::new() } else { format!(".{ext}") };
    let Some(taken) = taken.filter(|_| rename) else {
        return format!("{stem}{ext}");
    };
    let mut prefix = taken.text().split('T').next().unwrap_or_default().to_string();
    if let Some((h, m, s)) = taken.time {
        prefix.push_str(&format!("_{h:02}{m:02}{s:02}"));
    }
    // A name that already holds the date gets no second copy of it.
    let compact = prefix.replace(['-', '_'], "");
    let digits: String = stem.chars().filter(char::is_ascii_digit).collect();
    if stem.starts_with(&prefix) || (compact.len() >= 8 && digits.contains(&compact[..8])) {
        return format!("{prefix}{ext}");
    }
    format!("{prefix}_{stem}{ext}")
}

pub fn plan_summary(plan: &Plan) -> serde_json::Value {
    let mut skipped: HashMap<String, u64> = HashMap::new();
    let mut folders: std::collections::BTreeMap<String, u64> = Default::default();
    let mut status: HashMap<String, u64> = HashMap::new();
    let (mut upload, mut bytes, mut fix_dates, mut described) = (0u64, 0u64, 0u64, 0u64);
    for entry in &plan.entries {
        if entry.skip {
            let reason = entry.skip_reason.clone().unwrap_or_default();
            let reason = if reason.starts_with("duplicate of") { "duplicate".to_string() } else { reason };
            *skipped.entry(reason).or_default() += 1;
            continue;
        }
        upload += 1;
        bytes += entry.size;
        fix_dates += entry.fix_date as u64;
        described += (entry.description.is_some() || !entry.tags.is_empty()) as u64;
        let folder = entry
            .dest
            .parent()
            .and_then(|dir| dir.strip_prefix(&plan.dest_root).ok())
            .map(|dir| dir.display().to_string())
            .unwrap_or_default();
        let top = folder.split('/').next().unwrap_or_default().to_string();
        *folders.entry(top).or_default() += 1;
        *status.entry(format!("{:?}", entry.status).to_lowercase()).or_default() += 1;
    }
    serde_json::json!({
        "plan_id": plan.id,
        "plan_file": plan_path(&plan.id),
        "from": plan.source_root,
        "to": plan.dest_root,
        "folder_pattern": plan.folder_pattern,
        "rename": plan.rename,
        "to_upload": { "files": upload, "size": crate::format::format_size(bytes) },
        "dates_to_write": fix_dates,
        "with_description_or_tags": described,
        "skipped": skipped,
        "files_per_top_folder": folders,
        "status": status,
    })
}

// ---------------------------------------------------------------------------
// Writing metadata into a copy

/// Whether exiv2 is installed.
pub fn have_exiv2() -> bool {
    Command::new("exiv2").arg("--version").output().is_ok_and(|out| out.status.success())
}

/// Copy `entry.source` to `staging` and write its date, description and
/// keywords there. None when the file needs no changes (upload as is).
pub fn prepare_copy(entry: &PlanEntry, staging: &Path) -> Result<Option<PathBuf>, String> {
    let editable = EDITABLE_EXT.contains(&extension(&entry.source).as_str());
    if !editable || entry.kind != MediaKind::Image {
        return Ok(None);
    }
    let mut commands = Vec::new();
    if entry.fix_date {
        if let Some((exif, _)) = entry.taken.as_deref().and_then(Taken::parse).and_then(|t| t.exif()) {
            commands.push(format!("set Exif.Photo.DateTimeOriginal Ascii {exif}"));
            commands.push(format!("set Exif.Photo.DateTimeDigitized Ascii {exif}"));
        }
        if let Some(taken) = entry.taken.as_deref() {
            // XMP keeps the true precision: 2018-04 stays 2018-04.
            commands.push(format!("set Xmp.photoshop.DateCreated XmpText {}", taken));
        }
    }
    if let Some(description) = entry.description.as_deref().map(one_line).filter(|d| !d.is_empty()) {
        let ascii: String = description.chars().map(|c| if c.is_ascii() { c } else { '?' }).collect();
        commands.push(format!("set Exif.Image.ImageDescription Ascii {ascii}"));
        commands.push(format!("set Xmp.dc.description LangAlt lang=x-default {description}"));
    }
    if !entry.tags.is_empty() {
        commands.push("del Iptc.Application2.Keywords".into());
        commands.push("del Xmp.dc.subject".into());
        for (index, tag) in entry.tags.iter().map(|tag| one_line(tag)).enumerate() {
            commands.push(format!("add Iptc.Application2.Keywords String {tag}"));
            if index == 0 {
                commands.push(format!("set Xmp.dc.subject XmpBag {tag}"));
            } else {
                commands.push(format!("set Xmp.dc.subject[{}] XmpText {tag}", index + 1));
            }
        }
    }
    if commands.is_empty() {
        return Ok(None);
    }
    std::fs::create_dir_all(staging).map_err(|err| format!("{}: {err}", staging.display()))?;
    let name = entry.dest.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    let copy = staging.join(name);
    std::fs::copy(&entry.source, &copy).map_err(|err| format!("{}: {err}", entry.source.display()))?;
    // Keep the original's modified time on the copy.
    if let Ok(modified) = std::fs::metadata(&entry.source).and_then(|meta| meta.modified()) {
        let _ = File::options().write(true).open(&copy).and_then(|file| file.set_modified(modified));
    }
    let script = staging.join(".exiv2-commands");
    std::fs::write(&script, commands.join("\n") + "\n").map_err(|err| err.to_string())?;
    let out = Command::new("exiv2")
        .args(["-q", "-k", "-m"])
        .arg(&script)
        .arg(&copy)
        .output()
        .map_err(|err| format!("exiv2: {err}"))?;
    let _ = std::fs::remove_file(&script);
    if !out.status.success() {
        let _ = std::fs::remove_file(&copy);
        return Err(format!(
            "exiv2 could not write metadata: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(Some(copy))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// Previews

/// A photo, upright, at most `max` pixels on its longest side.
pub fn picture(path: &Path, max: u32) -> Result<image::DynamicImage, String> {
    let converted;
    let path = if crate::preview::is_heif(path) {
        converted = crate::preview::heif_jpeg(path)?;
        converted.as_path()
    } else {
        path
    };
    let image = image::ImageReader::open(path)
        .map_err(|err| format!("{}: {err}", path.display()))?
        .with_guessed_format()
        .map_err(|err| err.to_string())?
        .decode()
        .map_err(|err| format!("Cannot read {} as an image: {err}", path.display()))?;
    let image = if image.width().max(image.height()) > max {
        image.thumbnail(max, max)
    } else {
        image
    };
    Ok(apply_orientation(image, path))
}

/// A JPEG at most `max` pixels on its longest side, for an agent to look at.
pub fn preview_jpeg(path: &Path, max: u32) -> Result<Vec<u8>, String> {
    let small = picture(path, max)?.to_rgb8();
    let mut out = std::io::Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80)
        .encode_image(&small)
        .map_err(|err| err.to_string())?;
    Ok(out.into_inner())
}

/// Turn the image the way the camera's EXIF orientation says.
fn apply_orientation(image: image::DynamicImage, path: &Path) -> image::DynamicImage {
    let orientation = File::open(path)
        .ok()
        .and_then(|file| exif::Reader::new().read_from_container(&mut BufReader::new(file)).ok())
        .and_then(|exif| {
            exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY)
                .and_then(|field| field.value.get_uint(0))
        })
        .unwrap_or(1);
    match orientation {
        2 => image.fliph(),
        3 => image.rotate180(),
        4 => image.flipv(),
        5 => image.rotate90().fliph(),
        6 => image.rotate90(),
        7 => image.rotate270().fliph(),
        8 => image.rotate270(),
        _ => image,
    }
}

// ---------------------------------------------------------------------------
// Storage

pub fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| crate::fsops::home_dir().join(".local/state"))
        .join("beefile/mcp")
}

pub fn scan_path(id: &str) -> PathBuf {
    state_dir().join("scans").join(format!("{id}.json"))
}

pub fn plan_path(id: &str) -> PathBuf {
    state_dir().join("plans").join(format!("{id}.json"))
}

pub fn staging_dir(plan: &str) -> PathBuf {
    crate::cloud::cache_dir().join("mcp-staging").join(plan)
}

pub fn save<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = path.parent().ok_or("no folder")?;
    std::fs::create_dir_all(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    let _ = std::fs::set_permissions(state_dir(), std::fs::Permissions::from_mode(0o700));
    let json = serde_json::to_vec_pretty(value).map_err(|err| err.to_string())?;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, json).map_err(|err| format!("{}: {err}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|err| format!("{}: {err}", path.display()))
}

pub fn load<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let data = std::fs::read(path).map_err(|err| format!("{}: {err}", path.display()))?;
    serde_json::from_slice(&data).map_err(|err| format!("{}: {err}", path.display()))
}

/// scan-20261213-183012 style ids, unique within this run.
pub fn new_id(kind: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let at = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    if seq == 0 {
        format!("{kind}-{at}")
    } else {
        format!("{kind}-{at}-{seq}")
    }
}

fn now_text() -> String {
    let _ = SystemTime::now();
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str) -> Option<String> {
        date_in_name(text).map(|taken| taken.text())
    }

    #[test]
    fn dates_in_names() {
        assert_eq!(t("201804__").as_deref(), Some("2018-04"));
        assert_eq!(t("2012-06-23 Samenwoonfeest").as_deref(), Some("2012-06-23"));
        assert_eq!(t("IMG_20180412_143502").as_deref(), Some("2018-04-12T14:35:02"));
        assert_eq!(t("2018-04-12 14.35.02").as_deref(), Some("2018-04-12T14:35:02"));
        assert_eq!(t("IMG-20190105-WA0003").as_deref(), Some("2019-01-05"));
        assert_eq!(t("Zomer 2014").as_deref(), Some("2014"));
        // Ranges and plain numbers are not dates.
        assert_eq!(t("2015-2016-1"), None);
        assert_eq!(t("2010-2011"), None);
        assert_eq!(t("DSC_1234"), None);
        assert_eq!(t("IMG_5001"), None);
        assert_eq!(t("201813"), Some("2018".into()));
    }

    #[test]
    fn taken_round_trip() {
        for text in ["2018", "2018-04", "2018-04-12", "2018-04-12T14:35:02"] {
            assert_eq!(Taken::parse(text).map(|t| t.text()).as_deref(), Some(text));
        }
        assert_eq!(Taken::parse("2018-13"), None);
        assert_eq!(Taken::parse("nonsense"), None);
        let (exif, approximate) = Taken::parse("2018-04").unwrap().exif().unwrap();
        assert_eq!(exif, "2018:04:01 12:00:00");
        assert!(approximate);
        assert_eq!(Taken::parse("2018").unwrap().exif(), None);
    }

    #[test]
    fn folders_and_names() {
        let taken = Taken::parse("2018-04-12T14:35:02");
        assert_eq!(folder_for("{year}/{month}", taken), PathBuf::from("2018/04"));
        assert_eq!(folder_for("{year}/{month}", Taken::parse("2018")), PathBuf::from("2018/Unknown month"));
        assert_eq!(folder_for("{year}/{month}", None), PathBuf::from("Unknown date"));
        assert_eq!(folder_for("../{year}", taken), PathBuf::from("2018"));
        let path = Path::new("/x/IMG_1234.JPEG");
        assert_eq!(file_name_for(path, taken, true), "2018-04-12_143502_IMG_1234.jpg");
        assert_eq!(file_name_for(path, taken, false), "IMG_1234.jpg");
        assert_eq!(file_name_for(path, Taken::parse("2018-04"), true), "2018-04_IMG_1234.jpg");
        // The date is not repeated when the name already holds it.
        let named = Path::new("/x/IMG_20180412_143502.jpg");
        assert_eq!(file_name_for(named, taken, true), "2018-04-12_143502.jpg");
    }

    #[test]
    fn duplicates_keep_the_best_dated_copy() {
        let dir = std::env::temp_dir().join(format!("beefile-dups-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("201804__")).unwrap();
        std::fs::create_dir_all(dir.join("copies/old")).unwrap();
        std::fs::write(dir.join("201804__/a.jpg"), b"same bytes").unwrap();
        std::fs::write(dir.join("copies/old/a.jpg"), b"same bytes").unwrap();
        std::fs::write(dir.join("b.jpg"), b"diff bytes").unwrap();
        std::fs::write(dir.join("notes.ini"), b"x").unwrap();
        let scan = scan(&dir, "scan-test".into(), &AtomicBool::new(false), &Counter::default()).unwrap();
        let find = |name: &str| scan.files.iter().find(|f| f.path.ends_with(name)).unwrap();
        assert_eq!(find("201804__/a.jpg").duplicate_of, None);
        assert_eq!(find("201804__/a.jpg").date_source.as_deref(), Some("folder"));
        assert_eq!(find("copies/old/a.jpg").duplicate_of, Some(dir.join("201804__/a.jpg")));
        assert_eq!(find("b.jpg").duplicate_of, None);
        assert_eq!(find("notes.ini").kind, MediaKind::Other);

        let plan = build_plan(
            &scan,
            "plan-test".into(),
            &PlanOptions {
                dest_root: PathBuf::from("mega:/Photos"),
                folder_pattern: "{year}/{month}".into(),
                rename: true,
                include_videos: true,
                skip_duplicates: true,
                approximate_dates: true,
            },
        );
        let entry = |name: &str| plan.entries.iter().find(|e| e.source.ends_with(name)).unwrap();
        let kept = entry("201804__/a.jpg");
        assert_eq!(kept.dest, PathBuf::from("mega:/Photos/2018/04/2018-04_a.jpg"));
        assert!(kept.fix_date && !kept.skip);
        assert!(entry("copies/old/a.jpg").skip);
        assert!(entry("notes.ini").skip);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn metadata_goes_into_the_copy_only() {
        if !have_exiv2() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("beefile-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let original = dir.join("IMG_1.jpg");
        image::RgbImage::new(8, 8).save(&original).unwrap();
        let before = std::fs::read(&original).unwrap();
        let entry = PlanEntry {
            source: original.clone(),
            dest: PathBuf::from("mega:/Photos/2018/04/2018-04_IMG_1.jpg"),
            size: before.len() as u64,
            kind: MediaKind::Image,
            taken: Some("2018-04".into()),
            date_source: Some("folder".into()),
            fix_date: true,
            skip: false,
            skip_reason: None,
            description: Some("Strand met Sarah,\nzomer".into()),
            tags: vec!["strand".into(), "familie".into()],
            status: Status::Pending,
            error: None,
        };
        let copy = prepare_copy(&entry, &dir.join("staging")).unwrap().unwrap();
        assert_eq!(std::fs::read(&original).unwrap(), before, "the original must not change");
        let out = Command::new("exiv2").args(["-q", "-pa"]).arg(&copy).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("2018:04:01 12:00:00"), "{text}");
        assert!(text.contains("Xmp.photoshop.DateCreated") && text.contains("2018-04"), "{text}");
        assert!(text.contains("Strand met Sarah, zomer"), "{text}");
        assert!(text.contains("Xmp.dc.subject                               XmpBag      2  strand, familie"), "{text}");
        assert_eq!(text.matches("Iptc.Application2.Keywords").count(), 2, "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
