//! What the preview pane shows for the row under the cursor. `load` reads the
//! file or folder and belongs on a background thread.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use crate::model::is_hidden_name;
use crate::openers;

/// Bytes of a text file read for the preview.
const TEXT_BYTES: usize = 256 * 1024;
/// Lines of a text file shown.
const TEXT_LINES: usize = 2000;
/// Characters kept of one line. The pane does not wrap.
const LINE_CHARS: usize = 400;
/// Names listed for a folder.
const FOLDER_NAMES: usize = 500;

#[derive(Clone, Debug, PartialEq)]
pub enum Preview {
    Text {
        lines: Vec<String>,
        /// The file has more than was read.
        truncated: bool,
    },
    Image,
    /// A HEIC photo, and the JPEG made of it for the pane.
    Photo(PathBuf),
    /// A movie. The pane plays it with the player, see `playerview`.
    Video,
    Folder {
        /// Name, and whether it is a folder. Folders first, then by name.
        names: Vec<(String, bool)>,
        dirs: usize,
        files: usize,
        hidden: usize,
    },
    /// Not text, image, or folder. The pane shows facts only.
    Binary,
    Error(String),
}

pub fn load(path: &Path, show_hidden: bool) -> Preview {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => return Preview::Error(err.to_string()),
    };
    if meta.is_dir() {
        return folder(path, show_hidden);
    }
    if !meta.is_file() {
        return Preview::Binary;
    }
    if is_image(path) {
        return Preview::Image;
    }
    if is_heif(path) {
        return match heif_jpeg(path) {
            Ok(jpeg) => Preview::Photo(jpeg),
            Err(err) => Preview::Error(err),
        };
    }
    if crate::player::is_video(path) || crate::crypt::is_encrypted_movie(path) {
        return Preview::Video;
    }
    if !openers::is_text_file(path) {
        return Preview::Binary;
    }
    text(path, meta.len())
}

/// Formats the pane draws as a picture.
pub fn is_image(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff" | "svg"
    )
}

/// Photos GPUI cannot draw itself: an iPhone's HEIC, and AVIF.
pub fn is_heif(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "heic" | "heif" | "hif" | "avif"))
}

/// JPEGs of HEIC photos kept, newest first.
const HEIF_KEPT: usize = 200;

