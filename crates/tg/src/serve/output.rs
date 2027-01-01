//! Frame publishing, flow control, PNG encoding, and poster persistence for `tg serve` views.
//!
//! Keeps one frame in flight per view using client credit (`ack`/`credit`), dropping superseded
//! intermediate frames ("latest frame wins"). Frames are published via POSIX shared memory or
//! inline base64 PNGs (reducing colors and then resolution if needed to fit a byte limit), and
//! settled views periodically write cached PNG posters to disk.

use std::borrow::Cow;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tgk::json::Json;
use tgk::kernel::{self, DisplayP3, Downscaler, rgba_to_rgb};
use tgk::png::Compression;
use tgk::shared::{self, SharedNames};
use tgk::{FrameHandle, GridSize, PixelFormat, PixelSize};

use super::protocol::Frames;

const POSTER_AFTER_STILL: Duration = Duration::from_millis(400);
const QUIET: Duration = Duration::from_millis(400);
const POSTER_WHILE_MOVING: Duration = Duration::from_secs(5);
const MOST_SHRINKS: usize = 4;

/// Size and compression settings chosen to fit a PNG within a byte limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fit {
    size: PixelSize,
    compression: Compression,
}

impl Fit {
    /// Picks the starting `Fit` for the next frame based on how large this one (`len` bytes) was.
    ///
    /// Returns `None` to start at `whole` (full size and color), full size with reduced colors if
    /// that should fit within `limit`, or `self` otherwise.
    #[expect(clippy::cast_precision_loss, reason = "a guess needs no exact sizes")]
    fn after(self, whole: Self, len: usize, limit: Option<usize>) -> Option<Self> {
        /// PNG size scales sublinearly with pixel area (`area^0.625`) because smaller frames use
        /// more bytes per pixel.
        const DENSITY: f64 = 0.625;
        /// Full color takes about three times the bytes of a reduced palette, with headroom.
        const ALL_COLORS: f64 = 4.0;
        const MARGIN: f64 = 1.1;
        let shrunk = whole.size.area() as f64 / self.size.area().max(1) as f64;
        let len = len as f64 * shrunk.powf(DENSITY);
        let fits = |len: f64| limit.is_none_or(|limit| len <= limit as f64);
        if self == whole || fits(len * ALL_COLORS) {
            None
        } else if fits(len * MARGIN) {
            Some(Self {
                size: whole.size,
                ..self
            })
        } else {
            Some(self)
        }
    }
}

/// Packed straight-alpha sRGB RGBA image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Picture {
    pub(crate) size: PixelSize,
    pub(crate) rgba: Vec<u8>,
    pub(crate) opaque: bool,
}

impl Picture {
    fn of_frame(frame: &FrameHandle, reuse: Option<Self>) -> Self {
        let view = frame.view();
        let size = view.size();
        let row_len = size.width as usize * 4;
        let mut rgba = reuse.map_or_default(|picture| picture.rgba);
        rgba.resize(row_len * size.height as usize, 0);
        let mut opaque = true;
        if row_len > 0 {
            for (y, row) in (0..size.height).zip(rgba.chunks_exact_mut(row_len)) {
                opaque &= kernel::to_straight_rgba(view.row(y), view.format(), view.alpha(), row);
            }
        }
        Self { size, rgba, opaque }
    }

    fn write(&self, out: &mut [u8], p3: Option<&DisplayP3>) {
        if self.opaque {
            match p3 {
                Some(p3) => p3.convert_rgba_to_rgb(&self.rgba, out),
                None => rgba_to_rgb(&self.rgba, out),
            }
        } else {
            out.copy_from_slice(&self.rgba);
            if let Some(p3) = p3 {
                p3.convert_rgba(out);
            }
        }
    }

    fn published_len(&self) -> usize {
        let pixels = self.size.width as usize * self.size.height as usize;
        if self.opaque { pixels * 3 } else { pixels * 4 }
    }

    fn scaled(&self, size: PixelSize) -> Self {
        let mut rgba = vec![0; size.width as usize * size.height as usize * 4];
        Downscaler::new(self.size, size).run(
            &self.rgba,
            &mut rgba,
            PixelFormat::Rgba8,
            self.opaque,
        );
        Self {
            size,
            rgba,
            opaque: self.opaque,
        }
    }

    /// Encodes an sRGB PNG scaled to at most `width` pixels wide for client inspection snapshots.
    pub(crate) fn snapshot_png(&self, width: u32) -> Vec<u8> {
        if self.size.width <= width || width == 0 {
            return self.png(Compression::Thorough, None);
        }
        let height = u32::try_from(
            u64::from(self.size.height) * u64::from(width) / u64::from(self.size.width),
        )
        .unwrap_or(1)
        .max(1);
        self.scaled(PixelSize::new(width, height))
            .png(Compression::Thorough, None)
    }

