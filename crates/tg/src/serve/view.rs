//! Per-view state, animated image playback, chart update history, and picture/HTML layout helpers
//! for `tg serve`.

use std::num::NonZeroU32;
use std::time::Instant;

use tgk::json::Json;
use tgk::kernel::Downscaler;
use tgk::ladybird::{ImageFrame, LadybirdRenderer, Page};
use tgk::{CellSize, GridSize, PixelFormat, PixelSize, Renderer};

use super::colors::Colors;
use super::feed::Feed;
use super::input::InputState;
use super::output::{Output, Picture};
use super::protocol::{Activity, Spec};
use super::svg;

const FOCUSED_FPS: f32 = 60.0;
const VISIBLE_FPS: f32 = 30.0;
const BACKGROUND_FPS: f32 = 4.0;

#[derive(Debug)]
pub(crate) struct View {
    /// Monotonic generation ID used to discard stale async decode/poster results after reopen.
    pub(crate) instance: u64,
    pub(crate) spec: Spec,
    pub(crate) asked: GridSize,
    pub(crate) activity: Activity,
    pub(crate) content: Content,
    pub(crate) output: Output,
    pub(crate) input: InputState,
    pub(crate) page: PageState,
    pub(crate) loaded: bool,
    pub(crate) drawn: bool,
    pub(crate) rendered: bool,
    pub(crate) snapshots: Vec<(u64, u32, Instant)>,
    pub(crate) natural: Option<PixelSize>,
    pub(crate) history: History,
    pub(crate) feed: Option<Feed>,
    pub(crate) unsettled: Option<Unsettled>,
    /// IDs of the latest update sent to the chart page, and of the latest one it shows.
    pub(crate) sent_update: u64,
    pub(crate) shown_update: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unsettled {
    Opening,
    Change(Instant),
    /// Waits for the chart page to say that it shows the update with this ID, or for a quiet period
    /// if the page can't draw any more.
    Update(u64, Instant),
}

#[derive(Debug)]
pub(crate) enum Content {
    Ladybird {
        slot: u64,
        renderer: Box<LadybirdRenderer>,
        page: Page,
        posted: bool,
    },
    Picture(Playback),
    Idle,
}

#[derive(Debug)]
pub(crate) struct Playback {
    pub(crate) frames: Vec<ImageFrame>,
    pub(crate) loops: Option<NonZeroU32>,
    pub(crate) index: usize,
    pub(crate) next_at: Option<Instant>,
    pub(crate) played: u32,
    pub(crate) due: bool,
}

impl Playback {
    pub(crate) fn new(frames: Vec<ImageFrame>, loops: Option<NonZeroU32>, now: Instant) -> Self {
        let mut frames = Self {
            frames,
            loops,
            index: 0,
            next_at: None,
            played: 0,
            due: false,
        };
        frames.schedule(now);
        frames
    }

    fn schedule(&mut self, now: Instant) {
        self.next_at = (self.frames.len() > 1)
            .then(|| now + tgk::frame_time(self.frames[self.index].duration));
    }