/// The JPEG for a photo: its path, size and modified time name it, so a
/// changed photo gets a new one.
fn heif_cache(path: &Path) -> Result<PathBuf, String> {
    use sha2::Digest;
    let meta = fs::metadata(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let key = format!("{}|{}|{:?}", path.display(), meta.len(), meta.modified().ok());
    let name: String = sha2::Sha256::digest(key.as_bytes())
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(crate::cloud::cache_dir().with_file_name("heic").join(format!("{name}.jpg")))
}

/// Its JPEG was made before: showing it costs nothing.
pub fn heif_ready(path: &Path) -> bool {
    heif_cache(path).is_ok_and(|jpeg| jpeg.is_file())
}

/// A JPEG of a HEIC photo, upright, made once by libheif's `heif-convert`
/// (about 0.15 s for 12 megapixels). Blocking.
pub fn heif_jpeg(path: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let jpeg = heif_cache(path)?;
    if jpeg.is_file() {
        return Ok(jpeg);
    }
    let dir = jpeg.parent().ok_or("no cache folder")?;
    let failed = |err: std::io::Error| format!("{}: {err}", dir.display());
    fs::create_dir_all(dir).map_err(failed)?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    // Its own folder: a file with several pictures gives out-1.jpg, out-2.jpg.
    let work = dir.join(format!(".{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    fs::create_dir_all(&work).map_err(failed)?;
    let result = (|| {
        let out = Command::new("heif-convert")
            .args(["--quiet", "-q", "88"])
            .arg(path)
            .arg(work.join("out.jpg"))
            .output()
            .map_err(|err| format!("HEIC photos need heif-convert (package libheif): {err}"))?;
        let made = ["out.jpg", "out-1.jpg"].iter().map(|name| work.join(name)).find(|made| made.is_file());
        match made.filter(|_| out.status.success()) {
            Some(made) => fs::rename(made, &jpeg).map_err(failed),
            None => {
                let said = String::from_utf8_lossy(&out.stderr);
                Err(format!("Cannot read this photo: {}", said.lines().next().unwrap_or("heif-convert failed")))
            }
        }
    })();
    let _ = fs::remove_dir_all(&work);
    result?;
    prune(dir, HEIF_KEPT);
    Ok(jpeg)
}

/// Keep the newest `keep` JPEGs in our cache folder.
fn prune(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut files: Vec<_> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jpg"))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    files.sort_by(|a, b| b.cmp(a));
    for (_, path) in files.into_iter().skip(keep) {
        let _ = fs::remove_file(path);
    }
}

fn text(path: &Path, len: u64) -> Preview {
    let mut buf = Vec::with_capacity(TEXT_BYTES.min(len as usize));
    let read =
        fs::File::open(path).and_then(|file| file.take(TEXT_BYTES as u64).read_to_end(&mut buf));
    if let Err(err) = read {
        return Preview::Error(err.to_string());
    }
    let mut truncated = len > buf.len() as u64;
    if truncated {
        // Drop a line cut in half by the byte limit.
        if let Some(end) = buf.iter().rposition(|byte| *byte == b'\n') {
            buf.truncate(end);
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = Vec::new();
    for line in text.lines() {
        if lines.len() == TEXT_LINES {
            truncated = true;
            break;
        }
        lines.push(clean_line(line));
    }
    Preview::Text { lines, truncated }
}

/// Tabs become four spaces, other control characters drop out, and a long
/// line is cut.
fn clean_line(line: &str) -> String {
    let mut out = String::new();
    for (count, ch) in line.chars().enumerate() {
        if count == LINE_CHARS {
            out.push('…');
            break;
        }
        match ch {
            '\t' => out.push_str("    "),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

fn folder(path: &Path, show_hidden: bool) -> Preview {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) => return Preview::Error(err.to_string()),
    };
    let (mut names, mut dirs, mut files, mut hidden) = (Vec::new(), 0, 0, 0);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && is_hidden_name(&name) {
            hidden += 1;
            continue;
        }
        let is_dir = entry.path().is_dir();
        if is_dir {
            dirs += 1;
        } else {
            files += 1;
        }
        names.push((name, is_dir));
    }
    names.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| crate::model::natural_cmp(&a.0, &b.0))
    });
    names.truncate(FOLDER_NAMES);
    Preview::Folder {
        names,
        dirs,
        files,
        hidden,
    }
}

/// The desktop's monospace font, from fontconfig, for text previews.
pub fn mono_font() -> &'static str {
    static FONT: OnceLock<String> = OnceLock::new();
    FONT.get_or_init(|| {
        std::process::Command::new("fc-match")
            .args(["-f", "%{family[0]}", "monospace"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "monospace".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_text_images_folders_and_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("notes.txt"), "one\n\ttwo\nthree").unwrap();
        fs::write(root.join("photo.PNG"), b"not really").unwrap();
        fs::write(root.join("blob.bin"), [0u8, 1, 2, 0, 255]).unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join(".hidden"), "x").unwrap();

        assert_eq!(
            load(&root.join("notes.txt"), false),
            Preview::Text {
                lines: vec!["one".into(), "    two".into(), "three".into()],
                truncated: false,
            }
        );
        assert_eq!(load(&root.join("photo.PNG"), false), Preview::Image);
        assert_eq!(load(&root.join("blob.bin"), false), Preview::Binary);
        assert!(matches!(
            load(&root.join("missing"), false),
            Preview::Error(_)
        ));

        let Preview::Folder {
            names,
            dirs,
            files,
            hidden,
        } = load(root, false)
        else {
            panic!("folder preview");
        };
        assert_eq!((dirs, files, hidden), (1, 3, 1));
        assert_eq!(names[0], ("sub".to_string(), true));
        let Preview::Folder { hidden, files, .. } = load(root, true) else {
            panic!("folder preview");
        };
        assert_eq!((hidden, files), (0, 4));
    }

    #[test]
    fn heic_shows_as_a_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        // A real picture, made here: heif-enc comes with heif-convert.
        let png = dir.path().join("a.png");
        let heic = dir.path().join("a.HEIC");
        image::RgbImage::from_pixel(64, 32, image::Rgb([200, 30, 30])).save(&png).unwrap();
        let made = Command::new("heif-enc").arg(&png).arg("-o").arg(&heic).output();
        if made.is_ok_and(|out| out.status.success()) {
            let Preview::Photo(jpeg) = load(&heic, false) else {
                panic!("photo preview");
            };
            assert!(heif_ready(&heic));
            assert_eq!(image::image_dimensions(&jpeg).unwrap(), (64, 32));
            fs::remove_file(jpeg).unwrap();
        }
        let bad = dir.path().join("bad.heic");
        fs::write(&bad, b"not a photo").unwrap();
        assert!(matches!(load(&bad, false), Preview::Error(_)));
    }

    #[test]
    fn prune_keeps_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..4u64 {
            let file = fs::File::create(dir.path().join(format!("{n}.jpg"))).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(n)).unwrap();
        }
        prune(dir.path(), 2);
        let left: Vec<bool> = (0..4).map(|n| dir.path().join(format!("{n}.jpg")).exists()).collect();
        assert_eq!(left, [false, false, true, true]);
    }

    #[test]
    fn long_text_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.txt");
        let line = "x".repeat(LINE_CHARS + 10);
        fs::write(&file, format!("{line}\n").repeat(TEXT_LINES + 5)).unwrap();
        let Preview::Text { lines, truncated } = load(&file, false) else {
            panic!("text preview");
        };
        assert!(truncated);
        assert!(lines.len() <= TEXT_LINES);
        assert_eq!(lines[0].chars().count(), LINE_CHARS + 1);
    }
}