    /// Encodes a PNG (optionally converted to Display P3), starting from `from`.
    ///
    /// If the output exceeds `limit` bytes, reduces the color palette first (barely noticeable)
    /// and then downscales the image until it fits.
    pub(crate) fn png_within(
        &self,
        limit: Option<usize>,
        p3: Option<&DisplayP3>,
        from: Fit,
    ) -> Result<(Vec<u8>, Fit), String> {
        let encode = |fit: Fit| {
            if fit.size == self.size {
                self.png(fit.compression, p3)
            } else {
                self.scaled(fit.size).png(fit.compression, p3)
            }
        };
        let size = PixelSize::new(
            from.size.width.min(self.size.width),
            from.size.height.min(self.size.height),
        );
        let mut fit = Fit { size, ..from };
        let mut png = encode(fit);
        let Some(limit) = limit else {
            return Ok((png, fit));
        };
        if png.len() > limit && fit.compression != Compression::Reduced {
            fit.compression = Compression::Reduced;
            png = encode(fit);
        }
        for _ in 0..MOST_SHRINKS {
            if png.len() <= limit {
                break;
            }
            fit.size = shrunk_to_fit(fit.size, png.len(), limit);
            png = encode(fit);
        }
        if png.len() > limit {
            return Err(format!(
                "{} image still exceeds the {limit}-byte PNG limit after downscaling",
                self.size
            ));
        }
        Ok((png, fit))
    }

    fn png(&self, compression: Compression, p3: Option<&DisplayP3>) -> Vec<u8> {
        let converted = p3.map(|p3| {
            let mut rgba = self.rgba.clone();
            p3.convert_rgba(&mut rgba);
            rgba
        });
        let rgba = converted.as_ref().unwrap_or(&self.rgba);
        tgk::png::encode_rgba(rgba, self.size, self.opaque, compression)
    }
}

// Shrink both dimensions by sqrt(limit / len) * 0.9 to leave margin for PNG compression variance.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "factor < 1 on small dimensions and lengths"
)]
fn shrunk_to_fit(size: PixelSize, len: usize, limit: usize) -> PixelSize {
    let factor = (limit as f64 / len as f64).sqrt() * 0.9;
    let shrink = |pixels: u32| ((f64::from(pixels) * factor) as u32).max(1);
    PixelSize::new(shrink(size.width), shrink(size.height))
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    let mut text = Vec::new();
    tgk::protocol::base64::encode(bytes, &mut text);
    String::from_utf8(text).expect("base64 is ASCII")
}

/// The PNG of the last frame published, kept to send again or save as the poster.
#[derive(Debug)]
struct Encoded {
    sequence: u64,
    limit: Option<usize>,
    size: PixelSize,
    png: Vec<u8>,
    /// Whether it has the whole size and tried all colors first, as a poster does.
    poster: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InFlight {
    sequence: u64,
    name: Option<String>,
}

#[derive(Debug)]
pub(crate) struct PosterJob {
    pub(crate) generation: u64,
    pub(crate) cells: GridSize,
    pub(crate) picture: Picture,
    pub(crate) path: PathBuf,
    pub(crate) limit: Option<usize>,
    /// The PNG that `picture` was already sent as, if it will do.
    png: Option<Vec<u8>>,
}

impl PosterJob {
    /// Atomically writes the poster via a `.png.part` temp file so concurrent readers never see
    /// a half-written image.
    pub(crate) fn write(&self, p3: Option<&DisplayP3>) -> std::io::Result<()> {
        let png = match &self.png {
            Some(png) => Cow::Borrowed(png),
            None => Cow::Owned(self.encode(p3)?),
        };
        let temporary = self.path.with_extension("png.part");
        std::fs::write(&temporary, png.as_slice())?;
        std::fs::rename(&temporary, &self.path)
    }

