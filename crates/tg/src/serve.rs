//! `tg serve`: headless JSONL view server for host applications (like the Claude Code plugin)
//! that own the terminal and place rendered frames themselves.
//!
//! Reads JSONL requests on stdin, writes JSONL events on stdout, and delivers frames via POSIX
//! shared memory (`shm`) or inline base64 PNGs (`png`). Each web/chart/SVG view runs in its own
//! Ladybird host (with one pre-warmed spare kept ready), while raster images are decoded on a
//! worker thread. Settled views also save PNG posters to the cache directory for redraws and
//! resumed sessions.
//!
//! # Requests
//!
//! Every request has an `op`, and all except `theme` and `frames` target a `view` ID:
//!
//! | `op` | Fields | Description |
//! |---|---|---|
//! | `open` | `spec`, `cols`, `rows`, `activity`? | Opens `spec` in `cols` × `rows` cells (max bounds for images/SVG) |
//! | `resize` | `cols`, `rows` | Updates the view's cell dimensions |
//! | `activity` | `activity` | `focused`, `visible`, `background`, or `hidden` |
//! | `credit` | | Grants credit for one more frame |
//! | `ack` | `frame`, `shown`, `credit`? | Acknowledges a frame (unlinks shm if `!shown`) and optionally grants credit |
//! | `refresh` | | Re-sends the latest frame |
//! | `pointer` | `kind`, `x`, `y`, `button`?, modifiers | `move`, `press`, `release`, `leave` in view cell coordinates |
//! | `wheel` | `x`, `y`, `dx`, `dy`, modifiers | Scroll wheel event in cell units |
//! | `key` | `key`, modifiers | Named key (`return`, `left`, `f5`, …) or typed text |
//! | `text` | `text` | Pasted text |
//! | `focus` | `focused` | Keyboard focus change |
//! | `navigate`, `history`, `reload`, `stop`, `zoom` | `url`, `delta`, —, —, `level` | Page navigation and zoom |
//! | `update` | `update` | Live chart JSON update (replayed on re-render) |
//! | `dialog`, `menu` | `accept`, `text`?; `item` | Responds to a page dialog or select menu |
//! | `snapshot` | `request`, `width`? | Requests a base64 PNG snapshot |
//! | `freeze` | | Stops rendering and retains the latest poster |
//! | `close` | | Closes the view and cleans up its posters |
//! | `theme` | `scheme`?, `background`?, `motion`? | Overrides theme colors and chart animation preference |
//! | `frames` | `as`, `limit`? | Switches frame transport between `shm` and size-limited inline `png` |
//!
//! `spec` contains exactly one of `chart` (option object or JS string, plus optional `feed`
//! file path), `url`, `html`, `svg`, or `image` (SVG files are routed to `svg`). `url` and `html`
//! also accept `zoom`. Modifiers are `shift`, `alt`/`meta`, and `ctrl`.
//!
//! # Events
//!
//! Emits `hello` and `theme` on startup, `ladybird` once host availability is known, and per-view
//! `layout`, `frame`, `poster`, `loaded`, `drawn`, `rendered`, `settled`, `page`, `hover`,
//! `console`, `dialog`, `menu`, `selection`, `clipboard`, `notice`, `snapshot`, `error` (with
//! `fatal` and optional `cause`: `content`, `load`, `decode`, `renderer`, `ladybird`), `frozen`,
//! and `closed`.

mod colors;
mod feed;
mod input;
mod output;
mod protocol;
mod svg;
mod view;

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

use tgk::json::Json;
use tgk::kernel::DisplayP3;
use tgk::ladybird::{DecodedImage, ImageDecoder, LadybirdRenderer};
use tgk::shared::SharedNames;
use tgk::{
    CellSize, ColorScheme, Command, ConsoleLevel, Dialog, DialogAnswer, DialogKind, EventSink,
    GridSize, InputEvent, MenuItem, PixelSize, Renderer, RendererEvent, Viewport,
};

use self::colors::{Asked, Colors, TerminalColors};
use self::feed::Feed;
use self::output::{Output, PosterJob};
use self::protocol::{Activity, Frames, PROTOCOL, Request, Spec, ViewOp, event};
use self::view::{
    Content, PictureLayout, Playback, Unsettled, View, chart_message, lay_out, picture_layout,
    theme_script,
};
use crate::cli::{GlobalOptions, Serve};
use crate::{Error, ladybird};

// Fallback Retina-like cell size when the controlling terminal doesn't report pixel dimensions.
const FALLBACK_CELL: CellSize = CellSize::new(16, 34);
const SNAPSHOT_WAIT: Duration = Duration::from_secs(5);
const APPEARANCE_CHECK: Duration = Duration::from_secs(3);
const POSTER_LIFETIME: Duration = Duration::from_hours(30 * 24);

enum Message {
    Request(Result<Request, String>),
    InputClosed,
    Renderer(u64, RendererEvent),
    Warm(u64, Result<Box<LadybirdRenderer>, String>),
    Decoded(String, u64, Result<Decoded, String>),
    Poster(String, u64, u64, GridSize, Result<PathBuf, String>),
    Feed(String, u64, Json),
    Appearance(Option<ColorScheme>, Option<TerminalColors>),
}

enum Decoded {
    Picture(DecodedImage),
    Svg(String),
}

fn draw_chart(view: &mut View, colors: &Colors, motion: bool) {
    let (Spec::Chart { chart, .. }, Content::Ladybird { page, posted, .. }) =
        (&view.spec, &mut view.content)
    else {
        return;
    };
    // Post the chart on every load: a load event from the previous page can arrive after the next
    // load was requested.
    *posted = true;
    // The page that was to say when it shows an update is gone.
    if let Some(Unsettled::Update(_, at)) = view.unsettled {
        view.unsettled = Some(Unsettled::Change(at));
    }
    let _ = page.post_message(&chart_message(chart, colors, motion));
    for update in view.history.iter() {
        let _ = page.post_message(&Json::object([("update", update.clone())]));
    }
}