    pub(crate) fn advance(&mut self, now: Instant) -> bool {
        match self.next_at {
            Some(at) if at <= now => {}
            _ => return false,
        }
        let last = self.index + 1 == self.frames.len();
        if last {
            self.played += 1;
            if self.loops.is_some_and(|loops| self.played >= loops.get()) {
                self.next_at = None;
                return false;
            }
        }
        self.index = if last { 0 } else { self.index + 1 };
        self.due = true;
        // Anchor the next deadline to `now` so a pause doesn't cause rapid catch-up bursts.
        self.schedule(now);
        true
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PageState {
    pub(crate) title: Option<String>,
    pub(crate) url: Option<String>,
    pub(crate) loading: Option<bool>,
    pub(crate) back: Option<bool>,
    pub(crate) forward: Option<bool>,
    pub(crate) zoom: Option<f64>,
}

impl View {
    pub(crate) fn new(
        instance: u64,
        spec: Spec,
        asked: GridSize,
        activity: Activity,
        output: Output,
    ) -> Self {
        Self {
            instance,
            spec,
            asked,
            activity,
            content: Content::Idle,
            output,
            input: InputState::default(),
            page: PageState::default(),
            loaded: false,
            drawn: false,
            rendered: false,
            snapshots: Vec::new(),
            natural: None,
            history: History::default(),
            feed: None,
            unsettled: Some(Unsettled::Opening),
            sent_update: 0,
            shown_update: 0,
        }
    }

    pub(crate) fn settled_from(&self, from: Unsettled, now: Instant) -> bool {
        if !self.settled(now) {
            return false;
        }
        match from {
            Unsettled::Opening => true,
            Unsettled::Update(id, at) => {
                self.shown_update >= id || !self.draws() && self.output.quiet_after(at) <= now
            }
            Unsettled::Change(at) => {
                self.page.loading != Some(true) && self.output.quiet_after(at) <= now
            }
        }
    }

    pub(crate) fn settled(&self, now: Instant) -> bool {
        if !self.output.has_frame() {
            return false;
        }
        match self.spec {
            Spec::Image { .. } => true,
            Spec::Chart { .. } => self.rendered,
            Spec::Page { .. } | Spec::Html { .. } | Spec::Svg { .. } => {
                self.rendered || self.loaded && self.output.quiet_at().is_some_and(|at| at <= now)
            }
        }
    }

    /// Whether there is a page that runs animation frames, which hidden and frozen ones don't.
    pub(crate) fn draws(&self) -> bool {
        self.activity != Activity::Hidden && matches!(self.content, Content::Ladybird { .. })
    }

    pub(crate) fn is_picture(&self) -> bool {
        matches!(self.spec, Spec::Image { .. })
    }

    pub(crate) fn own_layout(&self, cell: CellSize, ratio: f32) -> Option<PictureLayout> {
        match &self.spec {
            Spec::Image { .. } => self
                .natural
                .map(|natural| picture_layout(natural, self.asked, cell)),
            Spec::Svg { size, .. } => Some(svg::layout(*size, self.asked, cell, ratio)),
            Spec::Chart { .. } | Spec::Page { .. } | Spec::Html { .. } => None,
        }
    }

    pub(crate) fn own_sizes(
        &self,
        layout: &PictureLayout,
        ratio: f32,
    ) -> Option<(PixelSize, PixelSize)> {
        match &self.spec {
            Spec::Image { .. } => self.natural.map(|natural| (natural, layout.size)),
            Spec::Svg { size, .. } => Some(size.reported(layout, ratio)),
            Spec::Chart { .. } | Spec::Page { .. } | Spec::Html { .. } => None,
        }
    }

    pub(crate) fn renderer_activity(&self) -> (tgk::Activity, f32) {
        match self.activity {
            Activity::Focused => (tgk::Activity::Focused, FOCUSED_FPS),
            Activity::Visible => (tgk::Activity::Visible, VISIBLE_FPS),
            // Stay Visible so JS timers keep running, throttled to a low frame rate.
            Activity::Background => (tgk::Activity::Visible, BACKGROUND_FPS),
            Activity::Hidden => (tgk::Activity::Hidden, BACKGROUND_FPS),
        }
    }

    pub(crate) fn apply_viewport(&mut self, ratio: f32, colors: &Colors) {
        let (activity, fps) = self.renderer_activity();
        let size = self.output.size();
        if let Content::Ladybird { renderer, .. } = &mut self.content {
            let viewport = tgk::Viewport::new(size)
                .with_device_pixel_ratio(ratio)
                .with_colors(colors.scheme, colors.background)
                .with_max_fps(fps);
            let _ = renderer.set_viewport(viewport);
            let _ = renderer.set_activity(activity);
        }
    }

    /// Stops the renderer on a background thread so host teardown never stalls the event loop.
    pub(crate) fn stop_content(&mut self) -> Option<u64> {
        match std::mem::replace(&mut self.content, Content::Idle) {
            Content::Ladybird { slot, renderer, .. } => {
                std::thread::spawn(move || {
                    let mut renderer = renderer;
                    let _ = renderer.stop();
                });
                Some(slot)
            }
            Content::Picture(_) | Content::Idle => None,
        }
    }
}

/// Ordered log of chart updates replayed on theme change or unfreeze, coalescing consecutive
/// `appendData` calls for the same series.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct History(Vec<Json>);

impl History {
    pub(crate) fn push(&mut self, mut update: Json) {
        if let Some((series, data)) = appended_mut(&mut update)
            && let Some(last) = self.0.last_mut()
            && let Some((last_series, last_data)) = appended_mut(last)
            && last_series == series
        {
            last_data.append(data);
            return;
        }
        self.0.push(update);
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Json> {
        self.0.iter()
    }
}

fn appended(update: &Json) -> Option<(i64, &[Json])> {
    let [(key, append)] = update.as_object()? else {
        return None;
    };
    if key != "appendData" {
        return None;
    }
    let mut series = 0;
    let mut data = None;
    for (key, value) in append.as_object()? {
        match (key.as_str(), value) {
            ("seriesIndex", index) => series = index.as_i64()?,
            ("data", Json::Array(items)) => data = Some(items.as_slice()),
            _ => return None,
        }
    }
    Some((series, data?))
}

fn appended_mut(update: &mut Json) -> Option<(i64, &mut Vec<Json>)> {
    let series = appended(update)?.0;
    let Json::Object(entries) = update else {
        return None;
    };
    let Json::Object(append) = &mut entries.first_mut()?.1 else {
        return None;
    };
    append.iter_mut().find_map(|(key, value)| match value {
        Json::Array(items) if key == "data" => Some((series, items)),
        _ => None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PictureLayout {
    pub(crate) size: PixelSize,
    pub(crate) cells: GridSize,
    pub(crate) frame: PixelSize,
    pub(crate) shrunk: bool,
}

pub(crate) fn picture_layout(natural: PixelSize, asked: GridSize, cell: CellSize) -> PictureLayout {
    let room = asked.to_pixels(cell);
    let scale = (f64::from(room.width) / f64::from(natural.width.max(1)))
        .min(f64::from(room.height) / f64::from(natural.height.max(1)))
        .min(1.0);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "scaled dimension never exceeds natural size"
    )]
    let scaled = |pixels: u32| ((f64::from(pixels) * scale).round() as u32).clamp(1, pixels.max(1));
    let size = PixelSize::new(scaled(natural.width), scaled(natural.height));
    let cells = |pixels: u32, cell: u32| {
        u16::try_from(pixels.div_ceil(cell.max(1)))
            .unwrap_or(u16::MAX)
            .max(1)
    };
    let cells = GridSize::new(
        cells(size.width, cell.width_px).min(asked.cols),
        cells(size.height, cell.height_px).min(asked.rows),
    );
    PictureLayout {
        size,
        cells,
        frame: cells.to_pixels(cell),
        shrunk: size != natural,
    }
}

pub(crate) fn lay_out(frame: &ImageFrame, layout: &PictureLayout) -> Picture {
    let (rgba, opaque) = frame.buffer.view().to_straight_rgba();
    let source = frame.buffer.size();
    let (rgba, size) = if layout.size == source {
        (rgba, source)
    } else {
        let mut small = vec![0; layout.size.width as usize * layout.size.height as usize * 4];
        Downscaler::new(source, layout.size).run(&rgba, &mut small, PixelFormat::Rgba8, opaque);
        (small, layout.size)
    };
    if size == layout.frame {
        return Picture { size, rgba, opaque };
    }
    let width = layout.frame.width as usize;
    let mut padded = vec![0; width * layout.frame.height as usize * 4];
    let row = size.width as usize * 4;
    for (y, source) in rgba
        .chunks_exact(row)
        .enumerate()
        .take(layout.frame.height as usize)
    {
        let start = y * width * 4;
        padded[start..start + row.min(width * 4)].copy_from_slice(&source[..row.min(width * 4)]);
    }
    Picture {
        size: layout.frame,
        rgba: padded,
        opaque: false,
    }
}

/// Injects zero-specificity terminal theme CSS variables (`--tgk-background`, `--tgk-foreground`,
/// `--tgk-scheme`) at the start of `<head>` so page styles always take precedence.
pub(crate) fn themed_document(html: &str, colors: &Colors) -> String {
    let style = theme_style(colors);
    let lower = html.to_ascii_lowercase();
    if let Some(at) = lower.find("<head>") {
        let at = at + "<head>".len();
        format!("{}{style}{}", &html[..at], &html[at..])
    } else if let Some(at) = lower.find("<html") {
        match lower[at..].find('>') {
            Some(end) => {
                let at = at + end + 1;
                format!("{}<head>{style}</head>{}", &html[..at], &html[at..])
            }
            None => format!("{style}{html}"),
        }
    } else {
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\">{style}</head><body>{html}</body></html>"
        )
    }
}

pub(crate) fn theme_style(colors: &Colors) -> String {
    format!(
        "<style>:where(:root) {{ --tgk-background: {background}; --tgk-foreground: \
         {foreground}; --tgk-scheme: {scheme}; color-scheme: var(--tgk-scheme); background: \
         var(--tgk-background); color: var(--tgk-foreground); }}</style>",
        background = colors.background,
        foreground = colors.foreground,
        scheme = colors.scheme,
    )
}

pub(crate) fn theme_script(colors: &Colors) -> String {
    format!(
        "for (const [name, value] of [['--tgk-background', '{}'], ['--tgk-foreground', '{}'], \
         ['--tgk-scheme', '{}']]) document.documentElement.style.setProperty(name, value);",
        colors.background, colors.foreground, colors.scheme
    )
}

pub(crate) fn chart_message(
    chart: &crate::chart::Chartable,
    colors: &Colors,
    motion: bool,
) -> Json {
    crate::chart::spec(
        chart.clone(),
        crate::chart::Drawing {
            scheme: colors.scheme,
            renderer: crate::cli::value::ChartRenderer::Canvas,
            background: Some(colors.background),
            still: !motion,
        },
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tgk::{AlphaMode, ColorScheme, FrameBuffer, Rgba8};

    use super::*;

    const CELL: CellSize = CellSize::new(16, 34);

    #[test]
    fn pictures_keep_their_size_when_it_fits() {
        let layout = picture_layout(PixelSize::new(100, 100), GridSize::new(80, 20), CELL);
        assert_eq!(layout.size, PixelSize::new(100, 100));
        assert_eq!(layout.cells, GridSize::new(7, 3));
        assert_eq!(layout.frame, PixelSize::new(112, 102));
        assert!(!layout.shrunk);
    }

    #[test]
    fn pictures_shrink_to_fit_never_grow() {
        let layout = picture_layout(PixelSize::new(3200, 1700), GridSize::new(100, 25), CELL);
        assert_eq!(layout.size, PixelSize::new(1600, 850));
        assert_eq!(layout.cells, GridSize::new(100, 25));
        assert!(layout.shrunk);
        let tall = picture_layout(PixelSize::new(400, 4000), GridSize::new(100, 10), CELL);
        assert_eq!(tall.size, PixelSize::new(34, 340));
        assert_eq!(tall.cells, GridSize::new(3, 10));
    }

    #[test]
    fn pictures_sit_at_the_top_left_of_their_cells() {
        let mut buffer = FrameBuffer::new(
            PixelSize::new(3, 2),
            PixelFormat::Bgra8,
            AlphaMode::Straight,
        );
        buffer.pixels_mut().fill(0xff);
        let frame = ImageFrame {
            buffer,
            duration: Duration::ZERO,
        };
        let layout = picture_layout(
            PixelSize::new(3, 2),
            GridSize::new(4, 4),
            CellSize::new(2, 3),
        );
        assert_eq!(layout.frame, PixelSize::new(4, 3));
        let picture = lay_out(&frame, &layout);
        assert_eq!(picture.size, PixelSize::new(4, 3));
        assert!(!picture.opaque);
        let pixel = |x: usize, y: usize| &picture.rgba[(y * 4 + x) * 4..][..4];
        assert_eq!(pixel(0, 0), [0xff; 4]);
        assert_eq!(pixel(2, 1), [0xff; 4]);
        assert_eq!(pixel(3, 0), [0; 4]);
        assert_eq!(pixel(0, 2), [0; 4]);
    }

    #[test]
    fn animations_play_their_loops() {
        let frame = |ms| ImageFrame {
            buffer: FrameBuffer::new(
                PixelSize::new(1, 1),
                PixelFormat::Bgra8,
                AlphaMode::Straight,
            ),
            duration: Duration::from_millis(ms),
        };
        let start = Instant::now();
        let mut frames = Playback::new(vec![frame(100), frame(5)], NonZeroU32::new(1), start);
        assert!(!frames.advance(start), "not yet due");
        assert!(frames.advance(start + Duration::from_millis(100)));
        assert_eq!(frames.index, 1);
        // Sub-threshold frame delays clamp to 100 ms, matching browsers.
        assert_eq!(frames.next_at, Some(start + Duration::from_millis(200)));
        assert!(
            !frames.advance(start + Duration::from_millis(200)),
            "finished one loop"
        );
        let still = Playback::new(vec![frame(0)], None, start);
        assert_eq!(still.next_at, None);
    }

    #[test]
    fn documents_are_offered_the_terminals_colors_first() {
        let colors = Colors {
            scheme: ColorScheme::Dark,
            background: Rgba8::opaque(0x28, 0x2c, 0x34),
            foreground: Rgba8::WHITE,
            source: super::super::colors::Source::Guess,
        };
        let page = themed_document(
            "<html><HEAD><title>t</title></head><body>x</body></html>",
            &colors,
        );
        assert!(page.starts_with("<html><HEAD><style>:where(:root) { --tgk-background: #282c34;"));
        assert!(page.contains("--tgk-scheme: dark; color-scheme: var(--tgk-scheme)"));
        let bare = themed_document("<p>hi</p>", &colors);
        assert!(
            bare.starts_with("<!doctype html>") && bare.ends_with("<body><p>hi</p></body></html>")
        );
        let headless = themed_document(
            "<!doctype html><html lang=\"en\"><body></body></html>",
            &colors,
        );
        assert!(headless.contains("<html lang=\"en\"><head><style>"));
    }

    #[test]
    fn data_appended_to_one_series_one_update_after_another_is_kept_as_one() {
        let append = |series: i64, data: &[i64]| {
            Json::object([(
                "appendData",
                Json::object([
                    ("seriesIndex", Json::from(series)),
                    (
                        "data",
                        Json::Array(data.iter().map(|&x| Json::from(x)).collect()),
                    ),
                ]),
            )])
        };
        let mut history = History::default();
        history.push(append(0, &[1, 2]));
        history.push(append(0, &[3]));
        history.push(append(1, &[4]));
        history.push(Json::object([("title", Json::object([("text", "t")]))]));
        history.push(append(1, &[5]));
        history.push(append(1, &[6]));
        let kept: Vec<&Json> = history.iter().collect();
        assert_eq!(
            kept,
            [
                &append(0, &[1, 2, 3]),
                &append(1, &[4]),
                &Json::object([("title", Json::object([("text", "t")]))]),
                &append(1, &[5, 6]),
            ]
        );
    }
}