    fn encode(&self, p3: Option<&DisplayP3>) -> std::io::Result<Vec<u8>> {
        let from = Fit {
            size: self.picture.size,
            compression: Compression::Thorough,
        };
        let (png, _) = self
            .picture
            .png_within(self.limit, p3, from)
            .map_err(std::io::Error::other)?;
        Ok(png)
    }
}

#[derive(Debug)]
pub(crate) struct Output {
    cells: GridSize,
    size: PixelSize,
    pending: Option<FrameHandle>,
    picture: Option<Picture>,
    sequence: u64,
    shown: u64,
    in_flight: Option<InFlight>,
    credit: bool,
    // Prevents repeating the same publish error on every event-loop turn.
    failed: u64,
    // Starting size and compression for the next PNG so we don't encode at full size and color
    // only to exceed the byte limit again.
    fitted: Option<Fit>,
    encoded: Option<Encoded>,
    frozen: bool,
    changed_at: Option<Instant>,
    poster_stem: PathBuf,
    poster_generation: u64,
    poster_sequence: u64,
    poster_written_at: Option<Instant>,
    poster_writing: bool,
}

impl Output {
    pub(crate) fn new(cells: GridSize, size: PixelSize, poster_stem: PathBuf) -> Self {
        Self {
            cells,
            size,
            pending: None,
            picture: None,
            sequence: 0,
            shown: 0,
            in_flight: None,
            credit: true,
            failed: 0,
            fitted: None,
            encoded: None,
            frozen: false,
            changed_at: None,
            poster_stem,
            poster_generation: 0,
            poster_sequence: 0,
            poster_written_at: None,
            poster_writing: false,
        }
    }

    pub(crate) fn cells(&self) -> GridSize {
        self.cells
    }

    pub(crate) fn size(&self) -> PixelSize {
        self.size
    }

    pub(crate) fn is_frozen(&self) -> bool {
        self.frozen
    }

    pub(crate) fn takes_frame(&self) -> bool {
        self.credit && self.in_flight.is_none()
    }

    pub(crate) fn resize(&mut self, cells: GridSize, size: PixelSize) {
        if (cells, size) == (self.cells, self.size) {
            return;
        }
        self.cells = cells;
        self.size = size;
        self.pending = None;
        self.picture = None;
        self.changed_at = None;
        self.failed = 0;
        self.fitted = None;
    }

    pub(crate) fn take_frame(&mut self, frame: FrameHandle, now: Instant) {
        if frame.size() == self.size {
            self.pending = Some(frame);
            self.sequence += 1;
            self.changed_at = Some(now);
        }
    }

    pub(crate) fn take_picture(&mut self, picture: Picture, now: Instant) {
        if picture.size == self.size {
            self.pending = None;
            self.picture = Some(picture);
            self.sequence += 1;
            self.changed_at = Some(now);
        }
    }

    pub(crate) fn picture(&mut self) -> Option<&Picture> {
        if let Some(frame) = self.pending.take() {
            self.picture = Some(Picture::of_frame(&frame, self.picture.take()));
        }
        self.picture.as_ref()
    }

    pub(crate) fn quiet_at(&self) -> Option<Instant> {
        self.changed_at.map(|changed| changed + QUIET)
    }

    pub(crate) fn quiet_after(&self, from: Instant) -> Instant {
        self.changed_at.map_or(from, |changed| changed.max(from)) + QUIET
    }

    pub(crate) fn has_frame(&self) -> bool {
        self.sequence > 0
    }

    pub(crate) fn publish(
        &mut self,
        names: &mut SharedNames,
        p3: Option<&DisplayP3>,
        frames: Frames,
    ) -> Option<Result<Vec<(&'static str, Json)>, String>> {
        if !self.credit
            || self.in_flight.is_some()
            || self.sequence <= self.shown
            || self.sequence == self.failed
        {
            return None;
        }
        let sequence = self.sequence;
        self.picture()?;
        let picture = self.picture.as_ref()?;
        let mut fields = vec![("frame", Json::from(sequence))];
        let mut name = None;
        let published = match frames {
            Frames::SharedMemory => {
                let shm = names.next_name();
                let format = if picture.opaque { "rgb" } else { "rgba" };
                shared::publish(&shm, picture.published_len(), |out| picture.write(out, p3))
                    .map(|()| {
                        fields.extend([
                            ("shm", Json::from(shm.clone())),
                            ("format", Json::from(format)),
                        ]);
                        name = Some(shm);
                        picture.size
                    })
                    .map_err(|error| format!("couldn't publish frame to shared memory: {error}"))
            }
            Frames::Png { limit }
                if let Some(encoded) = self
                    .encoded
                    .as_ref()
                    .filter(|encoded| (encoded.sequence, encoded.limit) == (sequence, limit)) =>
            {
                fields.push(("png", Json::from(base64(&encoded.png))));
                Ok(encoded.size)
            }
            Frames::Png { limit } => {
                let whole = Fit {
                    size: picture.size,
                    compression: Compression::Fast,
                };
                let from = self.fitted.unwrap_or(whole);
                picture
                    .png_within(limit, p3, from)
                    .map(|(png, fit)| {
                        self.fitted = fit.after(whole, png.len(), limit);
                        fields.push(("png", Json::from(base64(&png))));
                        // A poster has all colors unless they're too many bytes. A frame that didn't
                        // try them may have fewer only because the one before it had to.
                        let as_poster = from == whole;
                        self.encoded = Some(Encoded {
                            sequence,
                            limit,
                            size: fit.size,
                            png,
                            poster: as_poster && fit.size == whole.size,
                        });
                        fit.size
                    })
                    .map_err(|why| format!("couldn't encode frame as PNG: {why}"))
            }
        };
        let size = match published {
            Ok(size) => size,
            Err(why) => {
                self.failed = sequence;
                return Some(Err(why));
            }
        };
        self.credit = false;
        self.in_flight = Some(InFlight { sequence, name });
        fields.extend([
            ("width", Json::from(size.width)),
            ("height", Json::from(size.height)),
            ("cols", Json::from(self.cells.cols)),
            ("rows", Json::from(self.cells.rows)),
        ]);
        Some(Ok(fields))
    }