pub(crate) fn run(serve: &Serve, global: &GlobalOptions) -> Result<(), Error> {
    let cache = match &serve.cache {
        Some(cache) => cache.clone(),
        None => tgk::UserDirectory::Cache.path().map_or_else(
            || std::env::temp_dir().join("tgk-posters"),
            |directory| directory.join("posters"),
        ),
    };
    std::fs::create_dir_all(&cache).map_err(|source| Error::Input {
        what: cache.display().to_string(),
        source,
    })?;
    // Canonicalize so poster paths sent to the terminal are always absolute.
    let cache = cache.canonicalize().unwrap_or(cache);
    remove_old_posters(&cache);
    let (sender, receiver) = mpsc::channel();
    read_requests(sender.clone());
    let mut server = Server::new(global, cache, sender);
    server.run(&receiver);
    Ok(())
}

fn read_requests(sender: Sender<Message>) {
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            if sender
                .send(Message::Request(protocol::parse(&line)))
                .is_err()
            {
                return;
            }
        }
        let _ = sender.send(Message::InputClosed);
    });
}

fn remove_old_posters(cache: &Path) {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        if output::poster_view(&entry.file_name().to_string_lossy()).is_none() {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| {
                now.duration_since(modified)
                    .is_ok_and(|age| age > POSTER_LIFETIME)
            });
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Availability {
    Unknown,
    There,
    Missing(String),
}

struct Server {
    out: BufWriter<io::Stdout>,
    sender: Sender<Message>,
    views: BTreeMap<String, View>,
    slots: BTreeMap<u64, String>,
    next_slot: u64,
    warm: Option<(u64, Box<LadybirdRenderer>)>,
    warming: bool,
    waiting: Option<String>,
    feeds: u64,
    ladybird: Availability,
    decoder: Sender<(String, u64, PathBuf)>,
    posters: Sender<(String, u64, PosterJob)>,
    opened: u64,
    global: GlobalOptions,
    cell: CellSize,
    ratio: f32,
    asked: Asked,
    colors: Colors,
    appearance: Option<ColorScheme>,
    terminal: Option<TerminalColors>,
    p3: Option<&'static DisplayP3>,
    motion: bool,
    frames: Frames,
    names: SharedNames,
    cache: PathBuf,
    done: bool,
}

impl Server {
    fn new(global: &GlobalOptions, cache: PathBuf, sender: Sender<Message>) -> Self {
        let cell = tgk::term::controlling_window_size()
            .ok()
            .and_then(|size| size.cell_size())
            .unwrap_or(FALLBACK_CELL);
        let asked = Asked {
            forced: crate::session::color_scheme(global.theme),
            ..Asked::default()
        };
        let appearance = colors::system_appearance();
        watch_appearance(sender.clone(), appearance);
        let terminal = colors::terminal_colors(appearance);
        let colors = colors::resolve(asked, appearance, terminal);
        let p3 = p3(global);
        let decoder = decoder(global, sender.clone());
        let posters = poster_writer(sender.clone(), p3);
        Self {
            out: BufWriter::new(io::stdout()),
            sender,
            views: BTreeMap::new(),
            slots: BTreeMap::new(),
            next_slot: 1,
            warm: None,
            warming: false,
            waiting: None,
            feeds: 0,
            ladybird: Availability::Unknown,
            decoder,
            posters,
            opened: 0,
            global: global.clone(),
            cell,
            ratio: ratio(global, cell),
            asked,
            colors,
            appearance,
            terminal,
            p3,
            motion: true,
            frames: Frames::default(),
            names: SharedNames::new(),
            cache,
            done: false,
        }
    }

    fn run(&mut self, receiver: &Receiver<Message>) {
        self.send(&event(
            "hello",
            [
                ("protocol", Json::from(PROTOCOL)),
                ("version", Json::from(env!("CARGO_PKG_VERSION"))),
                ("cell", self.cell_json()),
                ("ratio", Json::from(self.ratio)),
                ("p3", Json::Bool(self.p3.is_some())),
            ],
        ));
        self.send_theme();
        self.start_warm();
        while !self.done {
            let now = Instant::now();
            let message = match self.next_deadline(now) {
                Some(deadline) => receiver.recv_timeout(deadline.saturating_duration_since(now)),
                None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match message {
                Ok(Message::InputClosed) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(message) => self.handle(message),
                Err(RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            self.tick(now);
            self.pump(now);
        }
        self.shut_down();
    }

    fn send(&mut self, event: &Json) {
        let written = writeln!(self.out, "{event}").and_then(|()| self.out.flush());
        if written.is_err() {
            self.done = true;
        }
    }

    fn send_view<'a>(
        &mut self,
        name: &str,
        view: &str,
        fields: impl IntoIterator<Item = (&'a str, Json)>,
    ) {
        self.send(&event(
            name,
            std::iter::once(("view", Json::from(view))).chain(fields),
        ));
    }

    fn fail(&mut self, view: &str, cause: &str, message: &str) {
        self.send(&event(
            "error",
            [
                ("view", Json::from(view)),
                ("message", Json::from(message)),
                ("fatal", Json::Bool(true)),
                ("cause", Json::from(cause)),
            ],
        ));
    }

    fn error(&mut self, view: Option<&str>, message: &str) {
        self.send(&event(
            "error",
            [
                ("view", view.map_or(Json::Null, Json::from)),
                ("message", Json::from(message)),
                ("fatal", Json::Bool(false)),
            ],
        ));
    }

    fn cell_json(&self) -> Json {
        Json::object([
            ("width", self.cell.width_px),
            ("height", self.cell.height_px),
        ])
    }

    fn send_theme(&mut self) {
        let colors = self.colors;
        self.send(&event(
            "theme",
            [
                ("scheme", Json::from(colors.scheme.to_string())),
                ("background", Json::from(colors.background.to_string())),
                ("foreground", Json::from(colors.foreground.to_string())),
                ("source", Json::from(colors.source.name())),
            ],
        ));
    }

    fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let mut soonest: Option<Instant> = None;
        let mut consider = |at: Option<Instant>| {
            if let Some(at) = at {
                soonest = Some(soonest.map_or(at, |soonest| soonest.min(at)));
            }
        };
        for view in self.views.values() {
            if let Content::Picture(frames) = &view.content
                && view.activity != Activity::Hidden
            {
                consider(frames.next_at);
            }
            consider(view.output.poster_due());
            if let Some(&(.., at)) = view.snapshots.first() {
                consider(Some(at + SNAPSHOT_WAIT));
            }
            if !view.snapshots.is_empty() || view.unsettled.is_some() {
                let from = match view.unsettled {
                    Some(Unsettled::Change(at) | Unsettled::Update(_, at)) => {
                        Some(view.output.quiet_after(at))
                    }
                    _ => view.output.quiet_at(),
                };
                consider(from.filter(|&quiet| quiet > now));
            }
        }
        soonest.map(|at| at.max(now))
    }

    fn handle(&mut self, message: Message) {
        match message {
            Message::Request(Ok(request)) => self.request(request),
            Message::Request(Err(why)) => {
                self.error(None, &format!("invalid request: {why}"));
            }
            Message::InputClosed => self.done = true,
            Message::Renderer(slot, event) => {
                if let Some(view) = self.slots.get(&slot).cloned() {
                    self.renderer_event(&view, event);
                } else if matches!(event, RendererEvent::Error(_) | RendererEvent::Closed)
                    && let Some((_, mut spare)) = self.warm.take_if(|(warm, _)| *warm == slot)
                {
                    // Drop the dead spare; the next view starts its own process. Restarting spares
                    // automatically could loop forever.
                    std::thread::spawn(move || spare.stop());
                }
            }
            Message::Warm(slot, renderer) => self.warmed(slot, renderer),
            Message::Decoded(view, instance, image) => {
                if self.is_instance(&view, instance) {
                    self.decoded(&view, image);
                }
            }
            Message::Poster(view, instance, generation, cells, written) => {
                if self.is_instance(&view, instance) {
                    self.poster_written(&view, generation, cells, written);
                } else if !self.views.contains_key(&view)
                    && let Ok(path) = written
                {
                    // Clean up poster files that finished writing after their view closed.
                    let _ = std::fs::remove_file(path);
                }
            }
            Message::Feed(view, feed, update) => {
                if let Some(view) = self.views.get_mut(&view)
                    && view
                        .feed
                        .as_ref()
                        .is_some_and(|followed| followed.id == feed)
                {
                    view.update(update, None);
                }
            }
            Message::Appearance(appearance, terminal) => {
                self.appearance = appearance;
                self.terminal = terminal;
                self.recolor(false, false);
            }
        }
    }

    fn request(&mut self, request: Request) {
        match request {
            Request::Open {
                view,
                spec,
                cells,
                activity,
            } => self.open(view, spec, cells, activity),
            Request::Theme {
                scheme,
                background,
                motion,
            } => {
                self.asked.scheme = scheme;
                self.asked.background = background;
                let motion = motion.unwrap_or(true);
                let moved = motion != self.motion;
                self.motion = motion;
                self.recolor(true, moved);
            }
            Request::Frames(frames) => {
                if frames.limit() != self.frames.limit() {
                    for view in self.views.values_mut() {
                        view.output.limit_changed();
                    }
                }
                self.frames = frames;
            }
            Request::View { view, op } => self.view_request(&view, op),
        }
    }

    fn view_request(&mut self, id: &str, op: ViewOp) {
        let now = Instant::now();
        if !self.views.contains_key(id) {
            // Silently ignore late acks/credits/closes for recently closed views.
            if !matches!(op, ViewOp::Ack { .. } | ViewOp::Credit | ViewOp::Close) {
                self.error(Some(id), "unknown view");
            }
            return;
        }
        let (cell, ratio, colors) = (self.cell, self.ratio, self.colors);
        match op {
            ViewOp::Resize(cells) => self.resize(id, cells),
            ViewOp::Activity(activity) => {
                let view = self.view(id);
                let was_focused = view.activity == Activity::Focused;
                view.activity = activity;
                view.apply_viewport(ratio, &colors);
                if activity != Activity::Focused {
                    let size = view.output.size();
                    let mut events = view.input.release_all(size);
                    if was_focused {
                        events.push(view.input.leave(size));
                    }
                    renderer_input(view, events);
                }
            }
            ViewOp::Credit => self.view(id).output.grant(),
            ViewOp::Ack {
                frame,
                shown,
                credit,
            } => self.view(id).output.ack(frame, shown, credit),
            ViewOp::Refresh => self.view(id).output.refresh(),
            ViewOp::Pointer(pointer) => {
                let view = self.view(id);
                let size = view.output.size();
                let event = view.input.pointer(&pointer, size, cell, ratio, now);
                renderer_input(view, vec![event]);
            }
            ViewOp::Wheel(wheel) => {
                let view = self.view(id);
                let event = input::wheel(&wheel, view.output.size(), cell);
                renderer_input(view, vec![event]);
            }
            ViewOp::Key(key) => renderer_input(self.view(id), input::key(&key)),
            ViewOp::Text(text) => renderer_input(self.view(id), vec![InputEvent::Text(text)]),
            ViewOp::Focus(focused) => {
                renderer_input(self.view(id), vec![InputEvent::Focus(focused)]);
            }
            op @ (ViewOp::Navigate(_) | ViewOp::History(_) | ViewOp::Reload | ViewOp::Stop) => {
                let view = self.view(id);
                view.unsettled = Some(Unsettled::Change(now));
                if op == ViewOp::Reload {
                    view.expect_chart(now);
                }
                if let Some(page) = view.page() {
                    page_op(page, op);
                }
            }
            ViewOp::Zoom(level) => self.zoom(id, level),
            ViewOp::Update(update) => {
                let view = self.view(id);
                view.update(update, Some(now));
            }
            ViewOp::Dialog(answer) => {
                let answer = answer.map_or(DialogAnswer::Cancel, DialogAnswer::Accept);
                self.view(id).command(Command::CloseDialog(answer));
            }
            ViewOp::Menu(item) => self.view(id).command(Command::CloseMenu(item)),
            ViewOp::Snapshot { request, width } => {
                self.view(id).snapshots.push((request, width, now));
                self.answer_snapshots(id, now);
            }
            ViewOp::Freeze => self.freeze(id),
            ViewOp::Close => {
                if self.waiting.as_deref() == Some(id) {
                    self.waiting = None;
                }
                self.stop_renderer(id);
                if let Some(mut view) = self.views.remove(id) {
                    view.output.abandon();
                    view.output.remove_posters();
                }
                self.send_view("closed", id, []);
            }
        }
    }

    fn view(&mut self, id: &str) -> &mut View {
        self.views.get_mut(id).expect("view should exist")
    }

    fn is_instance(&self, id: &str, instance: u64) -> bool {
        self.views
            .get(id)
            .is_some_and(|view| view.instance == instance)
    }

    fn awaits_renderer(&self, id: &str) -> bool {
        self.views
            .get(id)
            .is_some_and(|view| !view.is_picture() && matches!(view.content, Content::Idle))
    }

    fn open(&mut self, id: String, spec: Spec, asked: GridSize, activity: Activity) {
        // Reopening with the same spec (e.g. unfreezing) preserves chart history and feed.
        let mut kept = None;
        if self.waiting.as_ref() == Some(&id) {
            self.waiting = None;
        }
        self.stop_renderer(&id);
        if let Some(mut old) = self.views.remove(&id) {
            old.output.abandon();
            if old.spec == spec {
                kept = Some((old.history, old.feed));
            }
        }
        let poster = self.cache.join(&id);
        let cells = if matches!(spec, Spec::Image { .. }) {
            GridSize::new(1, 1)
        } else {
            asked
        };
        let output = Output::new(cells, cells.to_pixels(self.cell), poster);
        self.opened += 1;
        let mut view = View::new(self.opened, spec, asked, activity, output);
        if let Spec::Image { path } = &view.spec {
            let _ = self.decoder.send((id.clone(), view.instance, path.clone()));
            self.views.insert(id, view);
            return;
        }
        if !matches!(self.ladybird, Availability::Missing(_)) {
            let (history, feed) = kept.unwrap_or_default();
            view.history = history;
            view.feed = feed.or_else(|| self.follow_feed(&id, &view.spec));
        }
        self.views.insert(id.clone(), view);
        self.render(&id);
    }

    fn render(&mut self, id: &str) {
        if let Availability::Missing(why) = &self.ladybird {
            let why = why.clone();
            self.fail(id, "ladybird", &why);
            return;
        }
        self.lay_out_view(id);
        if let Some((slot, renderer)) = self.warm.take() {
            self.attach(id, slot, renderer);
        } else if self.warming && self.waiting.is_none() {
            // Reuse the in-flight warm host instead of spawning another cold one.
            self.waiting = Some(id.to_owned());
        } else {
            self.start_renderer_for(id);
        }
    }

    fn start_renderer_for(&mut self, id: &str) {
        let slot = self.next_slot;
        self.next_slot += 1;
        let started = start_renderer(
            &self.global,
            slot,
            &self.sender,
            self.cell,
            self.ratio,
            &self.colors,
        );
        match started {
            Ok(renderer) => self.attach(id, slot, Box::new(renderer)),
            Err(why) => self.fail(id, "renderer", &why),
        }
    }

    fn zoom(&mut self, id: &str, level: f64) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        if matches!(view.spec, Spec::Svg { .. }) {
            return;
        }
        let Some(page) = view.page() else {
            return;
        };
        let _ = page.set_zoom(level);
        view.unsettled = Some(Unsettled::Change(Instant::now()));
        if view.page.zoom != Some(level) {
            view.page.zoom = Some(level);
            self.send_view("page", id, [("zoom", Json::from(level))]);
        }
    }

    fn follow_feed(&mut self, id: &str, spec: &Spec) -> Option<Feed> {
        let Spec::Chart {
            feed: Some(path), ..
        } = spec
        else {
            return None;
        };
        self.feeds += 1;
        let (feed, view, sender) = (self.feeds, id.to_owned(), self.sender.clone());
        Some(Feed::follow(feed, path.clone(), move |update| {
            sender
                .send(Message::Feed(view.clone(), feed, update))
                .is_ok()
        }))
    }

    fn attach(&mut self, id: &str, slot: u64, renderer: Box<LadybirdRenderer>) {
        let (ratio, colors) = (self.ratio, self.colors);
        self.stop_renderer(id);
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        let page = renderer.page();
        view.content = Content::Ladybird {
            slot,
            renderer,
            page: page.clone(),
            posted: false,
        };
        view.apply_viewport(ratio, &colors);
        let (loaded, zoom) = match &view.spec {
            Spec::Chart { .. } => (
                page.load_html(&crate::chart::page(Some(colors.background))),
                None,
            ),
            Spec::Page { url, zoom } => {
                let address = ladybird::address(url).unwrap_or_else(|| url.clone());
                (page.navigate(&address), Some(zoom.unwrap_or(1.0)))
            }
            Spec::Html { html, zoom } => (
                page.load_html(&view::themed_document(html, &colors)),
                Some(zoom.unwrap_or(1.0)),
            ),
            Spec::Svg { svg, size } => (page.load_html(&svg::document(svg, *size, &colors)), None),
            Spec::Image { .. } => (Ok(()), None),
        };
        self.slots.insert(slot, id.to_owned());
        if let Some(zoom) = zoom {
            self.zoom(id, zoom);
        }
        if let Err(error) = loaded {
            self.fail(id, "load", &error.to_string());
        }
        self.start_warm();
    }

    fn start_warm(&mut self) {
        if self.warm.is_some() || self.warming || matches!(self.ladybird, Availability::Missing(_))
        {
            return;
        }
        self.warming = true;
        let slot = self.next_slot;
        self.next_slot += 1;
        let global = self.global.clone();
        let sender = self.sender.clone();
        let (cell, ratio, colors) = (self.cell, self.ratio, self.colors);
        std::thread::spawn(move || {
            let renderer = start_renderer(&global, slot, &sender, cell, ratio, &colors);
            let _ = sender.send(Message::Warm(slot, renderer.map(Box::new)));
        });
    }

    fn warmed(&mut self, slot: u64, renderer: Result<Box<LadybirdRenderer>, String>) {
        self.warming = false;
        match renderer {
            Ok(renderer) => {
                if self.ladybird == Availability::Unknown {
                    self.ladybird = Availability::There;
                    self.send(&event("ladybird", [("ok", Json::Bool(true))]));
                }
                match self.waiting.take() {
                    Some(id) if self.awaits_renderer(&id) => self.attach(&id, slot, renderer),
                    _ => self.warm = Some((slot, renderer)),
                }
            }
            // Treat an initial warm-start failure as Ladybird being unavailable; subsequent
            // failures only retry for the waiting view.
            Err(why) if self.ladybird == Availability::Unknown => {
                self.send(&event(
                    "ladybird",
                    [
                        ("ok", Json::Bool(false)),
                        ("message", Json::from(why.clone())),
                    ],
                ));
                if let Some(id) = self.waiting.take() {
                    self.fail(&id, "ladybird", &why);
                }
                self.ladybird = Availability::Missing(why);
            }
            Err(_) => {
                if let Some(id) = self.waiting.take()
                    && self.awaits_renderer(&id)
                {
                    self.start_renderer_for(&id);
                }
            }
        }
    }

    fn stop_renderer(&mut self, id: &str) {
        if let Some(slot) = self.views.get_mut(id).and_then(View::stop_content) {
            self.slots.remove(&slot);
        }
    }

    fn resize(&mut self, id: &str, asked: GridSize) {
        self.view(id).asked = asked;
        if self.refresh_cell() {
            // Re-layout all other active views when terminal cell dimensions change.
            let others: Vec<String> = self
                .views
                .iter()
                .filter(|(other, view)| *other != id && !matches!(view.content, Content::Idle))
                .map(|(other, _)| other.clone())
                .collect();
            for other in others {
                self.lay_out_view(&other);
            }
        }
        self.lay_out_view(id);
    }

    fn lay_out_view(&mut self, id: &str) {
        let (cell, ratio, colors) = (self.cell, self.ratio, self.colors);
        let view = self.view(id);
        let layout = view.own_layout(cell, ratio);
        if view.is_picture() {
            if let Some(layout) = layout {
                if (layout.cells, layout.frame) != (view.output.cells(), view.output.size()) {
                    view.output.resize(layout.cells, layout.frame);
                    show_picture_frame(view, &layout, Instant::now());
                }
                self.send_layout(id);
            }
            return;
        }
        let cells = layout.map_or(view.asked, |layout| layout.cells);
        view.output.resize(cells, cells.to_pixels(cell));
        view.apply_viewport(ratio, &colors);
        self.send_layout(id);
    }

    fn refresh_cell(&mut self) -> bool {
        let Some(cell) = tgk::term::controlling_window_size()
            .ok()
            .and_then(|size| size.cell_size())
            .filter(|&cell| cell != self.cell)
        else {
            return false;
        };
        self.cell = cell;
        self.ratio = ratio(&self.global, cell);
        let json = self.cell_json();
        self.send(&event(
            "cell",
            [("cell", json), ("ratio", Json::from(self.ratio))],
        ));
        true
    }

    fn send_layout(&mut self, id: &str) {
        let (cell, ratio) = (self.cell, self.ratio);
        let Some(view) = self.views.get(id) else {
            return;
        };
        let cells = view.output.cells();
        let size = cells.to_pixels(cell);
        let asked = Json::object([("cols", view.asked.cols), ("rows", view.asked.rows)]);
        let mut fields = vec![
            ("kind", Json::from(view.spec.kind())),
            ("cols", Json::from(cells.cols)),
            ("rows", Json::from(cells.rows)),
            ("width", Json::from(size.width)),
            ("height", Json::from(size.height)),
            ("asked", asked),
        ];
        if let Some(layout) = view.own_layout(cell, ratio)
            && let Some((natural, shown)) = view.own_sizes(&layout, ratio)
        {
            fields.push((
                "natural",
                Json::object([("width", natural.width), ("height", natural.height)]),
            ));
            fields.push((
                "shown",
                Json::object([("width", shown.width), ("height", shown.height)]),
            ));
            fields.push(("shrunk", Json::Bool(layout.shrunk)));
        }
        self.send_view("layout", id, fields);
    }

    fn decoded(&mut self, id: &str, decoded: Result<Decoded, String>) {
        let cell = self.cell;
        // Ignore decode results that arrive after the view was frozen.
        let Some(view) = self
            .views
            .get_mut(id)
            .filter(|view| !view.output.is_frozen())
        else {
            return;
        };
        let image = match decoded {
            Ok(Decoded::Picture(image)) => image,
            Ok(Decoded::Svg(markup)) => {
                view.spec = Spec::svg(markup);
                self.render(id);
                return;
            }
            Err(why) => {
                self.fail(id, "decode", &why);
                return;
            }
        };
        let natural = image.size();
        view.natural = Some(natural);
        view.loaded = true;
        let layout = picture_layout(natural, view.asked, cell);
        view.output.resize(layout.cells, layout.frame);
        let now = Instant::now();
        let loops = image.loops();
        view.content = Content::Picture(Playback::new(image.into_frames(), loops, now));
        show_picture_frame(view, &layout, now);
        self.send_layout(id);
        self.send_view("loaded", id, []);
    }

    fn renderer_event(&mut self, id: &str, event: RendererEvent) {
        let now = Instant::now();
        let (colors, motion) = (self.colors, self.motion);
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        match event {
            RendererEvent::Frame(frame) => view.output.take_frame(frame, now),
            RendererEvent::Ready => {
                let first = !view.loaded;
                view.loaded = true;
                draw_chart(view, &colors, motion);
                if first {
                    self.send_view("loaded", id, []);
                }
            }
            RendererEvent::Rendered => {
                view.rendered = true;
                self.send_view("rendered", id, []);
            }
            RendererEvent::Message(message) => {
                if message.get("drawn") == Some(&Json::Bool(true)) && !view.drawn {
                    view.drawn = true;
                    self.send_view("drawn", id, []);
                } else if let Some(shown) = message.get("shown").and_then(Json::as_u64) {
                    view.shown_update = view.shown_update.max(shown);
                } else if let Some(Json::String(why)) = message.get("failed") {
                    let why = format!("update failed: {why}");
                    self.send_view(
                        "console",
                        id,
                        [("level", Json::from("error")), ("text", Json::from(why))],
                    );
                }
            }
            RendererEvent::Console(entry) => {
                let chart_failed = matches!(view.spec, Spec::Chart { .. })
                    && !view.drawn
                    && entry.level == ConsoleLevel::Error;
                self.send_view(
                    "console",
                    id,
                    [
                        ("level", Json::from(entry.level.to_string())),
                        ("text", Json::from(entry.text.clone())),
                    ],
                );
                if chart_failed {
                    self.fail(id, "content", &entry.text);
                }
            }
            event @ (RendererEvent::Loading(_)
            | RendererEvent::Title(_)
            | RendererEvent::Url(_)
            | RendererEvent::History { .. }
            | RendererEvent::Link(_)
            | RendererEvent::Tooltip(_)) => self.page_event(id, event),
            RendererEvent::Dialog(dialog) => self.dialog(id, dialog),
            RendererEvent::Menu(menu) => self.menu(id, &menu),
            RendererEvent::Selection(text) => {
                self.send_view("selection", id, [("text", Json::from(text))]);
            }
            RendererEvent::Clipboard(text) => {
                self.send_view("clipboard", id, [("text", Json::from(text))]);
            }
            RendererEvent::Notice(text) => {
                self.send_view("notice", id, [("text", Json::from(text))]);
            }
            RendererEvent::Error(error) => {
                self.stop_renderer(id);
                self.fail(id, "renderer", &error.to_string());
            }
            RendererEvent::Closed => {
                self.stop_renderer(id);
                self.fail(id, "renderer", "renderer stopped unexpectedly");
            }
            _ => {}
        }
    }

    fn page_event(&mut self, id: &str, event: RendererEvent) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        match event {
            RendererEvent::Loading(loading) => {
                if view.page.loading != Some(loading) {
                    view.page.loading = Some(loading);
                    self.send_view("page", id, [("loading", Json::Bool(loading))]);
                }
            }
            RendererEvent::Title(title) => {
                if view.page.title.as_ref() != Some(&title) {
                    view.page.title = Some(title.clone());
                    self.send_view("page", id, [("title", Json::from(title))]);
                }
            }
            RendererEvent::Url(url) => {
                if view.page.url.as_ref() != Some(&url) {
                    view.page.url = Some(url.clone());
                    self.send_view("page", id, [("url", Json::from(url))]);
                }
            }
            RendererEvent::History { back, forward } => {
                if (view.page.back, view.page.forward) != (Some(back), Some(forward)) {
                    view.page.back = Some(back);
                    view.page.forward = Some(forward);
                    self.send_view(
                        "page",
                        id,
                        [("back", Json::Bool(back)), ("forward", Json::Bool(forward))],
                    );
                }
            }
            RendererEvent::Link(link) => {
                self.send_view("hover", id, [("link", link.map_or(Json::Null, Json::from))]);
            }
            RendererEvent::Tooltip(tooltip) => {
                self.send_view(
                    "hover",
                    id,
                    [("tooltip", tooltip.map_or(Json::Null, Json::from))],
                );
            }
            _ => {}
        }
    }

    // Dismiss dialogs automatically on unfocused views so background pages can't block forever.
    fn dialog(&mut self, id: &str, dialog: Dialog) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        if view.activity != Activity::Focused {
            view.command(Command::CloseDialog(DialogAnswer::Cancel));
            return;
        }
        let (kind, default) = match &dialog.kind {
            DialogKind::Confirm => ("confirm", Json::Null),
            DialogKind::Prompt { default } => ("prompt", Json::from(default.clone())),
            _ => ("alert", Json::Null),
        };
        self.send_view(
            "dialog",
            id,
            [
                ("kind", Json::from(kind)),
                ("message", Json::from(dialog.message)),
                ("default", default),
            ],
        );
    }

    fn menu(&mut self, id: &str, menu: &tgk::Menu) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        if view.activity != Activity::Focused {
            view.command(Command::CloseMenu(None));
            return;
        }
        let items = menu
            .items
            .iter()
            .flat_map(|item| match item {
                MenuItem::Choice(choice) => vec![choice_json(choice, None)],
                MenuItem::Group { label, choices } => choices
                    .iter()
                    .map(|choice| choice_json(choice, Some(label)))
                    .collect(),
                _ => Vec::new(),
            })
            .collect::<Vec<_>>();
        self.send_view("menu", id, [("items", Json::Array(items))]);
    }

    fn freeze(&mut self, id: &str) {
        if self.waiting.as_deref() == Some(id) {
            self.waiting = None;
        }
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        view.output.abandon();
        if let Some(job) = view.output.freeze(Instant::now(), self.frames.limit()) {
            let _ = self.posters.send((id.to_owned(), view.instance, job));
        }
        self.stop_renderer(id);
        self.send_view("frozen", id, []);
    }

    fn poster_written(
        &mut self,
        id: &str,
        generation: u64,
        cells: GridSize,
        written: Result<PathBuf, String>,
    ) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        view.output.poster_done(generation);
        match written {
            Ok(path) => self.send_view(
                "poster",
                id,
                [
                    ("file", Json::from(path.display().to_string())),
                    ("generation", Json::from(generation)),
                    ("cols", Json::from(cells.cols)),
                    ("rows", Json::from(cells.rows)),
                ],
            ),
            Err(why) => self.error(Some(id), &format!("couldn't write poster: {why}")),
        }
    }

    fn answer_snapshots(&mut self, id: &str, now: Instant) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        if view.snapshots.is_empty() {
            return;
        }
        let settled = match view.unsettled {
            Some(from) => view.settled_from(from, now),
            None => view.settled(now),
        };
        let due: Vec<_> = view
            .snapshots
            .extract_if(.., |&mut (.., at)| {
                settled || now.saturating_duration_since(at) >= SNAPSHOT_WAIT
            })
            .collect();
        if due.is_empty() {
            return;
        }
        let picture = view.output.picture();
        let answers: Vec<_> = due
            .into_iter()
            .map(|(request, width, _)| {
                picture.map_or((request, Json::Null, PixelSize::default()), |picture| {
                    let png = output::base64(&picture.snapshot_png(width));
                    (request, Json::from(png), picture.size)
                })
            })
            .collect();
        for (request, png, size) in answers {
            self.send_view(
                "snapshot",
                id,
                [
                    ("request", Json::from(request)),
                    ("png", png),
                    ("width", Json::from(size.width)),
                    ("height", Json::from(size.height)),
                ],
            );
        }
    }

    fn tick(&mut self, now: Instant) {
        let ids: Vec<String> = self.views.keys().cloned().collect();
        for id in ids {
            let Some(view) = self.views.get_mut(&id) else {
                continue;
            };
            if view.activity != Activity::Hidden
                && let Content::Picture(frames) = &mut view.content
            {
                frames.advance(now);
            }
            if let Some(job) = view.output.poster_job(now, false, self.frames.limit()) {
                let _ = self.posters.send((id.clone(), view.instance, job));
            }
            if let Some(from) = view.unsettled
                && view.settled_from(from, now)
            {
                view.unsettled = None;
                self.send_view("settled", &id, []);
            }
            self.answer_snapshots(&id, now);
        }
    }

    fn recolor(&mut self, always: bool, motion_changed: bool) {
        let colors = colors::resolve(self.asked, self.appearance, self.terminal);
        if colors == self.colors && !always {
            return;
        }
        let changed = colors != self.colors;
        self.colors = colors;
        if changed {
            self.send_theme();
        }
        let ratio = self.ratio;
        for view in self.views.values_mut() {
            view.apply_viewport(ratio, &colors);
            match (&view.spec, &mut view.content) {
                (Spec::Chart { .. }, Content::Ladybird { page, .. })
                    if changed || motion_changed =>
                {
                    let _ = page.load_html(&crate::chart::page(Some(colors.background)));
                    view.expect_chart(Instant::now());
                }
                (Spec::Html { .. } | Spec::Svg { .. }, Content::Ladybird { page, .. })
                    if changed =>
                {
                    let _ = page.run_script(&theme_script(&colors));
                }
                _ => {}
            }
        }
    }

    fn pump(&mut self, now: Instant) {
        let ids: Vec<String> = self.views.keys().cloned().collect();
        for id in ids {
            let (p3, cell, ratio) = (self.p3, self.cell, self.ratio);
            let Some(view) = self.views.get_mut(&id) else {
                continue;
            };
            if view.output.takes_frame()
                && let Content::Picture(frames) = &mut view.content
                && std::mem::take(&mut frames.due)
                && let Some(layout) = view.own_layout(cell, ratio)
            {
                show_picture_frame(view, &layout, now);
            }
            match view.output.publish(&mut self.names, p3, self.frames) {
                Some(Ok(fields)) => self.send_view("frame", &id, fields),
                Some(Err(why)) => self.error(Some(&id), &why),
                None => {}
            }
        }
    }

    fn shut_down(&mut self) {
        let ids: Vec<String> = self.views.keys().cloned().collect();
        for id in ids {
            if let Some(mut view) = self.views.remove(&id) {
                view.output.abandon();
                if let Content::Ladybird { mut renderer, .. } =
                    std::mem::replace(&mut view.content, Content::Idle)
                {
                    let _ = renderer.stop();
                }
            }
        }
        if let Some((_, mut renderer)) = self.warm.take() {
            let _ = renderer.stop();
        }
    }
}

