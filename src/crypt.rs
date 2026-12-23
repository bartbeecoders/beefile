//! Copies encrypted with a password, in the age format (age-encryption.org/v1).
//!
//! age is a small, versioned, documented format with several independent
//! implementations (`age`, `rage`, Go and JS libraries), so the files stay
//! readable without BeeFile: `age -d note.txt.age > note.txt`. The password
//! goes through scrypt; the content is sealed with ChaCha20-Poly1305 in 64 KiB
//! chunks, each authenticated, so any change or truncation is caught.
//!
//! Each file becomes `name.age`; folders are recreated with every file in
//! them encrypted. Links, sockets and devices are left out.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use age::secrecy::SecretString;
use sha2::{Digest, Sha256};

use crate::cloud::Progress;
use crate::player::ByteSource;
use crate::fsops;

pub const EXT: &str = "age";

/// The saved password lives in the desktop keyring, like the MEGA session:
/// on this computer only, and encrypted at rest by the keyring.
const KEYRING: &str = "encryption";

/// The password saved with `save_password`. Blocking: it asks the keyring.
pub fn saved_password() -> Option<String> {
    crate::cloud::keyring_get(KEYRING).map(|text| text.trim_end_matches('\n').to_string())
}

pub fn save_password(password: &str) -> Result<(), String> {
    crate::cloud::keyring_put(KEYRING, "BeeFile encryption password", password)
}

pub fn forget_password() {
    crate::cloud::keyring_del(KEYRING);
}

/// scrypt cost, N = 2^18: about a quarter to half a second and 256 MiB per
/// file. Fixed rather than tuned to this machine, so a slower one can still
/// open the files and a batch of photos does not take a second each.
const WORK_FACTOR: u8 = 18;

/// A password must be at least this long.
pub const MIN_PASSWORD: usize = 8;

pub struct Outcome {
    /// What was made directly in the destination: `.age` files and folders.
    pub made: Vec<PathBuf>,
    pub files: usize,
    /// Of `files`, those copied as they are (see `encrypt_movies_into`).
    pub plain: usize,
    /// Links and special files that were left out.
    pub skipped: usize,
}

/// Files encrypted at once. Each holds 256 MiB for scrypt while it starts.
const WORKERS: usize = 4;

/// Encrypt `sources` into the folder `dest`. With `verify`, each new file is
/// decrypted again and compared with its source, which a move needs before
/// it removes the originals. Esc (`fsops::request_cancel`) stops it; files
/// in progress are removed, finished ones stay. `progress` counts the bytes
/// read, and with `verify` the bytes read back as well.
pub fn encrypt_into(
    sources: &[PathBuf],
    dest: &Path,
    password: &str,
    verify: bool,
    progress: &Arc<Progress>,
) -> Result<Outcome, String> {
    encrypt_some(sources, dest, password, verify, progress, false)
}

/// Like `encrypt_into`, but only movies are encrypted. Everything else
/// (subtitles, covers, files that are `.age` already) arrives as it is.
/// This is what copying to MEGA does by default.
pub fn encrypt_movies_into(
    sources: &[PathBuf],
    dest: &Path,
    password: &str,
    verify: bool,
    progress: &Arc<Progress>,
) -> Result<Outcome, String> {
    encrypt_some(sources, dest, password, verify, progress, true)
}

/// True when `paths` holds a movie that is not encrypted yet: one of them,
/// or a file in one of the folders. Looks at 20,000 files at most.
pub fn has_movie(paths: &[PathBuf]) -> bool {
    let mut left = 20_000usize;
    let mut todo: Vec<PathBuf> = paths.to_vec();
    while let Some(path) = todo.pop() {
        if left == 0 {
            return false;
        }
        left -= 1;
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_file() && crate::player::is_video(&path) {
            return true;
        }
        if meta.is_dir() {
            if let Ok(children) = fs::read_dir(&path) {
                todo.extend(children.flatten().map(|child| child.path()));
            }
        }
    }
    false
}

fn encrypt_some(
    sources: &[PathBuf],
    dest: &Path,
    password: &str,
    verify: bool,
    progress: &Arc<Progress>,
    only_movies: bool,
) -> Result<Outcome, String> {
    if password.chars().count() < MIN_PASSWORD {
        return Err(format!("The password needs at least {MIN_PASSWORD} characters"));
    }
    if !dest.is_dir() {
        return Err(format!("Not a folder: {}", dest.display()));
    }
    for src in sources {
        if dest.starts_with(src) {
            return Err("Cannot encrypt a folder into itself".into());
        }
    }
    let mut plan = Plan {
        only_movies,
        ..Plan::default()
    };
    for src in sources {
        if let Some(made) = plan.add(src, dest)? {
            plan.made.push(made);
        }
    }
    let passes = if verify { 2 } else { 1 };
    progress.set_totals(plan.jobs.len() as u64, plan.bytes * passes);
    run(&plan.jobs, password, verify, progress)?;
    Ok(Outcome {
        made: plan.made,
        files: plan.jobs.len(),
        plain: plan.jobs.iter().filter(|job| !job.2).count(),
        skipped: plan.skipped,
    })
}