    pub(crate) fn ack(&mut self, frame: u64, shown: bool, credit: bool) {
        if let Some(in_flight) = self
            .in_flight
            .take_if(|in_flight| in_flight.sequence == frame)
        {
            if shown {
                self.shown = self.shown.max(frame);
            } else if let Some(name) = &in_flight.name {
                shared::unlink(name);
            }
        }
        self.credit |= credit;
    }

    pub(crate) fn grant(&mut self) {
        self.credit = true;
    }

    pub(crate) fn refresh(&mut self) {
        self.shown = 0;
        self.failed = 0;
    }

    pub(crate) fn abandon(&mut self) {
        if let Some(InFlight {
            name: Some(name), ..
        }) = self.in_flight.take()
        {
            shared::unlink(&name);
        }
    }

    pub(crate) fn poster_due(&self) -> Option<Instant> {
        let nothing_to_write = self.picture.is_none() && self.pending.is_none();
        if self.poster_writing || self.sequence <= self.poster_sequence || nothing_to_write {
            return None;
        }
        let changed = self.changed_at?;
        let still = changed + POSTER_AFTER_STILL;
        Some(match self.poster_written_at {
            Some(written) => still.min(written + POSTER_WHILE_MOVING),
            None => still,
        })
    }

    pub(crate) fn poster_job(
        &mut self,
        now: Instant,
        force: bool,
        limit: Option<usize>,
    ) -> Option<PosterJob> {
        if !self.poster_wanted(now, force) {
            return None;
        }
        self.picture()?;
        // Take ownership when frozen so the cached pixel buffer is freed after writing.
        let picture = if self.frozen {
            self.picture.take()?
        } else {
            self.picture.clone()?
        };
        Some(self.poster(picture, now, limit))
    }

    pub(crate) fn freeze(&mut self, now: Instant, limit: Option<usize>) -> Option<PosterJob> {
        self.frozen = true;
        self.picture();
        let job = self.poster_job(now, true, limit);
        if job.is_none() && self.sequence <= self.poster_sequence {
            self.picture = None;
            self.encoded = None;
        }
        job
    }

    fn poster_wanted(&self, now: Instant, force: bool) -> bool {
        force && !self.poster_writing && self.sequence > self.poster_sequence
            || self.poster_due().is_some_and(|due| due <= now)
    }

    fn poster(&mut self, picture: Picture, now: Instant, limit: Option<usize>) -> PosterJob {
        self.poster_generation += 1;
        self.poster_sequence = self.sequence;
        self.poster_writing = true;
        self.poster_written_at = Some(now);
        let png = self
            .encoded
            .as_ref()
            .filter(|encoded| {
                encoded.poster && (encoded.sequence, encoded.limit) == (self.sequence, limit)
            })
            .map(|encoded| encoded.png.clone());
        if self.frozen {
            self.encoded = None;
        }
        PosterJob {
            generation: self.poster_generation,
            cells: self.cells,
            picture,
            path: self.poster_path(),
            limit,
            png,
        }
    }

    pub(crate) fn limit_changed(&mut self) {
        self.fitted = None;
        self.poster_sequence = 0;
    }

    pub(crate) fn poster_done(&mut self, generation: u64) {
        if generation == self.poster_generation {
            self.poster_writing = false;
        }
    }

    fn poster_path(&self) -> PathBuf {
        let mut name = self.poster_stem.clone().into_os_string();
        name.push(format!("-{}x{}.png", self.cells.cols, self.cells.rows));
        PathBuf::from(name)
    }