impl View {
    fn page(&self) -> Option<&tgk::ladybird::Page> {
        match &self.content {
            Content::Ladybird { page, .. } => Some(page),
            _ => None,
        }
    }

    fn command(&mut self, command: Command) {
        if let Content::Ladybird { renderer, .. } = &mut self.content {
            let _ = renderer.command(command);
        }
    }

    /// Marks a chart view as reloading so the chart is re-posted once the page finishes loading.
    fn expect_chart(&mut self, now: Instant) {
        if let (Spec::Chart { .. }, Content::Ladybird { posted, .. }) =
            (&self.spec, &mut self.content)
        {
            *posted = false;
            self.drawn = false;
            self.rendered = false;
            self.unsettled = Some(Unsettled::Change(now));
        }
    }

    /// Sends `update` to the page. Charts also record it for replay, and hold off sending until
    /// the chart itself has been posted.
    ///
    /// `asked` is when a client asked for the update, which has it settle again once that shows.
    /// Updates from a feed don't.
    fn update(&mut self, update: Json, asked: Option<Instant>) {
        let is_chart = matches!(self.spec, Spec::Chart { .. });
        let draws = self.draws();
        let mut message = vec![("update", update.clone())];
        self.unsettled = asked.map(Unsettled::Change).or(self.unsettled);
        if let Content::Ladybird { page, posted, .. } = &self.content
            && (*posted || !is_chart)
        {
            // Only a page that draws can say when it shows the update.
            if let Some(now) = asked.filter(|_| is_chart && draws) {
                self.sent_update += 1;
                message.push(("id", Json::from(self.sent_update)));
                self.unsettled = Some(Unsettled::Update(self.sent_update, now));
            }
            let _ = page.post_message(&Json::object(message));
        }
        if is_chart {
            self.history.push(update);
        }
    }
}

