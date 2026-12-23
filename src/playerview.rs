//! The movie player as a GPUI view: the picture, a seek bar and the keys.
//!
//! One view is used in two places. In the preview pane it is small, shows a
//! still from the movie and plays on request. As the player proper it fills
//! the window and takes the keyboard.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    canvas, div, img, prelude::*, px, rgb, rgba, Bounds, Context, EventEmitter, FocusHandle,
    ImageSource, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit, Pixels,
    RenderImage, ScrollWheelEvent, Size, Window,
};

use crate::player::{self, Awake, Media, Player, Position, State};
use crate::theme::Palette;

/// Keys of the player, for the help line under the picture.
pub const KEYS: &str =
    "Space pause   ← → 5 s   Shift 1 min   ↑ ↓ volume   m mute   s subtitles   a audio   f fullscreen   Esc close";

pub enum PlayerEvent {
    /// Esc or q: the owner should call `release` and drop the view.
    Close,
}

impl EventEmitter<PlayerEvent> for PlayerView {}

pub struct PlayerView {
    player: Option<Player>,
    name: String,
    palette: Palette,
    /// Fills the window and has the keyboard. Otherwise it sits in the pane.
    full: bool,
    /// Paused on a still from further in. Play starts at the beginning.
    poster: bool,
    frame: Option<Arc<RenderImage>>,
    /// Pictures no longer shown, to free from the GPU at the next render.
    stale: Vec<Arc<RenderImage>>,
    state: State,
    focus: FocusHandle,
    /// Size of the picture area and place of the seek bar, as last painted.
    room: Rc<Cell<Size<Pixels>>>,
    bar: Rc<Cell<Bounds<Pixels>>>,
    last_move: Instant,
    last_click: Option<Instant>,
    awake: Option<Awake>,
    /// mpv could not start.
    failed: Option<String>,
}