/// Folders are made while planning; files wait for `run`.
#[derive(Default)]
struct Plan {
    /// Source, output, and whether to encrypt (else a plain copy).
    jobs: Vec<(PathBuf, PathBuf, bool)>,
    only_movies: bool,
    made: Vec<PathBuf>,
    skipped: usize,
    /// Size of the planned files.
    bytes: u64,
    /// Output names taken by planned files, not on disk yet.
    taken: HashSet<PathBuf>,
}

impl Plan {
    fn add(&mut self, src: &Path, dest_dir: &Path) -> Result<Option<PathBuf>, String> {
        if fsops::cancel_requested() {
            return Err(fsops::CANCELLED.into());
        }
        let meta = fs::symlink_metadata(src).map_err(|err| msg("Reading", src, err))?;
        let name = src
            .file_name()
            .ok_or_else(|| format!("Cannot encrypt {}", src.display()))?
            .to_string_lossy()
            .into_owned();
        if meta.is_dir() {
            let dir = self.free_name(dest_dir, &name, "");
            fs::create_dir(&dir).map_err(|err| msg("Creating", &dir, err))?;
            let mut children: Vec<PathBuf> = fs::read_dir(src)
                .map_err(|err| msg("Reading", src, err))?
                .map(|item| item.map(|item| item.path()))
                .collect::<Result<_, _>>()
                .map_err(|err| msg("Reading", src, err))?;
            children.sort();
            for child in children {
                self.add(&child, &dir)?;
            }
            return Ok(Some(dir));
        }
        if !meta.is_file() {
            self.skipped += 1;
            return Ok(None);
        }
        if self.only_movies && !crate::player::is_video(src) {
            let out = self.free_name(dest_dir, &name, "");
            self.taken.insert(out.clone());
            self.jobs.push((src.to_path_buf(), out.clone(), false));
            return Ok(Some(out));
        }
        let out = self.free_name(dest_dir, &name, &format!(".{EXT}"));
        self.taken.insert(out.clone());
        self.bytes += meta.len();
        self.jobs.push((src.to_path_buf(), out.clone(), true));
        Ok(Some(out))
    }

    /// `dir/name+suffix`, or `dir/name (2)+suffix` and up when that is taken.
    fn free_name(&self, dir: &Path, name: &str, suffix: &str) -> PathBuf {
        let free = |path: &PathBuf| !self.taken.contains(path) && fs::symlink_metadata(path).is_err();
        let first = dir.join(format!("{name}{suffix}"));
        if free(&first) {
            return first;
        }
        (2..)
            .map(|n| dir.join(format!("{name} ({n}){suffix}")))
            .find(free)
            .expect("a free name")
    }
}

