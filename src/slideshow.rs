//! A slideshow of the photos in a folder, local or on MEGA. It fills the
//! window like the movie player does.
//!
//! Photos are read one at a time and one ahead, turned upright, and scaled
//! to the screen, so only a few screens of pixels are held whatever the
//! folder's size. The next photo waits until it is ready.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    div, img, prelude::*, px, rgb, Animation, AnimationExt, Context, CursorStyle, EventEmitter,
    FocusHandle, ImageSource, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit,
    RenderImage, Window,
};

use crate::cloud::{self, Mega};
use crate::media;
use crate::player::Awake;
use crate::preview;
use crate::theme::Palette;

const KEYS: &str =
    "Space pause   ← → previous, next   ↑ ↓ slower, faster   s shuffle   Home first   f fullscreen   Esc close";
/// Seconds a photo stays.
const PACES: &[u64] = &[2, 3, 5, 8, 12, 20, 30, 60];
const PACE: usize = 2;
const FADE: Duration = Duration::from_millis(500);
/// The controls and the pointer hide after this long without the mouse.
const HIDE: Duration = Duration::from_secs(3);
/// Photos in a row that cannot be shown before it stops trying: MEGA must
/// not get a request for every photo of a folder when it says no.
const MAX_FAILURES: usize = 3;
const MEGA_LIMIT: u64 = 64 * 1024 * 1024;

pub enum SlideshowEvent {
    /// Close, with the photo last shown: the owner calls `release`.
    Close(Option<PathBuf>),
}

impl EventEmitter<SlideshowEvent> for Slideshow {}

/// Photos the slideshow can show.
pub fn is_photo(path: &Path) -> bool {
    preview::is_heif(path)
        || (preview::is_image(path)
            && !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("svg") || ext.eq_ignore_ascii_case("ico")))
}

/// The order of the show and the place in it.
struct Deck {
    sorted: Vec<PathBuf>,
    order: Vec<PathBuf>,
    at: usize,
    shuffled: bool,
}

impl Deck {
    fn new(photos: Vec<PathBuf>, start: Option<&Path>) -> Self {
        let at = start.and_then(|path| photos.iter().position(|have| have == path)).unwrap_or(0);
        Self { sorted: photos.clone(), order: photos, at, shuffled: false }
    }

    /// The photo `by` places on, around the ends.
    fn peek(&self, by: isize) -> &PathBuf {
        &self.order[(self.at as isize + by).rem_euclid(self.order.len() as isize) as usize]
    }

    fn step(&mut self, by: isize) {
        self.at = (self.at as isize + by).rem_euclid(self.order.len() as isize) as usize;
    }

    /// Mix the order, or put it back. The photo on show stays.
    fn shuffle(&mut self, mut seed: u64) {
        let current = self.order[self.at].clone();
        self.order = self.sorted.clone();
        self.shuffled = !self.shuffled;
        let place = self.order.iter().position(|path| *path == current).unwrap_or(0);
        self.at = place;
        if self.shuffled {
            self.order.swap(0, place);
            self.at = 0;
            for i in (2..self.order.len()).rev() {
                // splitmix64
                seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
                let mut z = seed;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^= z >> 31;
                self.order.swap(i, 1 + (z % i as u64) as usize);
            }
        }
    }
}

type Loaded = Result<Arc<RenderImage>, String>;

pub struct Slideshow {
    mega: Arc<Mega>,
    palette: Palette,
    deck: Deck,
    /// Where it goes next: 1, or -1 after going back.
    direction: isize,
    playing: bool,
    pace: usize,
    /// Longest side to scale to: the screen's, in its own pixels.
    max: u32,
    shown: Option<(PathBuf, Arc<RenderImage>)>,
    /// The one before, while it fades out.
    before: Option<Arc<RenderImage>>,
    /// Goes up with each photo shown, so each gets its own fade.
    count: usize,
    shown_at: Instant,
    /// Read, not shown yet: the photo wanted, and the one after it.
    ready: Vec<(PathBuf, Loaded)>,
    loading: bool,
    failures: usize,
    error: Option<String>,
    /// Pictures to free from the GPU at the next render.
    stale: Vec<Arc<RenderImage>>,
    focus: FocusHandle,
    last_move: Instant,
    hidden: bool,
    awake: Option<Awake>,
    /// It made the window fullscreen, and undoes that.
    made_fullscreen: bool,
}