impl PlayerView {
    /// `full` is the player proper: it starts playing, and continues a movie
    /// where it was left. Otherwise `poster` shows a still, paused.
    pub fn new(
        media: Media,
        name: String,
        palette: Palette,
        full: bool,
        poster: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            player: None,
            name,
            palette,
            full,
            poster,
            frame: None,
            stale: Vec::new(),
            state: State::default(),
            focus: cx.focus_handle(),
            room: Rc::new(Cell::new(Size::default())),
            bar: Rc::new(Cell::new(Bounds::default())),
            last_move: Instant::now(),
            last_click: None,
            awake: None,
            failed: None,
        };
        match Player::new(full) {
            Ok((player, changed)) => {
                player.load(&media, poster.then_some("10%"), poster);
                this.player = Some(player);
                cx.spawn(async move |this, cx| {
                    while changed.recv().await.is_ok() {
                        if this.update(cx, |this, cx| this.pump(cx)).is_err() {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(err) => this.failed = Some(err),
        }
        this
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn set_palette(&mut self, palette: Palette) {
        self.palette = palette;
    }

    /// Playing in the pane, not resting on its still.
    pub fn started(&self) -> bool {
        !self.poster && self.player.is_some()
    }

    /// Move a view that plays in the pane to the whole window.
    pub fn make_full(&mut self, cx: &mut Context<Self>) {
        self.full = true;
        self.last_move = Instant::now();
        if self.state.paused {
            self.toggle_pause();
        }
        cx.notify();
    }

    /// Size, length and codecs, for the pane's header.
    pub fn facts(&self) -> Vec<String> {
        let state = &self.state;
        let mut facts = Vec::new();
        if state.width > 0 {
            facts.push(format!("{}×{}", state.width, state.height));
        }
        if state.duration > 0. {
            facts.push(player::clock(state.duration));
        }
        let codecs: Vec<&str> = [state.video_format.as_str(), state.audio_format.as_str()]
            .into_iter()
            .filter(|name| !name.is_empty())
            .collect();
        if !codecs.is_empty() {
            facts.push(codecs.join(" + "));
        }
        facts
    }

    /// Stop playing and free what the window holds for this view. The view
    /// is of no use afterwards.
    pub fn release(&mut self, window: &mut Window) {
        if let Some(player) = self.player.take() {
            let state = &self.state;
            let position = if !self.full || !state.loaded {
                Position::Leave
            } else if state.ended || state.time < 30. || state.time > state.duration - 30. {
                // Too close to either end to be worth coming back to.
                Position::Forget
            } else {
                Position::Save
            };
            player.close(position);
        }
        for image in self.stale.drain(..).chain(self.frame.take()) {
            let _ = window.drop_image(image);
        }
        self.awake = None;
        if self.full && window.is_fullscreen() {
            window.toggle_fullscreen();
        }
    }

    fn pump(&mut self, cx: &mut Context<Self>) {
        let Some(player) = &self.player else {
            return;
        };
        self.state = player.state();
        if let Some(frame) = player.take_frame() {
            let pixels = image::RgbaImage::from_raw(frame.width, frame.height, frame.data);
            if let Some(pixels) = pixels {
                let image = Arc::new(RenderImage::new([image::Frame::new(pixels)]));
                self.stale.extend(self.frame.replace(image));
            }
        }
        let playing = self.state.loaded && !self.state.paused && !self.state.ended;
        if self.full && playing {
            if self.awake.is_none() {
                self.awake = Awake::hold("Playing a movie");
            }
        } else {
            self.awake = None;
        }
        cx.notify();
    }

    fn command(&self, args: &[&str]) {
        if let Some(player) = &self.player {
            player.command(args);
        }
    }

    pub fn toggle_pause(&mut self) {
        if std::mem::take(&mut self.poster) || self.state.ended {
            self.command(&["seek", "0", "absolute"]);
            self.command(&["set", "pause", "no"]);
        } else {
            self.command(&["cycle", "pause"]);
        }
    }

    fn seek_by(&mut self, seconds: i32) {
        self.poster = false;
        self.command(&["seek", &seconds.to_string(), "relative"]);
    }

    /// Seek to where `x` falls on the seek bar.
    fn seek_to(&mut self, x: Pixels, dragging: bool) {
        let bar = self.bar.get();
        if bar.size.width <= px(0.) {
            return;
        }
        let part = ((x - bar.origin.x) / bar.size.width).clamp(0., 1.);
        self.poster = false;
        // Exact seeks are too slow to follow a drag.
        let how = if dragging { "absolute-percent+keyframes" } else { "absolute-percent" };
        self.command(&["seek", &format!("{:.3}", part * 100.), how]);
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = &event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform {
            return;
        }
        let step = if modifiers.shift { 60 } else { 5 };
        match event.keystroke.key.as_str() {
            "space" | "k" | "p" => self.toggle_pause(),
            "left" | "h" => self.seek_by(-step),
            "right" | "l" => self.seek_by(step),
            "up" => self.command(&["add", "volume", "5"]),
            "down" => self.command(&["add", "volume", "-5"]),
            "m" => self.command(&["cycle", "mute"]),
            "s" => self.command(&["cycle", "sub"]),
            "a" => self.command(&["cycle", "audio"]),
            "f" | "enter" => window.toggle_fullscreen(),
            "home" | "0" => {
                self.poster = false;
                self.command(&["seek", "0", "absolute"]);
            }
            "." => self.command(&["frame-step"]),
            "," => self.command(&["frame-back-step"]),
            "escape" if window.is_fullscreen() => window.toggle_fullscreen(),
            "escape" | "q" | "backspace" => cx.emit(PlayerEvent::Close),
            _ => return,
        }
        self.last_move = Instant::now();
        cx.stop_propagation();
        cx.notify();
    }

    fn on_click(&mut self, _: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let double = self
            .last_click
            .replace(Instant::now())
            .is_some_and(|at| at.elapsed() < Duration::from_millis(350));
        if double && self.full {
            // The first click paused; this one undoes that.
            window.toggle_fullscreen();
            self.last_click = None;
        }
        self.toggle_pause();
        cx.notify();
    }

    /// One word for what is going on, for the control row.
    fn status(&self) -> &'static str {
        let state = &self.state;
        if !state.loaded {
            "Opening"
        } else if state.ended {
            "Ended"
        } else if state.buffering || state.seeking {
            "Loading"
        } else if state.paused {
            "Paused"
        } else {
            "Playing"
        }
    }

    fn seek_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        let state = &self.state;
        let part = |seconds: f64| {
            if state.duration > 0. {
                (seconds / state.duration).clamp(0., 1.) as f32
            } else {
                0.
            }
        };
        let bar = self.bar.clone();
        div()
            .id("seek")
            .relative()
            .h(px(16.))
            .w_full()
            .flex()
            .items_center()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.seek_to(event.position.x, false);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    this.seek_to(event.position.x, true);
                    cx.notify();
                }
            }))
            .child(
                canvas(move |bounds, _, _| bar.set(bounds), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(
                div()
                    .relative()
                    .h(px(4.))
                    .w_full()
                    .rounded(px(2.))
                    .bg(rgb(c.line))
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .h_full()
                            .w(gpui::relative(part(state.time + state.cached)))
                            .bg(rgb(c.dim)),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .h_full()
                            .w(gpui::relative(part(state.time)))
                            .bg(rgb(c.accent)),
                    ),
            )
    }