/// Encrypt the planned files, a few at a time. The first error stops the rest.
fn run(
    jobs: &[(PathBuf, PathBuf, bool)],
    password: &str,
    verify: bool,
    progress: &Arc<Progress>,
) -> Result<(), String> {
    let next = AtomicUsize::new(0);
    let failed: Mutex<Option<String>> = Mutex::new(None);
    let workers = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .clamp(1, WORKERS)
        .min(jobs.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if failed.lock().unwrap().is_some() {
                    return;
                }
                let Some((src, out, encrypt)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) else {
                    return;
                };
                let done = if *encrypt {
                    encrypt_checked(src, out, password, verify, progress)
                } else {
                    copy_plain(src, out)
                };
                if let Err(err) = done {
                    let _ = fs::remove_file(out);
                    let mut failed = failed.lock().unwrap();
                    // Esc stops every worker; report it over their errors.
                    if failed.is_none() || err == fsops::CANCELLED {
                        *failed = Some(err);
                    }
                    return;
                }
                progress.file_done();
            });
        }
    });
    match failed.into_inner().unwrap() {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// A file that stays as it is: a hard link where that works (no bytes
/// move), else a copy.
fn copy_plain(src: &Path, out: &Path) -> Result<(), String> {
    if fsops::cancel_requested() {
        return Err(fsops::CANCELLED.into());
    }
    if fs::hard_link(src, out).is_ok() {
        return Ok(());
    }
    let (part, file) = fsops::create_part(out)?;
    drop(file);
    let copied = fs::copy(src, &part).map_err(|err| msg("Copying", src, err));
    if let Err(err) = copied {
        let _ = fs::remove_file(&part);
        return Err(err);
    }
    fsops::finish_part(&part, out)
}

fn encrypt_checked(
    src: &Path,
    out: &Path,
    password: &str,
    verify: bool,
    progress: &Arc<Progress>,
) -> Result<(), String> {
    // Written as a part file, renamed once whole and checked: a closed
    // BeeFile or a crash never leaves a cut-off `.age` under the real name.
    let part = fsops::part_path(out);
    let result = (|| {
        let digest = encrypt_file(src, out, &part, password, Some(progress))?;
        if verify && decrypt_digest(&part, password, Some(progress))? != digest {
            return Err(format!("{}: the encrypted copy did not read back the same", src.display()));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
        return result;
    }
    fsops::finish_part(&part, out)
}

/// Encrypt one file; returns the SHA-256 of what was read.
/// The encrypted bytes go to `part`; `out` is checked to be free.
fn encrypt_file(
    src: &Path,
    out: &Path,
    part: &Path,
    password: &str,
    progress: Option<&Arc<Progress>>,
) -> Result<[u8; 32], String> {
    const CHUNK: u64 = 8 << 20;
    let mut recipient = age::scrypt::Recipient::new(SecretString::from(password.to_owned()));
    recipient.set_work_factor(WORK_FACTOR);
    let encryptor = age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
        .map_err(|err| format!("Encrypting {}: {err}", src.display()))?;
    let mut input = Hashing {
        inner: File::open(src).map_err(|err| msg("Reading", src, err))?,
        hash: Sha256::new(),
        progress: progress.cloned(),
    };
    let (created, file) = fsops::create_part(out)?;
    debug_assert_eq!(created, part);
    let mut writer = encryptor
        .wrap_output(io::BufWriter::new(file))
        .map_err(|err| msg("Writing", out, err))?;
    loop {
        if fsops::cancel_requested() {
            return Err(fsops::CANCELLED.into());
        }
        let copied = io::copy(&mut (&mut input).take(CHUNK), &mut writer)
            .map_err(|err| msg("Encrypting", src, err))?;
        if copied < CHUNK {
            break;
        }
    }
    writer
        .finish()
        .and_then(|mut buffered| buffered.flush().map(|_| buffered))
        .and_then(|buffered| buffered.into_inner().map_err(|err| err.into_error()))
        .and_then(|file| file.sync_all())
        .map_err(|err| msg("Writing", out, err))?;
    Ok(input.hash.finalize().into())
}

/// `Heat.mkv.age`: a movie BeeFile encrypted, which it can play as it is.
pub fn is_encrypted_movie(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case(EXT))
        && crate::player::is_video(&path.with_extension(""))
}

/// What `open_source` answers when the password does not open the file.
pub const WRONG_PASSWORD: &str = "Wrong password";

/// The plain bytes of an age file whose encrypted bytes come from `source`,
/// readable from any position: age seals 64 KiB chunks on their own, so a
/// seek decrypts only the chunk it lands in. This is how an encrypted movie
/// plays, also straight from MEGA, without being decrypted to disk first.
/// Deriving the key from the password takes about a second.
pub fn open_source(
    source: Box<dyn ByteSource>,
    password: &str,
) -> Result<Box<dyn ByteSource>, String> {
    use std::io::{Seek, SeekFrom};
    let cancel = source.canceller();
    let input = SourceIo { source, pos: 0 };
    let decryptor = age::Decryptor::new(input).map_err(|err| format!("Not an age file: {err}"))?;
    let mut identity = age::scrypt::Identity::new(SecretString::from(password.to_owned()));
    identity.set_max_work_factor(WORK_FACTOR + 4);
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|err| match err {
            age::DecryptError::DecryptionFailed
            | age::DecryptError::KeyDecryptionFailed
            | age::DecryptError::NoMatchingKeys => WRONG_PASSWORD.to_string(),
            other => format!("Decrypting: {other}"),
        })?;
    // The length is only known from the last chunk.
    let size = reader
        .seek(SeekFrom::End(0))
        .and_then(|size| reader.seek(SeekFrom::Start(0)).map(|_| size))
        .map_err(|err| format!("Decrypting: {err}"))?;
    Ok(Box::new(Decrypted { reader, size, cancel }))
}

/// A `ByteSource` as the `Read + Seek` that age wants.
struct SourceIo {
    source: Box<dyn ByteSource>,
    pos: u64,
}

impl Read for SourceIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.source.read(buf).map_err(io::Error::other)?;
        self.pos += count as u64;
        Ok(count)
    }
}

