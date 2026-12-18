//! What the preview pane shows for the row under the cursor. `load` reads the
//! file or folder and belongs on a background thread.

use std::fs;
use std::io::Read;
use std::path::Path;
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