fn page_op(page: &tgk::ladybird::Page, op: ViewOp) {
    let _ = match op {
        ViewOp::Navigate(url) => page.navigate(&ladybird::address(&url).unwrap_or(url)),
        ViewOp::History(delta) => page.traverse_history(delta),
        ViewOp::Reload => page.reload(),
        ViewOp::Stop => page.stop_loading(),
        _ => Ok(()),
    };
}

fn renderer_input(view: &mut View, events: Vec<InputEvent>) {
    if let Content::Ladybird { renderer, .. } = &mut view.content {
        for event in events {
            let _ = renderer.input(event);
        }
    }
}

fn show_picture_frame(view: &mut View, layout: &PictureLayout, now: Instant) {
    if let Content::Picture(frames) = &view.content
        && let Some(frame) = frames.frames.get(frames.index)
    {
        let picture = lay_out(frame, layout);
        view.output.take_picture(picture, now);
    }
}

fn choice_json(choice: &tgk::Choice, group: Option<&String>) -> Json {
    Json::object([
        ("id", Json::from(choice.id)),
        ("label", Json::from(choice.label.clone())),
        ("selected", Json::Bool(choice.selected)),
        ("enabled", Json::Bool(choice.enabled)),
        (
            "group",
            group.map_or(Json::Null, |group| Json::from(group.clone())),
        ),
    ])
}

