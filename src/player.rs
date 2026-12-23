//! Movie playback through libmpv.
//!
//! mpv decodes, keeps audio and video in step, draws subtitles and plays the
//! sound. BeeFile asks it for each finished picture as plain pixels (mpv's
//! software render API) and paints those in its own window. Nothing here
//! knows about GPUI.
//!
//! A `Player` owns one mpv core and two threads: one waits for mpv's events
//! and keeps `State` current, the other renders pictures. Both poke the
//! channel given out by `Player::new` when there is something new to show.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

/// Movie files BeeFile plays itself, by extension.
const VIDEO_EXT: &[&str] = &[
    "mkv", "mp4", "m4v", "webm", "avi", "mov", "mpg", "mpeg", "ts", "mts", "m2ts", "wmv", "flv",
    "ogv", "3gp", "vob",
];

pub fn is_video(path: &Path) -> bool {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|ext| VIDEO_EXT.contains(&ext.as_str()))
}

/// Bytes mpv can read from any position: a file that is not on disk.
pub trait ByteSource: Send {
    fn size(&self) -> u64;
    /// Blocks until there is data. Zero is the end.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String>;
    fn seek(&mut self, pos: u64) -> Result<(), String>;
    /// Called from another thread: a blocked `read` must return soon, and
    /// later ones fail.
    fn canceller(&self) -> Arc<dyn Fn() + Send + Sync>;
}

/// A file on disk as a `ByteSource`, for what mpv cannot read by itself
/// (an encrypted movie).
pub struct FileSource {
    file: std::fs::File,
    size: u64,
}

impl FileSource {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = std::fs::File::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
        let size = file
            .metadata()
            .map_err(|err| format!("{}: {err}", path.display()))?
            .len();
        Ok(Self { file, size })
    }
}

impl ByteSource for FileSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        std::io::Read::read(&mut self.file, buf).map_err(|err| err.to_string())
    }

    fn seek(&mut self, pos: u64) -> Result<(), String> {
        std::io::Seek::seek(&mut self.file, std::io::SeekFrom::Start(pos))
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    fn canceller(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::new(|| {})
    }
}

/// Opens the source. mpv may open it more than once.
pub type SourceFactory = Arc<dyn Fn() -> Result<Box<dyn ByteSource>, String> + Send + Sync>;

/// What to play.
#[derive(Clone)]
pub enum Media {
    File(PathBuf),
    /// `key` names the source, for the position mpv remembers.
    Source { key: String, open: SourceFactory },
}

/// What `Player::close` does with the place the movie was stopped at. A
/// player made with `Player::new(true)` continues from a saved place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    Save,
    /// Drop a saved place: the movie was watched to the end.
    Forget,
    Leave,
}

/// What the player is doing, as last heard from mpv.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub loaded: bool,
    pub time: f64,
    pub duration: f64,
    pub paused: bool,
    pub buffering: bool,
    pub seeking: bool,
    pub ended: bool,
    pub volume: f64,
    pub muted: bool,
    /// Display size of the video, 0 until known.
    pub width: u32,
    pub height: u32,
    pub video_format: String,
    pub audio_format: String,
    /// "no" when off, else the track number.
    pub sub_id: String,
    pub sub_lang: String,
    pub audio_id: String,
    pub audio_lang: String,
    /// Seconds read ahead of the current position.
    pub cached: f64,
    pub error: Option<String>,
}

/// One picture, BGRA with opaque alpha, `width * 4` bytes a row.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

pub struct Player {
    inner: Arc<Inner>,
    threads: Option<(JoinHandle<()>, JoinHandle<()>)>,
}

struct Inner {
    mpv: *mut c_void,
    ctx: *mut c_void,
    state: Mutex<State>,
    frame: Mutex<Option<Frame>>,
    /// Wanted picture size, width in the high half. 0 renders nothing.
    target: AtomicU64,
    /// Render even when mpv has no new picture (the size changed).
    force: AtomicBool,
    pending: Mutex<bool>,
    wake: Condvar,
    quit: AtomicBool,
    changed: async_channel::Sender<()>,
    source: Mutex<Option<SourceFactory>>,
    /// Why the source stopped, in words better than mpv's "loading failed".
    source_error: Arc<Mutex<Option<String>>>,
}