    pub(crate) fn remove_posters(&self) {
        let (Some(directory), Some(stem)) = (
            self.poster_stem.parent(),
            self.poster_stem.file_name().and_then(|stem| stem.to_str()),
        ) else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            if poster_view(&entry.file_name().to_string_lossy()) == Some(stem) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Extracts the view ID from a poster filename (`VIEW-COLSxROWS.png[.part]`).
pub(crate) fn poster_view(name: &str) -> Option<&str> {
    let stem = name
        .strip_suffix(".png.part")
        .or_else(|| name.strip_suffix(".png"))?;
    let (view, cells) = stem.rsplit_once('-')?;
    let (cols, rows) = cells.split_once('x')?;
    let number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    (!view.is_empty() && number(cols) && number(rows)).then_some(view)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(size: PixelSize, rgba: [u8; 4]) -> Picture {
        Picture {
            size,
            rgba: rgba.repeat(size.width as usize * size.height as usize),
            opaque: rgba[3] == 0xff,
        }
    }

    fn output() -> Output {
        Output::new(
            GridSize::new(2, 1),
            PixelSize::new(4, 2),
            std::env::temp_dir().join(format!("tg-serve-output-{}", std::process::id())),
        )
    }

    #[test]
    fn one_frame_at_a_time_and_the_newest_wins() {
        let mut output = output();
        let mut names = SharedNames::new();
        let now = Instant::now();
        assert!(
            output
                .publish(&mut names, None, Frames::SharedMemory)
                .is_none(),
            "nothing to publish"
        );
        output.take_picture(picture(PixelSize::new(4, 2), [1, 2, 3, 0xff]), now);
        let first = output
            .publish(&mut names, None, Frames::SharedMemory)
            .unwrap()
            .unwrap();
        assert_eq!(first[0], ("frame", Json::from(1_u64)));
        assert_eq!(first[2], ("format", Json::from("rgb")));
        output.take_picture(picture(PixelSize::new(4, 2), [4, 5, 6, 0xff]), now);
        output.take_picture(picture(PixelSize::new(4, 2), [7, 8, 9, 0x80]), now);
        assert!(
            output
                .publish(&mut names, None, Frames::SharedMemory)
                .is_none()
        );
        output.ack(1, true, true);
        let third = output
            .publish(&mut names, None, Frames::SharedMemory)
            .unwrap()
            .unwrap();
        assert_eq!(third[0], ("frame", Json::from(3_u64)));
        assert_eq!(third[2], ("format", Json::from("rgba")));
        let Json::String(name) = &third[1].1 else {
            panic!("expected shm name");
        };
        let name = name.clone();
        output.ack(3, false, false);
        // Unlinked on negative ack, so the shm name can be reused immediately.
        shared::publish(&name, 1, |_| {}).expect("shm name should be free");
        shared::unlink(&name);
        assert!(
            output
                .publish(&mut names, None, Frames::SharedMemory)
                .is_none()
        );
        output.grant();
        let again = output
            .publish(&mut names, None, Frames::SharedMemory)
            .unwrap()
            .unwrap();
        assert_eq!(again[0], ("frame", Json::from(3_u64)));
        output.abandon();
    }

    fn noise(size: PixelSize) -> Picture {
        let mut seed = 0x2545_f491_u32;
        let rgba = (0..size.width as usize * size.height as usize * 4)
            .map(|at| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                if at % 4 == 3 {
                    0xff
                } else {
                    seed.to_le_bytes()[0]
                }
            })
            .collect();
        Picture {
            size,
            rgba,
            opaque: true,
        }
    }

    fn png_of(frame: &[(&str, Json)]) -> (tgk::FrameBuffer, (u64, u64)) {
        let event = Json::object(frame.iter().cloned());
        assert_eq!(event.get("shm"), None, "expected no shm field");
        let png = event
            .get("png")
            .and_then(Json::as_str)
            .expect("expected base64 PNG");
        let mut bytes = Vec::new();
        tgk::protocol::base64::decode(png.as_bytes(), &mut bytes).expect("valid base64");
        let side = |key| event.get(key).and_then(Json::as_u64).expect("size field");
        (
            tgk::png::decode(&bytes).expect("valid PNG"),
            (side("width"), side("height")),
        )
    }

    #[test]
    fn frames_go_as_png_files_where_asked() {
        let mut output = output();
        let mut names = SharedNames::new();
        let png = Frames::Png { limit: None };
        output.take_picture(
            picture(PixelSize::new(4, 2), [1, 2, 3, 0xff]),
            Instant::now(),
        );
        let first = output.publish(&mut names, None, png).unwrap().unwrap();
        assert_eq!(first[0], ("frame", Json::from(1_u64)));
        let (picture, size) = png_of(&first);
        assert_eq!(size, (4, 2));
        assert_eq!(picture.size(), PixelSize::new(4, 2));
        assert_eq!(picture.pixels()[..4], [1, 2, 3, 0xff]);
        assert_eq!(
            first[first.len() - 2..],
            [("cols", Json::from(2_u16)), ("rows", Json::from(1_u16))]
        );
        output.ack(1, false, true);
        let again = output.publish(&mut names, None, png).unwrap().unwrap();
        assert_eq!(again[0], ("frame", Json::from(1_u64)));
        output.abandon();
    }

    #[test]
    fn a_frame_is_encoded_once_for_the_client_and_the_poster() {
        let size = PixelSize::new(128, 64);
        let stem = std::env::temp_dir().join(format!("tg-serve-once-{}", std::process::id()));
        let mut output = Output::new(GridSize::new(8, 4), size, stem);
        let mut names = SharedNames::new();
        let now = Instant::now();
        let frames = Frames::Png { limit: None };
        output.take_picture(noise(size), now);
        let first = output.publish(&mut names, None, frames).unwrap().unwrap();
        output.ack(1, true, true);
        output.refresh();
        let again = output.publish(&mut names, None, frames).unwrap().unwrap();
        assert_eq!(first, again);
        output.ack(1, true, true);
        let job = output.poster_job(now, true, None).unwrap();
        job.write(None).unwrap();
        let poster = std::fs::read(&job.path).unwrap();
        std::fs::remove_file(&job.path).unwrap();
        assert_eq!(first[1], ("png", Json::from(base64(&poster))));
        output.poster_done(job.generation);
        output.take_picture(picture(size, [1, 2, 3, 0xff]), now);
        let job = output.poster_job(now, true, None).unwrap();
        assert_eq!(job.png, None, "this picture wasn't sent");
    }

    #[test]
    fn a_poster_has_all_colors_again_once_they_fit() {
        let size = PixelSize::new(128, 64);
        let mut output = Output::new(GridSize::new(8, 4), size, PathBuf::from("unused"));
        let mut names = SharedNames::new();
        let now = Instant::now();
        let limit = Some(12 * 1024);
        let mut poster = |output: &mut Output, frame, shown| {
            output.take_picture(shown, now);
            let frames = Frames::Png { limit };
            output.publish(&mut names, None, frames).unwrap().unwrap();
            output.ack(frame, true, true);
            let job = output.poster_job(now, true, limit).unwrap();
            output.poster_done(job.generation);
            job.png
        };
        assert!(
            poster(&mut output, 1, noise(size)).is_some(),
            "all colors are too many bytes"
        );
        // The first frame after that still has fewer colors, though all of them would fit.
        let flat = picture(size, [1, 2, 3, 0xff]);
        assert!(poster(&mut output, 2, flat.clone()).is_none());
        assert!(poster(&mut output, 3, flat).is_some());
    }

    #[test]
    fn a_poster_tries_all_colors_that_the_frame_did_not() {
        let size = PixelSize::new(128, 64);
        let mut output = Output::new(GridSize::new(8, 4), size, PathBuf::from("unused"));
        let mut names = SharedNames::new();
        let now = Instant::now();
        // Rows of noise above a flat color. All colors of the second picture fit, but not with
        // enough room to spare for the frames to try them again.
        let part = |rows: usize| {
            let mut picture = noise(size);
            picture.rgba[rows * size.width as usize * 4..].fill(0xff);
            picture
        };
        let limit = Some(12 * 1024);
        let frames = Frames::Png { limit };
        for (frame, rows) in [(1, 64), (2, 24)] {
            output.take_picture(part(rows), now);
            output.publish(&mut names, None, frames).unwrap().unwrap();
            output.ack(frame, true, true);
        }
        assert!(output.fitted.is_some(), "the frame has fewer colors");
        let job = output.poster_job(now, true, limit).unwrap();
        assert!(job.png.is_none(), "it has to be encoded anew");
        let whole = Fit {
            size,
            compression: Compression::Thorough,
        };
        let (_, fit) = job.picture.png_within(limit, None, whole).unwrap();
        assert_eq!(fit, whole, "all colors fit");
    }

    #[test]
    fn a_png_file_larger_than_its_limit_gets_fewer_colors_first() {
        let size = PixelSize::new(128, 64);
        let mut output = Output::new(GridSize::new(8, 4), size, PathBuf::from("unused"));
        let mut names = SharedNames::new();
        let now = Instant::now();
        // Roughly 25 KB at full color, and 9 KB with a 256-color palette.
        for number in 1..=2 {
            output.take_picture(noise(size), now);
            let limit = Some(12 * 1024);
            let frame = output
                .publish(&mut names, None, Frames::Png { limit })
                .unwrap()
                .unwrap();
            let (decoded, shown) = png_of(&frame);
            assert_eq!((decoded.size(), shown), (size, (128, 64)), "full size");
            let colors: std::collections::HashSet<_> = decoded.pixels().chunks(4).collect();
            assert!((200..=256).contains(&colors.len()), "{}", colors.len());
            // Reuse the reduced palette for the next frame.
            let compression = Compression::Reduced;
            assert_eq!(output.fitted, Some(Fit { size, compression }));
            output.ack(number, true, true);
        }
        output.abandon();
    }

    #[test]
    fn a_png_file_larger_than_its_limit_is_made_of_the_picture_made_smaller() {
        let mut output = Output::new(
            GridSize::new(8, 4),
            PixelSize::new(128, 64),
            std::env::temp_dir().join(format!("tg-serve-limit-{}", std::process::id())),
        );
        let mut names = SharedNames::new();
        let now = Instant::now();
        output.take_picture(noise(PixelSize::new(128, 64)), now);
        let limit = 8 * 1024;
        let frame = output
            .publish(&mut names, None, Frames::Png { limit: Some(limit) })
            .unwrap()
            .unwrap();
        let (decoded, (width, height)) = png_of(&frame);
        assert!(width < 128 && height < 64, "{width}×{height}");
        assert_eq!(u64::from(decoded.size().width), width);
        assert!(width.abs_diff(2 * height) <= 1, "aspect ratio preserved");
        assert_eq!(
            frame[frame.len() - 2..],
            [("cols", Json::from(8_u16)), ("rows", Json::from(4_u16))],
            "cell dimensions unchanged"
        );
        assert_eq!(
            output.fitted,
            Some(Fit {
                size: PixelSize::new(
                    u32::try_from(width).unwrap(),
                    u32::try_from(height).unwrap()
                ),
                compression: Compression::Reduced
            })
        );
        output.ack(1, true, true);
        output.resize(GridSize::new(8, 4), PixelSize::new(64, 32));
        assert_eq!(output.fitted, None);
        output.resize(GridSize::new(8, 4), PixelSize::new(128, 64));
        output.take_picture(picture(PixelSize::new(128, 64), [9, 9, 9, 0xff]), now);
        output.fitted = Some(Fit {
            size: PixelSize::new(32, 16),
            compression: Compression::Reduced,
        });
        let flat = output
            .publish(&mut names, None, Frames::Png { limit: Some(limit) })
            .unwrap()
            .unwrap();
        assert_eq!(png_of(&flat).1, (32, 16), "reused previous fitted size");
        assert_eq!(output.fitted, None, "reset for next frame when roomy");
        output.ack(2, true, true);
        output.take_picture(noise(PixelSize::new(128, 64)), now);
        let tiny = Frames::Png { limit: Some(16) };
        let failed = output.publish(&mut names, None, tiny).unwrap();
        assert!(
            failed.is_err_and(|why| why.contains("after downscaling")),
            "expected limit error"
        );
        assert!(
            output.publish(&mut names, None, tiny).is_none(),
            "error reported only once per frame"
        );
    }

    #[test]
    fn pixels_and_colors_return_once_they_are_likely_to_fit() {
        let fit = |side, compression| Fit {
            size: PixelSize::new(side, side),
            compression,
        };
        let whole = fit(1000, Compression::Fast);
        let few_colors = fit(1000, Compression::Reduced);
        let small = fit(520, Compression::Reduced);
        let after = |fit: Fit, len| fit.after(whole, len, Some(100_000));
        // At a quarter of the pixels, a heavy frame barely fits, while a lighter frame uses about
        // a third of the limit and should fit at full size with a reduced palette.
        assert_eq!(after(small, 95_000), Some(small));
        assert_eq!(after(small, 35_000), Some(few_colors));
        // Full color would still exceed the limit here, but a simpler page fits with room to spare.
        assert_eq!(after(few_colors, 79_000), Some(few_colors));
        assert_eq!(after(few_colors, 20_000), None);
        assert_eq!(after(small, 2_000), None);
        assert_eq!(after(whole, 99_000), None);
        assert_eq!(small.after(whole, 95_000, None), None, "no limit any more");
    }

    #[test]
    fn a_new_limit_has_the_newest_picture_go_to_a_poster_again() {
        let mut output = output();
        let start = Instant::now();
        output.take_picture(picture(PixelSize::new(4, 2), [1, 1, 1, 0xff]), start);
        let job = output.poster_job(start, true, None).unwrap();
        output.poster_done(job.generation);
        output.fitted = Some(Fit {
            size: PixelSize::new(2, 1),
            compression: Compression::Reduced,
        });
        assert!(output.poster_due().is_none(), "already written");
        output.limit_changed();
        assert_eq!(output.fitted, None);
        let due = output.poster_due().expect("should reschedule poster");
        let again = output
            .poster_job(due, false, Some(1024))
            .expect("should produce poster job");
        assert_eq!(again.limit, Some(1024));
        assert_eq!(again.generation, job.generation + 1);
    }

    #[test]
    fn posters_keep_to_the_limit_of_frames_handed_over_as_png_files() {
        let path = std::env::temp_dir().join(format!("tg-serve-poster-{}.png", std::process::id()));
        let mut job = PosterJob {
            generation: 1,
            cells: GridSize::new(8, 4),
            picture: noise(PixelSize::new(128, 64)),
            path: path.clone(),
            limit: None,
            png: None,
        };
        job.write(None).unwrap();
        let whole = std::fs::read(&path).unwrap();
        job.limit = Some(whole.len() / 3);
        job.write(None).unwrap();
        let within = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(within.len() <= whole.len() / 3);
        assert!(tgk::png::decode(&within).unwrap().size().width < 128);
    }

    #[test]
    fn frames_of_another_size_are_dropped() {
        let mut output = output();
        let now = Instant::now();
        output.take_picture(picture(PixelSize::new(8, 2), [0, 0, 0, 0xff]), now);
        assert!(!output.has_frame());
        output.resize(GridSize::new(4, 1), PixelSize::new(8, 2));
        output.take_picture(picture(PixelSize::new(8, 2), [0, 0, 0, 0xff]), now);
        assert!(output.has_frame());
    }

    #[test]
    fn posters_wait_for_stillness_or_come_now_and_then() {
        let mut output = output();
        let start = Instant::now();
        assert!(output.poster_due().is_none());
        output.take_picture(picture(PixelSize::new(4, 2), [1, 1, 1, 0xff]), start);
        assert_eq!(output.poster_due(), Some(start + POSTER_AFTER_STILL));
        assert!(
            output.poster_job(start, false, None).is_none(),
            "not yet due"
        );
        let job = output
            .poster_job(start + POSTER_AFTER_STILL, false, None)
            .unwrap();
        assert_eq!(job.generation, 1);
        assert!(
            output.poster_due().is_none(),
            "only one poster write at a time"
        );
        output.poster_done(job.generation);
        let moving = start + POSTER_AFTER_STILL + Duration::from_millis(100);
        output.take_picture(picture(PixelSize::new(4, 2), [2, 2, 2, 0xff]), moving);
        assert_eq!(
            output.poster_due(),
            Some(moving + POSTER_AFTER_STILL),
            "stillness deadline precedes moving interval"
        );
        assert!(
            output.poster_job(moving, true, None).is_some(),
            "forced write runs immediately"
        );
    }

    #[test]
    fn snapshots_are_pngs_no_wider_than_asked() {
        let big = picture(PixelSize::new(400, 100), [9, 9, 9, 0xff]);
        let png = big.snapshot_png(100);
        assert!(png.starts_with(b"\x89PNG"));
        assert_eq!(&png[16..20], &100_u32.to_be_bytes());
        assert_eq!(&png[20..24], &25_u32.to_be_bytes());
    }

    #[test]
    fn posters_are_told_apart_by_their_whole_names() {
        assert_eq!(poster_view("chart-80x20.png"), Some("chart"));
        assert_eq!(poster_view("chart-2-80x20.png"), Some("chart-2"));
        assert_eq!(poster_view("cmd-a_b-150x41.png.part"), Some("cmd-a_b"));
        for name in [
            "notes.txt",
            "chart.png",
            "chart-80.png",
            "chart-x20.png",
            "-80x20.png",
            "a-+8x2.png",
        ] {
            assert_eq!(poster_view(name), None, "{name}");
        }
    }

    #[test]
    fn a_view_frozen_while_its_poster_is_written_gives_its_picture_to_the_next() {
        let mut output = output();
        let start = Instant::now();
        output.take_picture(picture(PixelSize::new(4, 2), [1, 1, 1, 0xff]), start);
        let first = output.poster_job(start, true, None).unwrap();
        output.take_picture(picture(PixelSize::new(4, 2), [2, 2, 2, 0xff]), start);
        assert!(
            output.freeze(start, None).is_none(),
            "waits for in-flight poster write"
        );
        output.poster_done(first.generation);
        let due = output
            .poster_due()
            .expect("updated picture should schedule final poster");
        let last = output.poster_job(due, false, None).expect("poster job");
        assert_eq!(last.picture.rgba[..3], [2, 2, 2]);
        output.poster_done(last.generation);
        assert!(output.poster_due().is_none());
        assert!(output.picture().is_none());
    }
}
