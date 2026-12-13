//! Disk usage mode: how much data each folder holds, and the heat color a row
//! gets for it. `tree_size` walks a tree and belongs on a background thread.

use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// What a walk found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Measure {
    /// Bytes under the folder.
    Bytes(u64),
    /// A kernel filesystem such as /proc or /sys. Its sizes mean nothing.
    Virtual,
    /// The walk was stopped before it finished.
    Cancelled,
}

/// Apparent size of every file under `dir`, like `du -sbx`. The walk stays on
/// the filesystem `dir` is on, does not follow links, and counts a hard-linked
/// file once. Unreadable folders are skipped. `cancel` stops it early.
pub fn tree_size(dir: &Path, cancel: &AtomicBool) -> Measure {
    if is_virtual_fs(dir) {
        return Measure::Virtual;
    }
    let Ok(root) = fs::symlink_metadata(dir) else {
        return Measure::Bytes(0);
    };
    let dev = root.dev();
    let mut seen = HashSet::new();
    let mut bytes = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    let mut steps = 0u32;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            steps = steps.wrapping_add(1);
            if steps.is_multiple_of(256) && cancel.load(Ordering::Relaxed) {
                return Measure::Cancelled;
            }
            // DirEntry::metadata does not follow symlinks.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                if meta.dev() == dev {
                    stack.push(entry.path());
                }
            } else if meta.nlink() > 1 {
                if seen.insert((meta.dev(), meta.ino())) {
                    bytes += meta.len();
                }
            } else {
                bytes += meta.len();
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Measure::Cancelled;
    }
    Measure::Bytes(bytes)
}

fn is_virtual_fs(path: &Path) -> bool {
    const VIRTUAL: &[i64] = &[
        0x9fa0,      // proc
        0x6265_6572, // sysfs
        0x1cd1,      // devpts
        0x0027_e0eb, // cgroup
        0x6367_7270, // cgroup2
        0x6462_6720, // debugfs
        0x7472_6163, // tracefs
        0x7363_6673, // securityfs
        0xcafe_4a11, // bpf
        0x6165_676c, // pstore
        0xde5e_81e4, // efivarfs
        0x6265_6570, // configfs
        0x6573_5543, // fusectl
        0x1980_0202, // mqueue
    ];
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    VIRTUAL.contains(&(stat.f_type as i64))
}

/// Where `bytes` sits between nothing (0.0) and the largest item (1.0).
/// The square root spreads out the small end, so a folder a tenth the size of
/// the largest still reads as warm rather than plain green.
pub fn heat(bytes: u64, max: u64) -> f32 {
    if max == 0 {
        return 0.0;
    }
    ((bytes as f64 / max as f64).sqrt()).clamp(0.0, 1.0) as f32
}

/// Green at 0.0 through yellow to red at 1.0.
pub fn heat_color(t: f32) -> u32 {
    let hue = 120.0 * (1.0 - t.clamp(0.0, 1.0));
    hsl(hue, 0.72, 0.52)
}

/// `color` laid over `base` at `amount` (0.0 keeps `base`).
pub fn mix(base: u32, color: u32, amount: f32) -> u32 {
    let a = amount.clamp(0.0, 1.0);
    let channel = |shift: u32| {
        let b = ((base >> shift) & 0xff) as f32;
        let c = ((color >> shift) & 0xff) as f32;
        ((b + (c - b) * a).round() as u32).min(255)
    };
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

fn hsl(hue: f32, sat: f32, light: f32) -> u32 {
    let c = (1.0 - (2.0 * light - 1.0).abs()) * sat;
    let h = hue / 60.0;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = light - c / 2.0;
    let to = |v: f32| (((v + m) * 255.0).round() as u32).min(255);
    (to(r) << 16) | (to(g) << 8) | to(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heat_runs_green_to_red() {
        assert_eq!(heat(0, 0), 0.0);
        assert_eq!(heat(100, 100), 1.0);
        assert!((heat(25, 100) - 0.5).abs() < 1e-6);
        let green = heat_color(0.0);
        let red = heat_color(1.0);
        assert!((green >> 8) & 0xff > (green >> 16) & 0xff);
        assert!((red >> 16) & 0xff > (red >> 8) & 0xff);
        assert_eq!(mix(0x000000, 0xffffff, 0.0), 0x000000);
        assert_eq!(mix(0x000000, 0xffffff, 1.0), 0xffffff);
        assert_eq!(mix(0x000000, 0xff0000, 0.5), 0x800000);
    }

    #[test]
    fn sizes_a_tree_without_links_and_stops_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("top"), vec![0u8; 10]).unwrap();
        fs::write(root.join("a/one"), vec![0u8; 100]).unwrap();
        fs::write(root.join("a/b/two"), vec![0u8; 1000]).unwrap();
        fs::hard_link(root.join("a/one"), root.join("a/b/one-again")).unwrap();
        std::os::unix::fs::symlink(root.join("a"), root.join("loop")).unwrap();

        let go = AtomicBool::new(false);
        assert_eq!(tree_size(&root.join("a"), &go), Measure::Bytes(1100));
        let link_len = fs::symlink_metadata(root.join("loop")).unwrap().len();
        assert_eq!(tree_size(root, &go), Measure::Bytes(1110 + link_len));

        let stop = AtomicBool::new(true);
        assert_eq!(tree_size(root, &stop), Measure::Cancelled);
    }
}