impl Slideshow {
    /// `photos` must not be empty.
    pub fn new(
        photos: Vec<PathBuf>,
        start: Option<&Path>,
        mega: Arc<Mega>,
        palette: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let max = window
            .display(cx)
            .map(|display| display.bounds().size)
            .map(|size| f32::from(size.width.max(size.height)) * window.scale_factor())
            .map_or(2560, |side| (side as u32).clamp(1280, 3840));
        let made_fullscreen = !window.is_fullscreen();
        if made_fullscreen {
            window.toggle_fullscreen();
        }
        let mut this = Self {
            mega,
            palette,
            deck: Deck::new(photos, start),
            direction: 1,
            playing: true,
            pace: PACE,
            max,
            shown: None,
            before: None,
            count: 0,
            shown_at: Instant::now(),
            ready: Vec::new(),
            loading: false,
            failures: 0,
            error: None,
            stale: Vec::new(),
            focus: cx.focus_handle(),
            last_move: Instant::now(),
            hidden: false,
            awake: Awake::hold("Showing photos"),
            made_fullscreen,
        };
        this.advance(cx);
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_millis(200)).await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        })
        .detach();
        this
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn set_palette(&mut self, palette: Palette) {
        self.palette = palette;
    }

    /// Free what the window holds. The view is of no use afterwards.
    pub fn release(&mut self, window: &mut Window) {
        let shown = self.shown.take().map(|(_, image)| image);
        for image in self.stale.drain(..).chain(self.before.take()).chain(shown) {
            let _ = window.drop_image(image);
        }
        self.playing = false;
        self.ready.clear();
        self.awake = None;
        if self.made_fullscreen && window.is_fullscreen() {
            window.toggle_fullscreen();
        }
    }

    fn on_wanted(&self) -> bool {
        self.shown.as_ref().is_some_and(|(path, _)| path == self.deck.peek(0))
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.before.is_some() && self.shown_at.elapsed() > FADE * 2 {
            self.stale.extend(self.before.take());
            cx.notify();
        }
        let hidden = self.playing && self.last_move.elapsed() > HIDE;
        if hidden != self.hidden {
            self.hidden = hidden;
            cx.notify();
        }
        let due = self.shown_at.elapsed() >= Duration::from_secs(PACES[self.pace]);
        if self.playing && self.deck.order.len() > 1 && self.on_wanted() && due {
            self.deck.step(1);
            self.direction = 1;
            self.advance(cx);
        }
    }

    /// Show the wanted photo when it is read, and read what is missing.
    fn advance(&mut self, cx: &mut Context<Self>) {
        while !self.on_wanted() {
            let wanted = self.deck.peek(0);
            let Some(ix) = self.ready.iter().position(|(path, _)| path == wanted) else { break };
            let (path, loaded) = self.ready.swap_remove(ix);
            match loaded {
                Ok(image) => {
                    self.stale.extend(self.before.take());
                    self.before = self.shown.replace((path, image)).map(|(_, image)| image);
                    self.shown_at = Instant::now();
                    self.count += 1;
                    self.failures = 0;
                    self.error = None;
                }
                Err(err) => {
                    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    self.error = Some(format!("{name}: {err}"));
                    self.failures += 1;
                    if self.failures >= MAX_FAILURES.min(self.deck.order.len()) {
                        // An arrow key tries again.
                        self.set_playing(false);
                        cx.notify();
                        return;
                    }
                    self.deck.step(self.direction);
                }
            }
            cx.notify();
        }
        let wanted = self.deck.peek(0).clone();
        let next = self.deck.peek(self.direction).clone();
        self.ready.retain(|(path, _)| *path == wanted || *path == next);
        if self.loading {
            return;
        }
        let missing = if !self.on_wanted() {
            wanted
        } else if next != wanted && self.playing && !self.ready.iter().any(|(path, _)| *path == next) {
            next
        } else {
            return;
        };
        self.loading = true;
        let (mega, max) = (Arc::clone(&self.mega), self.max);
        cx.spawn(async move |this, cx| {
            let path = missing.clone();
            let loaded = cx.background_executor().spawn(async move { load(&mega, &path, max) }).await;
            this.update(cx, |this, cx| {
                this.loading = false;
                this.ready.push((missing, loaded));
                this.advance(cx);
            })
            .ok();
        })
        .detach();
    }

    fn go(&mut self, by: isize, cx: &mut Context<Self>) {
        self.failures = 0;
        self.direction = by;
        self.deck.step(by);
        self.advance(cx);
    }

    fn set_playing(&mut self, playing: bool) {
        self.playing = playing;
        self.shown_at = Instant::now();
        self.awake = if playing { self.awake.take().or_else(|| Awake::hold("Showing photos")) } else { None };
    }

    fn toggle(&mut self, cx: &mut Context<Self>) {
        self.set_playing(!self.playing);
        self.failures = 0;
        self.advance(cx);
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = &event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform {
            return;
        }
        match event.keystroke.key.as_str() {
            "space" | "p" => self.toggle(cx),
            "left" | "h" | "k" | "pageup" => self.go(-1, cx),
            "right" | "l" | "j" | "pagedown" => self.go(1, cx),
            "up" => self.pace = (self.pace + 1).min(PACES.len() - 1),
            "down" => self.pace = self.pace.saturating_sub(1),
            "s" => {
                let seed = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |age| age.as_nanos() as u64);
                self.deck.shuffle(seed);
                self.advance(cx);
            }
            "home" | "0" => {
                self.deck.at = 0;
                self.go(0, cx);
                self.direction = 1;
            }
            "f" | "enter" => {
                window.toggle_fullscreen();
                self.made_fullscreen = !self.made_fullscreen;
            }
            "escape" | "q" | "backspace" => {
                cx.emit(SlideshowEvent::Close(self.shown.as_ref().map(|(path, _)| path.clone())))
            }
            _ => return,
        }
        self.last_move = Instant::now();
        self.hidden = false;
        cx.stop_propagation();
        cx.notify();
    }

    fn controls(&self) -> impl IntoElement {
        let c = self.palette;
        let state = if !self.playing {
            "Paused"
        } else if self.on_wanted() {
            "Playing"
        } else {
            "Loading"
        };
        let name = self.deck.peek(0).file_name().unwrap_or_default().to_string_lossy().into_owned();
        let pace = format!(
            "{} s{}",
            PACES[self.pace],
            if self.deck.shuffled { "  ·  Shuffled" } else { "" }
        );
        let line = |color: u32| div().flex_shrink_0().text_color(rgb(color));
        div()
            .absolute()
            .bottom_0()
            .left_0()
            .w_full()
            .px(px(14.))
            .py(px(8.))
            .bg(rgb(c.panel))
            .border_t_1()
            .border_color(rgb(c.line))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .whitespace_nowrap()
                    .child(line(c.accent).child(state))
                    .child(line(c.text).child(format!("{} / {}", self.deck.at + 1, self.deck.order.len())))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(rgb(if self.error.is_some() { c.danger } else { c.muted }))
                            .child(self.error.clone().unwrap_or(name)),
                    )
                    .child(line(c.muted).child(pace)),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(c.dim))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(KEYS),
            )
    }
}