// The mpv handle and render context may be used from any thread.
unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

impl Player {
    /// `resume` continues a file where it was left (see `Position`). The
    /// receiver gets a message when `state` or `take_frame` has news.
    pub fn new(resume: bool) -> Result<(Self, async_channel::Receiver<()>), String> {
        let (changed, rx) = async_channel::bounded(1);
        unsafe {
            // mpv refuses to start under a locale with a decimal comma.
            libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr());
            let mpv = mpv_create();
            if mpv.is_null() {
                return Err("mpv could not start".into());
            }
            let watch_later = crate::cloud::state_dir().join("watch-later");
            let watch_later = watch_later.to_string_lossy();
            let options: &[(&str, &str)] = &[
                ("vo", "libmpv"),
                ("hwdec", "auto-copy-safe"),
                ("keep-open", "yes"),
                ("idle", "yes"),
                ("keepaspect", "no"),
                ("osd-on-seek", "no"),
                ("sub-auto", "fuzzy"),
                ("audio-client-name", "BeeFile"),
                ("volume-max", "100"),
                ("ytdl", "no"),
                ("osc", "no"),
                ("load-stats-overlay", "no"),
                ("load-console", "no"),
                ("load-auto-profiles", "no"),
                ("load-select", "no"),
                ("load-commands", "no"),
                ("load-positioning", "no"),
                ("load-context-menu", "no"),
                ("input-default-bindings", "no"),
                ("resume-playback", if resume { "yes" } else { "no" }),
                ("watch-later-dir", &watch_later),
                ("watch-later-options", "start,sid,aid"),
            ];
            for (name, value) in options {
                // An option this mpv does not know is not worth failing for.
                let (name, value) = (cstring(name), cstring(value));
                mpv_set_option_string(mpv, name.as_ptr(), value.as_ptr());
            }
            let code = mpv_initialize(mpv);
            if code < 0 {
                mpv_terminate_destroy(mpv);
                return Err(format!("mpv could not start: {}", error_text(code)));
            }
            mpv_request_log_messages(mpv, c"error".as_ptr());

            let mut ctx: *mut c_void = std::ptr::null_mut();
            let mut params = [
                RenderParam {
                    kind: PARAM_API_TYPE,
                    data: c"sw".as_ptr() as *mut c_void,
                },
                RenderParam {
                    kind: 0,
                    data: std::ptr::null_mut(),
                },
            ];
            let code = mpv_render_context_create(&mut ctx, mpv, params.as_mut_ptr());
            if code < 0 {
                mpv_terminate_destroy(mpv);
                return Err(format!("mpv cannot draw here: {}", error_text(code)));
            }

            let inner = Arc::new(Inner {
                mpv,
                ctx,
                state: Mutex::new(State {
                    volume: 100.,
                    sub_id: "no".into(),
                    ..State::default()
                }),
                frame: Mutex::new(None),
                target: AtomicU64::new(0),
                force: AtomicBool::new(false),
                pending: Mutex::new(false),
                wake: Condvar::new(),
                quit: AtomicBool::new(false),
                changed,
                source: Mutex::new(None),
                source_error: Arc::new(Mutex::new(None)),
            });
            let user = Arc::as_ptr(&inner) as *mut c_void;
            mpv_stream_cb_add_ro(mpv, c"beefile".as_ptr(), user, stream_open);
            mpv_render_context_set_update_callback(ctx, Some(on_update), user);
            for (ix, (name, format)) in PROPS.iter().enumerate() {
                let name = cstring(name);
                mpv_observe_property(mpv, ix as u64, name.as_ptr(), *format);
            }

            let events = {
                let inner = Arc::clone(&inner);
                std::thread::Builder::new()
                    .name("beefile-mpv-events".into())
                    .spawn(move || event_loop(&inner))
                    .map_err(|err| err.to_string())?
            };
            let render = {
                let inner = Arc::clone(&inner);
                std::thread::Builder::new()
                    .name("beefile-mpv-render".into())
                    .spawn(move || render_loop(&inner))
                    .map_err(|err| err.to_string())?
            };
            Ok((
                Self {
                    inner,
                    threads: Some((events, render)),
                },
                rx,
            ))
        }
    }

    /// Start `media`. `start` is an mpv position such as `10%`.
    pub fn load(&self, media: &Media, start: Option<&str>, paused: bool) {
        *self.inner.source_error.lock().unwrap() = None;
        {
            let mut state = self.inner.state.lock().unwrap();
            state.loaded = false;
            state.ended = false;
            state.error = None;
            state.time = 0.;
            state.duration = 0.;
            state.width = 0;
            state.height = 0;
        }
        *self.inner.frame.lock().unwrap() = None;
        self.inner.target.store(0, Ordering::Relaxed);
        let target = match media {
            Media::File(path) => {
                *self.inner.source.lock().unwrap() = None;
                // A relative name starting with a dash or holding "://" would
                // be read as something else.
                CString::new(path.as_os_str().as_bytes()).unwrap_or_default()
            }
            Media::Source { key, open } => {
                *self.inner.source.lock().unwrap() = Some(Arc::clone(open));
                cstring(&format!("beefile://{key}"))
            }
        };
        self.command(&["set", "pause", if paused { "yes" } else { "no" }]);
        let mut args = vec![cstring("loadfile"), target];
        if let Some(start) = start {
            args.extend([
                cstring("replace"),
                cstring("-1"),
                cstring(&format!("start={start}")),
            ]);
        }
        self.send(&args);
    }

    /// An mpv input command, such as `["seek", "5", "relative"]`. Does not wait.
    pub fn command(&self, args: &[&str]) {
        let args: Vec<CString> = args.iter().map(|arg| cstring(arg)).collect();
        self.send(&args);
    }

    fn send(&self, args: &[CString]) {
        let mut raw: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
        raw.push(std::ptr::null());
        unsafe {
            mpv_command_async(self.inner.mpv, 0, raw.as_mut_ptr());
        }
    }

    pub fn state(&self) -> State {
        self.inner.state.lock().unwrap().clone()
    }

    /// The newest picture, once.
    pub fn take_frame(&self) -> Option<Frame> {
        self.inner.frame.lock().unwrap().take()
    }

    /// The size pictures are rendered at, in device pixels.
    pub fn set_target(&self, width: u32, height: u32) {
        let packed = (u64::from(width) << 32) | u64::from(height);
        if self.inner.target.swap(packed, Ordering::Relaxed) != packed {
            self.inner.force.store(true, Ordering::Relaxed);
            self.inner.poke_render();
        }
    }

    /// Stop and free mpv, off this thread.
    pub fn close(mut self, position: Position) {
        self.shutdown(position);
    }

    fn shutdown(&mut self, position: Position) {
        let Some((events, render)) = self.threads.take() else {
            return;
        };
        CLOSING.fetch_add(1, Ordering::SeqCst);
        // Silence first: the rest can take a moment.
        self.command(&["set", "pause", "yes"]);
        let inner = Arc::clone(&self.inner);
        let work = move || unsafe {
            inner.quit.store(true, Ordering::Relaxed);
            inner.poke_render();
            let _ = render.join();
            let note = match position {
                Position::Save => Some(c"write-watch-later-config"),
                Position::Forget => Some(c"delete-watch-later-config"),
                Position::Leave => None,
            };
            if let Some(note) = note {
                let mut args = [note.as_ptr(), std::ptr::null()];
                mpv_command(inner.mpv, args.as_mut_ptr());
            }
            mpv_render_context_free(inner.ctx);
            mpv_wakeup(inner.mpv);
            let _ = events.join();
            mpv_terminate_destroy(inner.mpv);
            CLOSING.fetch_sub(1, Ordering::SeqCst);
        };
        if std::thread::Builder::new()
            .name("beefile-mpv-close".into())
            .spawn(work)
            .is_err()
        {
            eprintln!("beefile: could not start a thread to close the player");
            CLOSING.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Players still being closed.
static CLOSING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Wait until every closed player is gone, at most `limit`. Call it before
/// the process exits: mpv torn down halfway through exit can crash.
pub fn wait_closed(limit: std::time::Duration) {
    let deadline = std::time::Instant::now() + limit;
    while CLOSING.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shutdown(Position::Leave);
    }
}

impl Inner {
    fn poke_render(&self) {
        *self.pending.lock().unwrap() = true;
        self.wake.notify_one();
    }

    fn get_int(&self, name: &CStr) -> Option<i64> {
        let mut value = 0i64;
        let code = unsafe {
            mpv_get_property(self.mpv, name.as_ptr(), INT64, &mut value as *mut i64 as *mut c_void)
        };
        (code >= 0).then_some(value)
    }

    fn get_double(&self, name: &CStr) -> Option<f64> {
        let mut value = 0f64;
        let code = unsafe {
            mpv_get_property(self.mpv, name.as_ptr(), DOUBLE, &mut value as *mut f64 as *mut c_void)
        };
        (code >= 0).then_some(value)
    }

    fn poke_ui(&self) {
        let _ = self.changed.try_send(());
    }
}

extern "C" fn on_update(user: *mut c_void) {
    // mpv forbids calling it from here: only wake the render thread.
    let inner = unsafe { &*(user as *const Inner) };
    inner.poke_render();
}

fn render_loop(inner: &Inner) {
    loop {
        {
            let mut pending = inner.pending.lock().unwrap();
            while !*pending && !inner.quit.load(Ordering::Relaxed) {
                pending = inner.wake.wait(pending).unwrap();
            }
            *pending = false;
        }
        if inner.quit.load(Ordering::Relaxed) {
            return;
        }
        let fresh = unsafe { mpv_render_context_update(inner.ctx) } & UPDATE_FRAME != 0;
        let forced = inner.force.swap(false, Ordering::Relaxed);
        if !fresh && !forced {
            continue;
        }
        let packed = inner.target.load(Ordering::Relaxed);
        let (width, height) = ((packed >> 32) as u32, packed as u32);
        if width == 0 || height == 0 {
            continue;
        }
        let stride = width as usize * 4;
        let mut data = vec![0u8; stride * height as usize];
        let mut size = [width as c_int, height as c_int];
        let mut stride_arg = stride;
        let mut params = [
            RenderParam {
                kind: PARAM_SW_SIZE,
                data: size.as_mut_ptr() as *mut c_void,
            },
            RenderParam {
                kind: PARAM_SW_FORMAT,
                data: c"bgr0".as_ptr() as *mut c_void,
            },
            RenderParam {
                kind: PARAM_SW_STRIDE,
                data: &mut stride_arg as *mut usize as *mut c_void,
            },
            RenderParam {
                kind: PARAM_SW_POINTER,
                data: data.as_mut_ptr() as *mut c_void,
            },
            RenderParam {
                kind: 0,
                data: std::ptr::null_mut(),
            },
        ];
        // Waits until the picture is due, which paces playback.
        let code = unsafe { mpv_render_context_render(inner.ctx, params.as_mut_ptr()) };
        if code < 0 {
            continue;
        }
        // The fourth byte is left as garbage: make it opaque.
        for pixel in data.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
        *inner.frame.lock().unwrap() = Some(Frame {
            width,
            height,
            data,
        });
        inner.poke_ui();
    }
}

const FLAG: c_int = 3;
const INT64: c_int = 4;
const DOUBLE: c_int = 5;
const STRING: c_int = 1;

/// Observed properties. The index is the id mpv reports changes under.
const PROPS: &[(&str, c_int)] = &[
    ("time-pos", DOUBLE),
    ("duration", DOUBLE),
    ("pause", FLAG),
    ("paused-for-cache", FLAG),
    ("eof-reached", FLAG),
    ("volume", DOUBLE),
    ("mute", FLAG),
    ("dwidth", INT64),
    ("dheight", INT64),
    ("video-format", STRING),
    ("audio-codec-name", STRING),
    ("sid", STRING),
    ("current-tracks/sub/lang", STRING),
    ("aid", STRING),
    ("current-tracks/audio/lang", STRING),
    ("demuxer-cache-duration", DOUBLE),
    ("seeking", FLAG),
];

fn event_loop(inner: &Inner) {
    loop {
        let event = unsafe { &*mpv_wait_event(inner.mpv, -1.) };
        if inner.quit.load(Ordering::Relaxed) {
            return;
        }
        match event.event_id {
            EVENT_SHUTDOWN => return,
            EVENT_LOG_MESSAGE => {
                let message = unsafe { &*(event.data as *const LogMessage) };
                let (prefix, text) = unsafe { (text(message.prefix), text(message.text)) };
                eprintln!("beefile: mpv: {prefix}: {}", text.trim_end());
            }
            EVENT_START_FILE => {
                let mut state = inner.state.lock().unwrap();
                state.loaded = false;
                state.ended = false;
                state.error = None;
                drop(state);
                inner.poke_ui();
            }
            EVENT_FILE_LOADED | EVENT_VIDEO_RECONFIG => {
                // mpv reports a property only when its value changes. A
                // second movie of the same size or length would never be
                // announced, so these are asked for.
                let (width, height) = (inner.get_int(c"dwidth"), inner.get_int(c"dheight"));
                let duration = inner.get_double(c"duration");
                let mut state = inner.state.lock().unwrap();
                state.loaded = true;
                if let (Some(width), Some(height)) = (width, height) {
                    state.width = width.clamp(0, 16384) as u32;
                    state.height = height.clamp(0, 16384) as u32;
                }
                if let Some(duration) = duration {
                    state.duration = duration;
                }
                drop(state);
                inner.poke_ui();
            }
            EVENT_END_FILE => {
                let end = unsafe { &*(event.data as *const EndFile) };
                if end.reason == END_ERROR {
                    let message = inner
                        .source_error
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap_or_else(|| format!("Cannot play this file: {}", error_text(end.error)));
                    inner.state.lock().unwrap().error = Some(message);
                    inner.poke_ui();
                }
            }
            EVENT_PROPERTY_CHANGE => {
                let property = unsafe { &*(event.data as *const Property) };
                let mut state = inner.state.lock().unwrap();
                let data = property.data;
                let set = property.format != 0 && !data.is_null();
                let flag = || set && unsafe { *(data as *const c_int) } != 0;
                let double = || if set { unsafe { *(data as *const f64) } } else { 0. };
                let int = || if set { unsafe { *(data as *const i64) } } else { 0 };
                let string = || {
                    if set {
                        unsafe { text(*(data as *const *const c_char)) }
                    } else {
                        String::new()
                    }
                };
                match event.reply_userdata {
                    0 => state.time = double(),
                    1 => state.duration = double(),
                    2 => state.paused = flag(),
                    3 => state.buffering = flag(),
                    4 => state.ended = flag(),
                    5 => state.volume = double(),
                    6 => state.muted = flag(),
                    7 => state.width = int().clamp(0, 16384) as u32,
                    8 => state.height = int().clamp(0, 16384) as u32,
                    9 => state.video_format = string(),
                    10 => state.audio_format = string(),
                    11 => state.sub_id = string(),
                    12 => state.sub_lang = string(),
                    13 => state.audio_id = string(),
                    14 => state.audio_lang = string(),
                    15 => state.cached = double(),
                    16 => state.seeking = flag(),
                    _ => {}
                }
                drop(state);
                inner.poke_ui();
            }
            _ => {}
        }
    }
}

struct Cookie {
    source: Box<dyn ByteSource>,
    size: u64,
    cancel: Arc<dyn Fn() + Send + Sync>,
    error: Arc<Mutex<Option<String>>>,
}

extern "C" fn stream_open(user: *mut c_void, _uri: *mut c_char, info: *mut StreamInfo) -> c_int {
    let inner = unsafe { &*(user as *const Inner) };
    let factory = inner.source.lock().unwrap().clone();
    let Some(factory) = factory else {
        return ERROR_LOADING_FAILED;
    };
    match factory() {
        Ok(source) => {
            let cookie = Box::new(Cookie {
                size: source.size(),
                cancel: source.canceller(),
                source,
                error: Arc::clone(&inner.source_error),
            });
            let info = unsafe { &mut *info };
            info.cookie = Box::into_raw(cookie) as *mut c_void;
            info.read = Some(stream_read);
            info.seek = Some(stream_seek);
            info.size = Some(stream_size);
            info.close = Some(stream_close);
            info.cancel = Some(stream_cancel);
            0
        }
        Err(err) => {
            *inner.source_error.lock().unwrap() = Some(err);
            ERROR_LOADING_FAILED
        }
    }
}

extern "C" fn stream_read(cookie: *mut c_void, buf: *mut c_char, len: u64) -> i64 {
    let cookie = unsafe { &mut *(cookie as *mut Cookie) };
    let len = len.min(1 << 20) as usize;
    let buf = unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, len) };
    match cookie.source.read(buf) {
        Ok(count) => count as i64,
        Err(err) => {
            cookie.error.lock().unwrap().get_or_insert(err);
            -1
        }
    }
}