    fn times(&self) -> String {
        format!(
            "{} / {}",
            player::clock(self.state.time),
            player::clock(self.state.duration)
        )
    }

    fn controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        let state = &self.state;
        let track = |id: &str, lang: &str| match (id, lang) {
            ("no" | "", _) => "off".to_string(),
            (id, "") => id.to_string(),
            (_, lang) => lang.to_string(),
        };
        let mut right = vec![if state.muted {
            "Muted".to_string()
        } else {
            format!("Volume {:.0}%", state.volume)
        }];
        right.push(format!("Subtitles {}", track(&state.sub_id, &state.sub_lang)));
        if !state.audio_lang.is_empty() {
            right.push(format!("Audio {}", state.audio_lang));
        }
        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(14.))
            .pt(px(6.))
            .pb(px(8.))
            .bg(rgb(c.panel))
            .border_t_1()
            .border_color(rgb(c.line))
            .child(self.seek_bar(cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .whitespace_nowrap()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(c.accent))
                            .child(self.status()),
                    )
                    .child(div().flex_shrink_0().child(self.times()))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_color(rgb(c.muted))
                            .child(self.name.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(12.))
                            .text_color(rgb(c.muted))
                            .child(right.join("  ·  ")),
                    ),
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

    /// The pane's one line under the picture.
    fn pane_controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let c = self.palette;
        let hint = if self.poster {
            "Shift-P or click plays here. Enter opens the player.".to_string()
        } else {
            format!("{}  ·  {}  ·  Shift-P pauses, Enter opens the player", self.status(), self.times())
        };
        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .px(px(14.))
            .py(px(6.))
            .when(!self.poster, |el| el.child(self.seek_bar(cx)))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(c.dim))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(hint),
            )
    }
}

impl Render for PlayerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.stale.drain(..) {
            let _ = window.drop_image(image);
        }
        let c = self.palette;
        let state = &self.state;
        // Ask mpv for pictures the size they are shown at.
        if let Some(player) = &self.player {
            let scale = window.scale_factor();
            let room = self.room.get();
            let (width, height) = player::fit(
                (state.width, state.height),
                (
                    (f32::from(room.width) * scale) as u32,
                    (f32::from(room.height) * scale) as u32,
                ),
            );
            if width > 0 {
                player.set_target(width, height);
            }
        }
        let error = self.failed.clone().or_else(|| state.error.clone());
        let message = match &error {
            Some(err) => Some(err.clone()),
            None if self.frame.is_none() => Some("Opening…".to_string()),
            None if state.buffering => Some("Loading…".to_string()),
            None => None,
        };
        let room = self.room.clone();
        let id = cx.entity_id();
        let picture = div()
            .relative()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_hidden()
            .bg(rgb(if self.full { 0x000000 } else { c.bg }))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_click))
            .child(
                canvas(
                    move |bounds, window, _| {
                        if room.get() != bounds.size {
                            room.set(bounds.size);
                            // The picture size follows the room: render again.
                            window.on_next_frame(move |_, cx| cx.notify(id));
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .when_some(self.frame.clone(), |el, frame| {
                el.child(
                    img(ImageSource::Render(frame))
                        .absolute()
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
            })
            .when_some(message, |el, message| {
                el.child(
                    div()
                        .absolute()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .px(px(12.))
                                .py(px(6.))
                                .rounded(px(6.))
                                .bg(rgba(0x000000aa))
                                .text_color(rgb(if error.is_some() { c.danger } else { c.text }))
                                .child(message),
                        ),
                )
            });

        let playing = state.loaded && !state.paused && !state.ended;
        let hide_controls = self.full
            && window.is_fullscreen()
            && playing
            && self.last_move.elapsed() > Duration::from_secs(3);
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .text_color(rgb(c.text))
            .child(picture);
        if self.full {
            root = root
                .key_context("Player")
                .track_focus(&self.focus)
                .on_key_down(cx.listener(Self::on_key))
                .on_mouse_move(cx.listener(|this, _: &MouseMoveEvent, _, cx| {
                    let hidden = this.last_move.elapsed() > Duration::from_secs(3);
                    this.last_move = Instant::now();
                    if hidden {
                        cx.notify();
                    }
                }))
                .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, _, cx| {
                    let up = event.delta.pixel_delta(px(20.)).y > px(0.);
                    this.command(&["add", "volume", if up { "5" } else { "-5" }]);
                    cx.notify();
                }));
            if !hide_controls {
                root = root.child(self.controls(cx));
            }
        } else {
            root = root.child(self.pane_controls(cx));
        }
        root
    }
}