fn ratio(global: &GlobalOptions, cell: CellSize) -> f32 {
    global.scale.map_or_else(
        || cell.device_pixel_ratio(),
        crate::cli::value::DevicePixelRatio::get,
    )
}

fn p3(global: &GlobalOptions) -> Option<&'static DisplayP3> {
    let local = !tgk::term::Environment::current().ssh;
    crate::session::color_correction(global)
        .resolve_for(colors::drawn_by_ghostty(), local)
        .conversion()
}

// Polls macOS appearance and reloads terminal colors off the main loop because `defaults` spawns
// a subprocess.
fn watch_appearance(sender: Sender<Message>, appearance: Option<ColorScheme>) {
    if appearance.is_none() {
        return;
    }
    std::thread::spawn(move || {
        let mut appearance = appearance;
        loop {
            std::thread::sleep(APPEARANCE_CHECK);
            let now = colors::system_appearance();
            if now != appearance {
                appearance = now;
                let terminal = colors::terminal_colors(now);
                if sender.send(Message::Appearance(now, terminal)).is_err() {
                    return;
                }
            }
        }
    });
}

fn start_renderer(
    global: &GlobalOptions,
    slot: u64,
    sender: &Sender<Message>,
    cell: CellSize,
    ratio: f32,
    colors: &Colors,
) -> Result<LadybirdRenderer, String> {
    let mut renderer = ladybird::start(global).map_err(|error| error.to_string())?;
    let sender = sender.clone();
    let sink = EventSink::new(move |event| sender.send(Message::Renderer(slot, event)).is_ok());
    let viewport = Viewport::new(GridSize::new(8, 4).to_pixels(cell))
        .with_device_pixel_ratio(ratio)
        .with_colors(colors.scheme, colors.background);
    renderer
        .start(viewport, sink)
        .map_err(|error| error.to_string())?;
    renderer
        .set_activity(tgk::Activity::Hidden)
        .map_err(|error| error.to_string())?;
    Ok(renderer)
}