impl Render for Slideshow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.stale.drain(..) {
            let _ = window.drop_image(image);
        }
        let layer = |image: Arc<RenderImage>| {
            div().absolute().top_0().left_0().size_full().child(
                // Absolute: in the flow, its own shape would set its height
                // and a tall photo would be cut off.
                img(ImageSource::Render(image)).absolute().size_full().object_fit(ObjectFit::Contain),
            )
        };
        let count = self.count;
        let mut root = div()
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(rgb(0x000000))
            .text_color(rgb(self.palette.text))
            .key_context("Slideshow")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    this.last_move = Instant::now();
                    this.toggle(cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, _: &MouseMoveEvent, _, cx| {
                this.last_move = Instant::now();
                if std::mem::take(&mut this.hidden) {
                    cx.notify();
                }
            }))
            .when(self.hidden, |el| el.cursor(CursorStyle::None));
        // The two cross-fade. The old one fades too: it may be the larger.
        if let Some(before) = self.before.clone() {
            root = root.child(layer(before).with_animation(
                ("before", count),
                Animation::new(FADE),
                |el, t| el.opacity(1. - t),
            ));
        }
        match &self.shown {
            Some((_, image)) => {
                root = root.child(layer(image.clone()).with_animation(
                    ("photo", count),
                    Animation::new(FADE),
                    |el, t| el.opacity(t),
                ));
            }
            None => {
                root = root.child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(rgb(self.palette.muted))
                        .child(if self.playing { "Opening…" } else { "No photo to show" }),
                );
            }
        }
        if !self.hidden {
            root = root.child(self.controls());
        }
        root
    }
}

