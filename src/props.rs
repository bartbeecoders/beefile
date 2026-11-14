//! Facts for the Properties dialog. `inspect` is cheap (one stat or two).
//! `folder_usage` walks a tree and belongs on a background thread.

use std::ffi::CStr;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::format;
use crate::openers;

#[derive(Clone, Debug)]
pub struct Properties {
    pub path: PathBuf,
    pub name: String,
    pub location: String,
    pub kind: String,
    pub is_dir: bool,
    /// Where a symlink points, as stored in the link.
    pub link_target: Option<String>,
    pub mime: Option<String>,
    /// File size. Folders get theirs from `folder_usage`.
    pub size: Option<u64>,
    pub mode: String,
    pub owner: String,
    pub group: String,
    pub modified: String,
    pub accessed: String,
    pub created: String,
    pub inode: u64,
    pub links: u64,
    pub free: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    /// Entries that could not be read, such as folders without permission.
    pub skipped: u64,
}

pub fn inspect(path: &Path, home: &Path) -> Result<Properties, String> {
    let link = fs::symlink_metadata(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let is_link = link.file_type().is_symlink();
    // A symlink reports its target where the target exists.
    let meta = if is_link {
        fs::metadata(path).unwrap_or_else(|_| link.clone())
    } else {
        link.clone()
    };
    let link_target = is_link.then(|| {
        fs::read_link(path)
            .map(|target| target.display().to_string())
            .unwrap_or_else(|_| "?".into())
    });
    let ft = meta.file_type();
    let is_dir = ft.is_dir();
    let base = if is_dir {
        "Folder"
    } else if ft.is_file() {
        "File"
    } else if ft.is_symlink() {
        "Broken link"
    } else if ft.is_block_device() {
        "Block device"
    } else if ft.is_char_device() {
        "Character device"
    } else if ft.is_fifo() {
        "Named pipe"
    } else if ft.is_socket() {
        "Socket"
    } else {
        "Other"
    };
    let kind = if is_link && base != "Broken link" {
        format!("Link to {}", base.to_lowercase())
    } else {
        base.to_string()
    };
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let location = path
        .parent()
        .map(|parent| format::display_path(parent, home))
        .unwrap_or_default();
    let mime = if ft.is_file() {
        openers::mime_type(path)
    } else {
        None
    };
    Ok(Properties {
        path: path.to_path_buf(),
        name,
        location,
        kind,
        is_dir,
        link_target,
        mime,
        size: ft.is_file().then_some(meta.len()),
        mode: mode_string(meta.permissions().mode()),
        owner: user_name(meta.uid()),
        group: group_name(meta.gid()),
        modified: time_string(meta.modified().ok()),
        accessed: time_string(meta.accessed().ok()),
        created: time_string(meta.created().ok()),
        inode: meta.ino(),
        links: meta.nlink(),
        free: crate::fsops::free_space(if is_dir {
            path
        } else {
            path.parent().unwrap_or(path)
        }),
    })
}

/// Total size and counts under `dir`, the folder itself left out. Links are
/// counted but not followed. Hard links count once per name.
pub fn folder_usage(dir: &Path) -> Usage {
    let mut usage = Usage::default();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            usage.skipped += 1;
            continue;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                usage.skipped += 1;
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                usage.skipped += 1;
                continue;
            };
            if meta.is_dir() {
                usage.dirs += 1;
                stack.push(entry.path());
            } else {
                usage.files += 1;
                usage.bytes += meta.len();
            }
        }
    }
    usage
}

pub fn size_text(bytes: u64) -> String {
    if bytes < 1024 {
        return format::format_size(bytes);
    }
    format!(
        "{} ({} bytes)",
        format::format_size(bytes),
        group_digits(bytes)
    )
}

pub fn usage_text(usage: &Usage) -> String {
    let mut text = format!(
        "{}, {} {}, {} {}",
        size_text(usage.bytes),
        group_digits(usage.files),
        if usage.files == 1 { "file" } else { "files" },
        group_digits(usage.dirs),
        if usage.dirs == 1 { "folder" } else { "folders" },
    );
    if usage.skipped > 0 {
        text.push_str(&format!(", {} unreadable", group_digits(usage.skipped)));
    }
    text
}

fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// `rwxr-xr-x (755)`, with setuid, setgid and sticky bits shown the `ls` way.
fn mode_string(mode: u32) -> String {
    let bit = |mask: u32, ch: char| if mode & mask != 0 { ch } else { '-' };
    let special = |exec: bool, set: bool, on: char, off: char| match (exec, set) {
        (true, true) => on,
        (false, true) => off,
        (true, false) => 'x',
        (false, false) => '-',
    };
    let text: String = [
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        special(mode & 0o100 != 0, mode & 0o4000 != 0, 's', 'S'),
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        special(mode & 0o010 != 0, mode & 0o2000 != 0, 's', 'S'),
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        special(mode & 0o001 != 0, mode & 0o1000 != 0, 't', 'T'),
    ]
    .into_iter()
    .collect();
    format!("{text} ({:o})", mode & 0o7777)
}

fn time_string(time: Option<SystemTime>) -> String {
    match time {
        Some(time)
            if time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO) > Duration::ZERO =>
        {
            format::format_mtime(time)
        }
        _ => "-".into(),
    }
}

fn user_name(uid: u32) -> String {
    let mut buf = vec![0 as libc::c_char; 4096];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut out) };
    if rc == 0 && !out.is_null() && !pwd.pw_name.is_null() {
        let name = unsafe { CStr::from_ptr(pwd.pw_name) }.to_string_lossy();
        return format!("{name} ({uid})");
    }
    uid.to_string()
}

fn group_name(gid: u32) -> String {
    let mut buf = vec![0 as libc::c_char; 4096];
    let mut grp: libc::group = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::group = std::ptr::null_mut();
    let rc = unsafe { libc::getgrgid_r(gid, &mut grp, buf.as_mut_ptr(), buf.len(), &mut out) };
    if rc == 0 && !out.is_null() && !grp.gr_name.is_null() {
        let name = unsafe { CStr::from_ptr(grp.gr_name) }.to_string_lossy();
        return format!("{name} ({gid})");
    }
    gid.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_read_like_ls() {
        assert_eq!(mode_string(0o100755), "rwxr-xr-x (755)");
        assert_eq!(mode_string(0o100644), "rw-r--r-- (644)");
        assert_eq!(mode_string(0o41777), "rwxrwxrwt (1777)");
        assert_eq!(mode_string(0o104755), "rwsr-xr-x (4755)");
        assert_eq!(mode_string(0o102644), "rw-r-Sr-- (2644)");
    }

    #[test]
    fn digits_group_by_thousands() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1000), "1,000");
        assert_eq!(group_digits(1234567), "1,234,567");
        assert_eq!(size_text(512), "512 B");
        assert_eq!(size_text(2048), "2.0 KB (2,048 bytes)");
    }

    #[test]
    fn inspects_files_links_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let file = sub.join("a.txt");
        fs::write(&file, b"hello").unwrap();
        fs::write(sub.join("b.bin"), vec![0u8; 100]).unwrap();
        fs::create_dir(sub.join("inner")).unwrap();
        fs::write(sub.join("inner/c"), b"xyz").unwrap();
        let link = dir.path().join("to-a");
        std::os::unix::fs::symlink(&file, &link).unwrap();

        let props = inspect(&file, home).unwrap();
        assert_eq!(props.name, "a.txt");
        assert_eq!(props.location, "~/sub");
        assert_eq!(props.kind, "File");
        assert_eq!(props.size, Some(5));
        assert!(!props.is_dir);
        assert!(props.link_target.is_none());

        let props = inspect(&link, home).unwrap();
        assert_eq!(props.kind, "Link to file");
        assert_eq!(props.link_target.as_deref(), Some(file.to_str().unwrap()));

        let props = inspect(&sub, home).unwrap();
        assert_eq!(props.kind, "Folder");
        assert!(props.is_dir);
        assert_eq!(props.size, None);

        let usage = folder_usage(&sub);
        assert_eq!(usage.files, 3);
        assert_eq!(usage.dirs, 1);
        assert_eq!(usage.bytes, 108);
        assert_eq!(usage.skipped, 0);
        assert_eq!(usage_text(&usage), "108 B, 3 files, 1 folder");

        assert!(inspect(&dir.path().join("missing"), home).is_err());
    }
}