fn decoder(global: &GlobalOptions, sender: Sender<Message>) -> Sender<(String, u64, PathBuf)> {
    let (work, jobs) = mpsc::channel::<(String, u64, PathBuf)>();
    let options = ladybird::options(global);
    std::thread::spawn(move || {
        let mut decoder: Option<ImageDecoder> = None;
        for (view, instance, path) in jobs {
            let result = std::fs::read(&path)
                .map_err(|error| format!("couldn't read {}: {error}", path.display()))
                .and_then(|bytes| {
                    if svg::is_file(&path) {
                        return Ok(Decoded::Svg(svg::markup(bytes)));
                    }
                    if decoder.is_none() {
                        decoder =
                            Some(ImageDecoder::new(&options).map_err(|error| error.to_string())?);
                    }
                    let decoder = decoder.as_ref().expect("decoder was just initialized");
                    decoder
                        .decode(bytes)
                        .map(Decoded::Picture)
                        .map_err(|error| format!("couldn't decode {}: {error}", path.display()))
                });
            if sender
                .send(Message::Decoded(view, instance, result))
                .is_err()
            {
                return;
            }
        }
    });
    work
}

fn poster_writer(
    sender: Sender<Message>,
    p3: Option<&'static DisplayP3>,
) -> Sender<(String, u64, PosterJob)> {
    let (work, jobs) = mpsc::channel::<(String, u64, PosterJob)>();
    std::thread::spawn(move || {
        for (view, instance, job) in jobs {
            let written = job
                .write(p3)
                .map(|()| job.path.clone())
                .map_err(|error| error.to_string());
            if sender
                .send(Message::Poster(
                    view,
                    instance,
                    job.generation,
                    job.cells,
                    written,
                ))
                .is_err()
            {
                return;
            }
        }
    });
    work
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ratio_follows_the_cell_height_unless_given() {
        let global = crate::cli::options()
            .run_inner(bpaf::Args::from(&["serve"][..]).set_name("tg"))
            .unwrap()
            .global
            .resolve(|_| None)
            .unwrap();
        assert!((ratio(&global, CellSize::new(16, 34)) - 2.0).abs() < f32::EPSILON);
        assert!((ratio(&global, CellSize::new(8, 17)) - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn only_old_posters_are_removed_from_the_cache() {
        let cache = std::env::temp_dir().join(format!("tg-serve-cache-{}", std::process::id()));
        std::fs::create_dir_all(&cache).unwrap();
        let old = SystemTime::now() - POSTER_LIFETIME - Duration::from_hours(1);
        for name in [
            "v-10x2.png",
            "v-10x2.png.part",
            "notes.txt",
            "photo.png",
            "w-3x1.png",
        ] {
            let file = std::fs::File::create(cache.join(name)).unwrap();
            if name != "w-3x1.png" {
                file.set_modified(old).unwrap();
            }
        }
        remove_old_posters(&cache);
        let mut left: Vec<String> = std::fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let _ = std::fs::remove_dir_all(&cache);
        assert_eq!(left, ["notes.txt", "photo.png", "w-3x1.png"]);
    }
}