impl io::Seek for SourceIo {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        let target = match pos {
            io::SeekFrom::Start(pos) => Some(pos),
            io::SeekFrom::Current(by) => self.pos.checked_add_signed(by),
            io::SeekFrom::End(by) => self.source.size().checked_add_signed(by),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.source.seek(target).map_err(io::Error::other)?;
        self.pos = target;
        Ok(target)
    }
}

struct Decrypted {
    reader: age::stream::StreamReader<SourceIo>,
    size: u64,
    cancel: Arc<dyn Fn() + Send + Sync>,
}

impl ByteSource for Decrypted {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        self.reader.read(buf).map_err(|err| err.to_string())
    }

    fn seek(&mut self, pos: u64) -> Result<(), String> {
        io::Seek::seek(&mut self.reader, io::SeekFrom::Start(pos))
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    fn canceller(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::clone(&self.cancel)
    }
}

/// Decrypt `file` with `password` and return the SHA-256 of the plain text.
pub fn decrypt_digest(
    file: &Path,
    password: &str,
    progress: Option<&Arc<Progress>>,
) -> Result<[u8; 32], String> {
    let mut sink = Hashing {
        inner: io::sink(),
        hash: Sha256::new(),
        progress: progress.cloned(),
    };
    decrypt_to(file, password, &mut sink)?;
    Ok(sink.hash.finalize().into())
}

/// Decrypt `file` with `password` into `out`.
pub fn decrypt_to(file: &Path, password: &str, out: &mut impl Write) -> Result<(), String> {
    let input = BufReader::new(File::open(file).map_err(|err| msg("Reading", file, err))?);
    let decryptor = age::Decryptor::new_buffered(input)
        .map_err(|err| format!("Decrypting {}: {err}", file.display()))?;
    let mut identity = age::scrypt::Identity::new(SecretString::from(password.to_owned()));
    // Accept files made with more work than ours, as other age tools make them.
    identity.set_max_work_factor(WORK_FACTOR + 4);
    let mut reader = decryptor
        .decrypt(std::iter::once(&identity as &dyn age::Identity))
        .map_err(|err| format!("Decrypting {}: {err}", file.display()))?;
    io::copy(&mut reader, out).map_err(|err| msg("Decrypting", file, err))?;
    Ok(())
}

fn msg(action: &str, path: &Path, err: io::Error) -> String {
    format!("{action} {}: {err}", path.display())
}

/// Hashes and counts what passes through, read or written.
struct Hashing<T> {
    inner: T,
    hash: Sha256,
    progress: Option<Arc<Progress>>,
}

impl<T> Hashing<T> {
    fn pass(&mut self, bytes: &[u8]) {
        self.hash.update(bytes);
        if let Some(progress) = &self.progress {
            progress.add_bytes(bytes.len() as u64);
        }
    }
}

impl<T: Read> Read for Hashing<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.pass(&buf[..read]);
        Ok(read)
    }
}