extern "C" fn stream_seek(cookie: *mut c_void, offset: i64) -> i64 {
    let cookie = unsafe { &mut *(cookie as *mut Cookie) };
    let Ok(pos) = u64::try_from(offset) else {
        return ERROR_GENERIC as i64;
    };
    match cookie.source.seek(pos) {
        Ok(()) => offset,
        Err(_) => ERROR_GENERIC as i64,
    }
}

extern "C" fn stream_size(cookie: *mut c_void) -> i64 {
    let cookie = unsafe { &*(cookie as *const Cookie) };
    cookie.size as i64
}

extern "C" fn stream_close(cookie: *mut c_void) {
    drop(unsafe { Box::from_raw(cookie as *mut Cookie) });
}

extern "C" fn stream_cancel(cookie: *mut c_void) {
    // Only `cancel` is touched: the demux thread may be inside `read`.
    let cancel = unsafe { &(*(cookie as *const Cookie)).cancel };
    cancel();
}

/// Keeps the screen awake while a movie plays: mpv has no window of its own
/// to ask the compositor with. hypridle honors this lock. Dropping it ends it.
pub struct Awake(std::process::Child);

impl Awake {
    pub fn hold(why: &str) -> Option<Self> {
        std::process::Command::new("systemd-inhibit")
            .args([
                "--what=idle",
                "--who=BeeFile",
                &format!("--why={why}"),
                "--mode=block",
                "sleep",
                "infinity",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()
            .map(Self)
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `1:02:03`, or `2:03` under an hour.
pub fn clock(seconds: f64) -> String {
    let total = if seconds.is_finite() { seconds.max(0.) as u64 } else { 0 };
    let (hours, minutes, seconds) = (total / 3600, total / 60 % 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// The largest size with the video's shape that fits `room`, never larger
/// than the video itself: the GPU scales up for free, mpv's CPU scaler does not.
pub fn fit(video: (u32, u32), room: (u32, u32)) -> (u32, u32) {
    let (vw, vh) = (u64::from(video.0), u64::from(video.1));
    let (rw, rh) = (u64::from(room.0), u64::from(room.1));
    if vw == 0 || vh == 0 || rw == 0 || rh == 0 {
        return (0, 0);
    }
    let (mut width, mut height) = if rw * vh <= rh * vw {
        (rw, (rw * vh / vw).max(1))
    } else {
        ((rh * vw / vh).max(1), rh)
    };
    if width > vw {
        (width, height) = (vw, vh);
    }
    (width as u32, height as u32)
}

fn cstring(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

unsafe fn text(raw: *const c_char) -> String {
    if raw.is_null() {
        return String::new();
    }
    CStr::from_ptr(raw).to_string_lossy().into_owned()
}

fn error_text(code: c_int) -> String {
    unsafe { text(mpv_error_string(code)) }
}

const PARAM_API_TYPE: c_int = 1;
const PARAM_SW_SIZE: c_int = 17;
const PARAM_SW_FORMAT: c_int = 18;
const PARAM_SW_STRIDE: c_int = 19;
const PARAM_SW_POINTER: c_int = 20;
const UPDATE_FRAME: u64 = 1;
const EVENT_SHUTDOWN: c_int = 1;
const EVENT_LOG_MESSAGE: c_int = 2;
const EVENT_START_FILE: c_int = 6;
const EVENT_END_FILE: c_int = 7;
const EVENT_FILE_LOADED: c_int = 8;
const EVENT_VIDEO_RECONFIG: c_int = 17;
const EVENT_PROPERTY_CHANGE: c_int = 22;
const END_ERROR: c_int = 4;
const ERROR_LOADING_FAILED: c_int = -13;
const ERROR_GENERIC: c_int = -20;

#[repr(C)]
struct RenderParam {
    kind: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct Event {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct Property {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct EndFile {
    reason: c_int,
    error: c_int,
}

#[repr(C)]
struct LogMessage {
    prefix: *const c_char,
    level: *const c_char,
    text: *const c_char,
}

#[repr(C)]
struct StreamInfo {
    cookie: *mut c_void,
    read: Option<extern "C" fn(*mut c_void, *mut c_char, u64) -> i64>,
    seek: Option<extern "C" fn(*mut c_void, i64) -> i64>,
    size: Option<extern "C" fn(*mut c_void) -> i64>,
    close: Option<extern "C" fn(*mut c_void)>,
    cancel: Option<extern "C" fn(*mut c_void)>,
}

#[link(name = "mpv")]
extern "C" {
    fn mpv_create() -> *mut c_void;
    fn mpv_initialize(mpv: *mut c_void) -> c_int;
    fn mpv_terminate_destroy(mpv: *mut c_void);
    fn mpv_set_option_string(mpv: *mut c_void, name: *const c_char, value: *const c_char) -> c_int;
    fn mpv_command(mpv: *mut c_void, args: *mut *const c_char) -> c_int;
    fn mpv_command_async(mpv: *mut c_void, reply: u64, args: *mut *const c_char) -> c_int;
    fn mpv_observe_property(mpv: *mut c_void, reply: u64, name: *const c_char, format: c_int) -> c_int;
    fn mpv_get_property(mpv: *mut c_void, name: *const c_char, format: c_int, data: *mut c_void) -> c_int;
    fn mpv_wait_event(mpv: *mut c_void, timeout: f64) -> *mut Event;
    fn mpv_wakeup(mpv: *mut c_void);
    fn mpv_error_string(code: c_int) -> *const c_char;
    fn mpv_request_log_messages(mpv: *mut c_void, level: *const c_char) -> c_int;
    fn mpv_render_context_create(ctx: *mut *mut c_void, mpv: *mut c_void, params: *mut RenderParam) -> c_int;
    fn mpv_render_context_set_update_callback(
        ctx: *mut c_void,
        callback: Option<extern "C" fn(*mut c_void)>,
        user: *mut c_void,
    );
    fn mpv_render_context_update(ctx: *mut c_void) -> u64;
    fn mpv_render_context_render(ctx: *mut c_void, params: *mut RenderParam) -> c_int;
    fn mpv_render_context_free(ctx: *mut c_void);
    fn mpv_stream_cb_add_ro(
        mpv: *mut c_void,
        protocol: *const c_char,
        user: *mut c_void,
        open: extern "C" fn(*mut c_void, *mut c_char, *mut StreamInfo) -> c_int,
    ) -> c_int;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_movies_by_extension() {
        assert!(is_video(Path::new("/films/Heat (1995).MKV")));
        assert!(is_video(Path::new("clip.mp4")));
        assert!(!is_video(Path::new("notes.txt")));
        assert!(!is_video(Path::new("mkv")));
    }

    #[test]
    fn clock_drops_the_hours_when_there_are_none() {
        assert_eq!(clock(0.), "0:00");
        assert_eq!(clock(125.9), "2:05");
        assert_eq!(clock(3723.), "1:02:03");
        assert_eq!(clock(f64::NAN), "0:00");
    }

    #[test]
    fn fit_keeps_the_shape_and_never_grows_the_video() {
        // Wide video in a tall room: the width decides.
        assert_eq!(fit((1920, 1080), (960, 1000)), (960, 540));
        // Wide room: the height decides.
        assert_eq!(fit((1920, 1080), (4000, 540)), (960, 540));
        // Room larger than the video: its own size.
        assert_eq!(fit((640, 360), (2560, 1440)), (640, 360));
        assert_eq!(fit((0, 0), (800, 600)), (0, 0));
        assert_eq!(fit((1920, 1080), (0, 600)), (0, 0));
    }

    /// Plays a second of a generated clip without a window. Needs ffmpeg
    /// to make the clip; skipped without it.
    #[test]
    fn plays_a_file_and_delivers_pictures() {
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("clip.mkv");
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=25:duration=2"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-shortest"])
            .args(["-pix_fmt", "yuv420p"])
            .arg(&clip)
            .status();
        if !made.is_ok_and(|status| status.success()) {
            eprintln!("skipped: ffmpeg did not make a clip");
            return;
        }
        let (player, rx) = Player::new(false).unwrap();
        player.command(&["set", "ao", "null"]);
        player.load(&Media::File(clip.clone()), None, false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut frames = 0;
        let mut state = player.state();
        while std::time::Instant::now() < deadline && !(frames >= 3 && state.time > 0.2) {
            if rx.try_recv().is_err() {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            }
            state = player.state();
            assert_eq!(state.error, None);
            if state.width > 0 {
                player.set_target(state.width, state.height);
            }
            if let Some(frame) = player.take_frame() {
                assert_eq!((frame.width, frame.height), (320, 180));
                assert_eq!(frame.data.len(), 320 * 180 * 4);
                assert!(frame.data.chunks_exact(4).all(|pixel| pixel[3] == 255));
                // The test pattern is not one flat color.
                assert!(frame.data.chunks_exact(4).any(|pixel| pixel[..3] != frame.data[..3]));
                frames += 1;
            }
        }
        assert!(frames >= 3, "got {frames} pictures");
        assert_eq!((state.width, state.height), (320, 180));
        assert!((state.duration - 2.).abs() < 0.3, "duration {}", state.duration);
        assert!(state.loaded);

        // The same clip through a ByteSource, as MEGA files are read.
        struct Bytes(std::io::Cursor<Vec<u8>>);
        impl ByteSource for Bytes {
            fn size(&self) -> u64 {
                self.0.get_ref().len() as u64
            }
            fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
                std::io::Read::read(&mut self.0, buf).map_err(|err| err.to_string())
            }
            fn seek(&mut self, pos: u64) -> Result<(), String> {
                self.0.set_position(pos);
                Ok(())
            }
            fn canceller(&self) -> Arc<dyn Fn() + Send + Sync> {
                Arc::new(|| {})
            }
        }
        let bytes = std::fs::read(&clip).unwrap();
        let media = Media::Source {
            key: "test/clip.mkv".into(),
            open: Arc::new(move || Ok(Box::new(Bytes(std::io::Cursor::new(bytes.clone()))) as Box<dyn ByteSource>)),
        };
        player.load(&media, None, false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut frames = 0;
        while std::time::Instant::now() < deadline && frames < 3 {
            if rx.try_recv().is_err() {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            }
            let state = player.state();
            assert_eq!(state.error, None);
            if state.width > 0 {
                player.set_target(state.width, state.height);
            }
            if player.take_frame().is_some() {
                frames += 1;
            }
        }
        assert!(frames >= 3, "got {frames} pictures from the source");

        // And encrypted, as a movie BeeFile sealed plays: mpv reads through
        // the decrypting layer and finds the same movie.
        let sealed_dir = dir.path().join("sealed");
        std::fs::create_dir_all(&sealed_dir).unwrap();
        let password = "a test password";
        let progress = crate::cloud::Progress::new("Encrypting", 1, 0);
        crate::crypt::encrypt_into(&[clip.clone()], &sealed_dir, password, false, &progress).unwrap();
        let sealed = sealed_dir.join("clip.mkv.age");
        let media = Media::Source {
            key: "test/clip.mkv.age".into(),
            open: Arc::new(move || {
                crate::crypt::open_source(Box::new(FileSource::open(&sealed)?), password)
            }),
        };
        player.load(&media, None, false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut frames = 0;
        let mut state = player.state();
        while std::time::Instant::now() < deadline && frames < 3 {
            if rx.try_recv().is_err() {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            }
            state = player.state();
            assert_eq!(state.error, None);
            if state.width > 0 {
                player.set_target(state.width, state.height);
            }
            if player.take_frame().is_some() {
                frames += 1;
            }
        }
        player.close(Position::Leave);
        wait_closed(std::time::Duration::from_secs(10));
        assert!(frames >= 3, "got {frames} pictures from the encrypted source");
        assert!((state.duration - 2.).abs() < 0.3, "duration {}", state.duration);
    }
}