/// Read a photo for the screen. One on MEGA is downloaded to the same cache
/// the preview pane uses. Blocking.
fn load(mega: &Mega, path: &Path, max: u32) -> Loaded {
    let local = if cloud::is_remote(path) {
        let item = mega.stat(path).ok_or("not on MEGA any more")?;
        if item.size > MEGA_LIMIT {
            return Err("too large to show from MEGA".into());
        }
        let local = cloud::cache_path(path);
        if std::fs::metadata(&local).map(|meta| meta.len()).ok() != Some(item.size) {
            mega.download_quietly(path, &local)?;
        }
        local
    } else {
        path.to_path_buf()
    };
    let mut pixels = media::picture(&local, max)?.into_rgba8();
    // GPUI wants BGRA.
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new([image::Frame::new(pixels)])))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deck(count: usize, start: usize) -> Deck {
        let photos: Vec<PathBuf> = (0..count).map(|n| PathBuf::from(format!("{n}.jpg"))).collect();
        let start = photos[start].clone();
        Deck::new(photos, Some(&start))
    }

    #[test]
    fn goes_around_both_ends() {
        let mut deck = deck(3, 2);
        assert_eq!(deck.peek(1), Path::new("0.jpg"));
        deck.step(1);
        assert_eq!(deck.peek(0), Path::new("0.jpg"));
        deck.step(-1);
        assert_eq!(deck.peek(0), Path::new("2.jpg"));
        let one = Deck::new(vec!["a.jpg".into()], Some(Path::new("gone.jpg")));
        assert_eq!(one.peek(1), one.peek(0));
    }

    #[test]
    fn shuffle_keeps_every_photo_and_the_one_on_show() {
        for (count, start) in [(1, 0), (2, 1), (50, 17)] {
            let mut deck = deck(count, start);
            let on_show = deck.peek(0).clone();
            deck.shuffle(42);
            assert_eq!(*deck.peek(0), on_show);
            let mut all = deck.order.clone();
            all.sort();
            let mut sorted = deck.sorted.clone();
            sorted.sort();
            assert_eq!(all, sorted);
            if count == 50 {
                assert_ne!(deck.order, deck.sorted);
            }
            deck.shuffle(43);
            assert_eq!((deck.at, deck.order == deck.sorted), (start, true));
        }
    }

    #[test]
    fn knows_its_photos() {
        for (name, yes) in [("a.JPG", true), ("a.heic", true), ("a.svg", false), ("a.mov", false), ("a", false)] {
            assert_eq!(is_photo(Path::new(name)), yes, "{name}");
        }
    }
}