impl<T: Write> Write for Hashing<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.pass(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An encrypted file read through `open_source` from any position gives
    /// the plain bytes, and a wrong password is told apart from other errors.
    #[test]
    fn an_encrypted_file_reads_from_any_position() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dest = dir.path().join("dest");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dest).unwrap();
        // Three chunks and a bit, so seeks cross chunk edges.
        let plain: Vec<u8> = (0..200_000u32).map(|n| (n * 7 % 253) as u8).collect();
        fs::write(src.join("film.mkv"), &plain).unwrap();
        let password = "correct horse battery";
        let progress = Progress::new("Encrypting", 1, plain.len() as u64);
        encrypt_into(&[src.join("film.mkv")], &dest, password, false, &progress).unwrap();
        let sealed = dest.join("film.mkv.age");
        assert!(is_encrypted_movie(&sealed));
        assert!(!is_encrypted_movie(Path::new("notes.txt.age")));
        assert!(!is_encrypted_movie(Path::new("film.mkv")));

        let open = |password: &str| {
            let file = crate::player::FileSource::open(&sealed).unwrap();
            open_source(Box::new(file), password)
        };
        assert_eq!(open("not the password").err().as_deref(), Some(WRONG_PASSWORD));

        let mut source = open(password).unwrap();
        assert_eq!(source.size(), plain.len() as u64);
        let mut buf = vec![0u8; 5000];
        for start in [0usize, 65_536, 65_530, 131_072 + 99, 199_990, 12, 200_000] {
            source.seek(start as u64).unwrap();
            let mut got = Vec::new();
            while got.len() < buf.len() {
                let count = source.read(&mut buf).unwrap();
                if count == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..count]);
            }
            let end = (start + got.len()).min(plain.len());
            assert_eq!(got[..end - start], plain[start..end], "from byte {start}");
            assert!(start + got.len() <= plain.len());
            if start < plain.len() {
                assert!(!got.is_empty(), "nothing read from byte {start}");
            }
        }
    }

    #[test]
    fn encrypts_files_and_folders_and_reads_them_back() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("album")).unwrap();
        fs::write(src.join("note.txt"), b"hello").unwrap();
        let big: Vec<u8> = (0..(9u32 << 20)).map(|i| (i % 253) as u8).collect();
        fs::write(src.join("album/photo.jpg"), &big).unwrap();
        std::os::unix::fs::symlink("note.txt", src.join("link")).unwrap();
        let dest = dir.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let password = "correct horse";

        let started = std::time::Instant::now();
        let progress = Progress::new("Encrypting", 0, 0);
        let outcome = encrypt_into(
            &[src.join("note.txt"), src.join("album"), src.join("link")],
            &dest,
            password,
            true,
            &progress,
        )
        .unwrap();
        // Read once to encrypt and once to verify.
        assert_eq!(progress.snapshot(), (2, 2, 2 * (5 + big.len() as u64), 2 * (5 + big.len() as u64)));
        assert_eq!(progress.fraction(), Some(1.0));
        eprintln!("2 files, encrypted and verified in {:?}", started.elapsed());
        assert_eq!((outcome.files, outcome.plain, outcome.skipped), (2, 0, 1));

        {
            // Movies only: the movie is sealed, its subtitles and a file that
            // is sealed already arrive as they are.
            let films = dir.path().join("films");
            fs::create_dir_all(films.join("Season 1")).unwrap();
            fs::write(films.join("Season 1/e01.mkv"), b"movie bytes").unwrap();
            fs::write(films.join("Season 1/e01.srt"), b"subtitles").unwrap();
            fs::write(films.join("Season 1/e02.mkv.age"), b"sealed before").unwrap();
            assert!(has_movie(&[films.clone()]));
            assert!(!has_movie(&[films.join("Season 1/e01.srt"), films.join("Season 1/e02.mkv.age")]));
            let out = dir.path().join("out");
            fs::create_dir_all(&out).unwrap();
            let outcome = encrypt_movies_into(&[films.join("Season 1")], &out, password, true, &progress).unwrap();
            assert_eq!((outcome.files, outcome.plain), (3, 2));
            assert_eq!(outcome.made, vec![out.join("Season 1")]);
            assert_eq!(fs::read(out.join("Season 1/e01.srt")).unwrap(), b"subtitles");
            assert_eq!(fs::read(out.join("Season 1/e02.mkv.age")).unwrap(), b"sealed before");
            assert!(!out.join("Season 1/e01.mkv").exists());
            let mut movie = Vec::new();
            decrypt_to(&out.join("Season 1/e01.mkv.age"), password, &mut movie).unwrap();
            assert_eq!(movie, b"movie bytes");
        }
        assert_eq!(outcome.made, vec![dest.join("note.txt.age"), dest.join("album")]);

        let mut plain = Vec::new();
        decrypt_to(&dest.join("note.txt.age"), password, &mut plain).unwrap();
        assert_eq!(plain, b"hello");
        let mut photo = Vec::new();
        decrypt_to(&dest.join("album/photo.jpg.age"), password, &mut photo).unwrap();
        assert_eq!(photo, big);
        assert!(!fs::read(dest.join("note.txt.age")).unwrap().windows(5).any(|w| w == b"hello"));
        assert!(decrypt_to(&dest.join("note.txt.age"), "wrong password", &mut Vec::new()).is_err());

        // A second run does not overwrite: it picks a free name.
        let again = encrypt_into(&[src.join("note.txt")], &dest, password, false, &progress).unwrap();
        assert_eq!(again.made, vec![dest.join("note.txt (2).age")]);
    }

    #[test]
    fn refuses_short_passwords_and_folders_into_themselves() {
        let progress = Progress::new("Encrypting", 0, 0);
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), b"a").unwrap();
        assert!(encrypt_into(&[dir.path().join("a")], dir.path(), "short", false, &progress).is_err());
        let inner = dir.path().join("inner");
        fs::create_dir(&inner).unwrap();
        assert!(encrypt_into(&[dir.path().to_path_buf()], &inner, "long enough", false, &progress).is_err());
    }
}
