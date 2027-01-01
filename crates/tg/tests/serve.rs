//! Integration tests for `tg serve` JSON-line protocol over stdin/stdout and shared memory.
//!
//! Tests that render views require a Ladybird host and skip when none is available.

mod common;

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use common::host_found;
use tgk::json::Json;

const TIMEOUT: Duration = Duration::from_secs(30);

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    events: Receiver<Json>,
    cache: PathBuf,
}

impl Server {
    fn start(name: &str) -> Self {
        let cache = std::env::temp_dir().join(format!("tg-serve-{name}-{}", std::process::id()));
        // Isolate from the host environment so ambient theme/scale/terminal vars don't leak in.
        let mut command = common::tg_command();
        command
            .args(["serve", "--cache"])
            .arg(&cache)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().expect("tg serve starts");
        let stdout = child.stdout.take().expect("its output");
        let (sender, events) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let event = Json::parse(&line).expect("every line is JSON");
                if sender.send(event).is_err() {
                    break;
                }
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            events,
            cache,
        }
    }

    /// Sends `request` collapsed onto a single line.
    fn send(&mut self, request: &str) {
        let stdin = self.stdin.as_mut().expect("standard input is open");
        let line = request.replace('\n', " ");
        writeln!(stdin, "{line}").expect("the request is written");
    }

    /// Reads events until one matches `name`, discarding earlier events.
    fn next(&self, name: &str) -> Json {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self
                .events
                .recv_timeout(left)
                .unwrap_or_else(|error| panic!("no {name} event: {error}"));
            if event.get("event").and_then(Json::as_str) == Some(name) {
                return event;
            }
        }
    }

    /// Closes stdin and asserts the server exits cleanly.
    fn finish(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("the server's status") {
                assert!(status.success(), "{status}");
                break;
            }
            assert!(Instant::now() < deadline, "the server did not end");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&self.cache);
    }
}

const OPEN_BAR_CHART: &str = r#"{"op":"open","view":"c1","spec":{"chart":{"xAxis":{"data":["a","b"]},
    "yAxis":{},"series":[{"type":"bar","data":[1,2]}]}},"cols":40,"rows":10}"#;

fn number(event: &Json, key: &str) -> u64 {
    event
        .get(key)
        .and_then(Json::as_u64)
        .unwrap_or_else(|| panic!("{key} in {event}"))
}

fn cells(event: &Json) -> (u64, u64) {
    (number(event, "cols"), number(event, "rows"))
}

fn asked(layout: &Json) -> (u64, u64) {
    cells(layout.get("asked").expect("the cells asked for"))
}

#[test]
fn the_server_says_hello_refuses_nonsense_and_ends_with_its_input() {
    let mut server = Server::start("hello");
    let hello = server.next("hello");
    assert_eq!(hello.get("protocol").and_then(Json::as_str), Some("1.3"));
    let cell = hello.get("cell").expect("a cell size");
    assert!(number(cell, "width") > 0 && number(cell, "height") > 0);
    let theme = server.next("theme");
    assert!(theme.get("background").and_then(Json::as_str).is_some());
    server.send("{\"op\": \"fly\", \"view\": \"v\"}");
    let error = server.next("error");
    assert!(
        error
            .get("message")
            .and_then(Json::as_str)
            .is_some_and(|message| message.contains("fly")),
        "{error}"
    );
    server.send("{\"op\": \"credit\", \"view\": \"gone\"}");
    server.finish();
}

#[test]
fn a_chart_comes_frame_by_frame_and_frames_turned_down_go() {
    if !host_found() {
        return;
    }
    let mut server = Server::start("chart");
    server.send(OPEN_BAR_CHART);
    let layout = server.next("layout");
    assert_eq!(cells(&layout), (40, 10));
    assert_eq!(asked(&layout), (40, 10));
    let frame = server.next("frame");
    assert_eq!(number(&frame, "width"), number(&layout, "width"));
    assert_eq!(frame.get("format").and_then(Json::as_str), Some("rgb"));
    let name = frame
        .get("shm")
        .and_then(Json::as_str)
        .expect("the frame's object")
        .to_owned();
    // Shared memory object exists while unacknowledged.
    assert!(tgk::shared::publish(&name, 1, |_| {}).is_err());
    // Declining the frame causes the server to unlink the shared memory object.
    let ack = format!(
        r#"{{"op":"ack","view":"c1","frame":{},"shown":false}}"#,
        number(&frame, "frame")
    );
    server.send(&ack);
    server.send(r#"{"op":"snapshot","view":"c1","request":7,"width":200}"#);
    let snapshot = server.next("snapshot");
    assert_eq!(number(&snapshot, "request"), 7);
    assert!(
        snapshot
            .get("png")
            .and_then(Json::as_str)
            .is_some_and(|png| png.starts_with("iVBORw0KGgo")),
        "a PNG"
    );
    tgk::shared::publish(&name, 1, |_| {}).expect("the name is free again");
    tgk::shared::unlink(&name);
    // Resizing re-lays out the view to the newly requested cell dimensions.
    server.send(r#"{"op":"resize","view":"c1","cols":30,"rows":8}"#);
    let resized = server.next("layout");
    assert_eq!(cells(&resized), (30, 8));
    assert_eq!(asked(&resized), (30, 8));
    server.send(r#"{"op":"close","view":"c1"}"#);
    server.next("closed");
    server.finish();
}

#[test]
fn frames_come_as_png_files_where_asked_and_in_shared_memory_again() {
    if !host_found() {
        return;
    }
    let mut server = Server::start("png");
    // Request inline PNG frames with a byte cap (for remote terminals without shm).
    server.send(r#"{"op":"frames","as":"png","limit":2097152}"#);
    server.send(OPEN_BAR_CHART);
    let layout = server.next("layout");
    let frame = server.next("frame");
    assert_eq!(frame.get("shm"), None, "no shared memory");
    let bytes = png_bytes(&frame);
    assert!(bytes.len() <= 2_097_152, "within the limit");
    let picture = tgk::png::decode(&bytes).expect("a PNG file");
    assert_eq!(
        (
            u64::from(picture.size().width),
            u64::from(picture.size().height)
        ),
        size_of(&layout),
        "the frame's pixels"
    );
    assert_eq!(size_of(&frame), size_of(&layout));
    assert_eq!(cells(&frame), (40, 10));
    // Switch back to shared memory; declining the PNG frame triggers a shm frame.
    server.send(r#"{"op":"frames","as":"shm"}"#);
    server.send(&format!(
        r#"{{"op":"ack","view":"c1","frame":{},"shown":false,"credit":true}}"#,
        number(&frame, "frame")
    ));
    let again = server.next("frame");
    assert!(number(&again, "frame") >= number(&frame, "frame"));
    assert_eq!(again.get("png"), None);
    let name = again.get("shm").and_then(Json::as_str).expect("an object");
    tgk::shared::unlink(name);
    server.finish();
}

#[test]
fn a_still_view_writes_its_poster_again_within_a_new_limit() {
    if !host_found() {
        return;
    }
    let mut server = Server::start("poster-limit");
    server.send(OPEN_BAR_CHART);
    server.next("settled");
    let first = server.next("poster");
    // Tightening the PNG byte limit regenerates the cached poster even when the view is idle.
    server.send(r#"{"op":"frames","as":"png","limit":2097152}"#);
    let again = server.next("poster");
    assert_eq!(
        number(&again, "generation"),
        number(&first, "generation") + 1
    );
    assert_eq!(again.get("file"), first.get("file"));
    server.finish();
}

#[test]
fn a_picture_keeps_its_size_in_whole_cells() {
    if !host_found() {
        return;
    }
    let picture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/golden/echarts/funnel.png"
    );
    let mut server = Server::start("picture");
    let hello = server.next("hello");
    let cell = hello.get("cell").expect("a cell size");
    let (width, height) = size_of(cell);
    server.send(&format!(
        r#"{{"op":"open","view":"p1","spec":{{"image":"{picture}"}},"cols":500,"rows":500}}"#
    ));
    let layout = server.next("layout");
    let natural = layout.get("natural").expect("its own size");
    let shown = layout.get("shown").expect("its size as shown");
    assert_eq!(natural, shown, "it fits, so it keeps its size");
    assert_eq!(layout.get("shrunk"), Some(&Json::Bool(false)));
    // Natural size occupies fewer cells than the 500×500 budget; `asked` still echoes the budget.
    assert_eq!(asked(&layout), (500, 500));
    assert_eq!(
        number(&layout, "cols"),
        number(natural, "width").div_ceil(width)
    );
    assert_eq!(
        number(&layout, "rows"),
        number(natural, "height").div_ceil(height)
    );
    let frame = server.next("frame");
    assert_eq!(number(&frame, "width"), number(&layout, "cols") * width);
    let name = frame.get("shm").and_then(Json::as_str).expect("an object");
    tgk::shared::unlink(name);
    // Resizing to another budget it still fits in keeps the natural cell count while updating `asked`.
    server.send(r#"{"op":"resize","view":"p1","cols":400,"rows":400}"#);
    let resized = server.next("layout");
    assert_eq!(asked(&resized), (400, 400));
    assert_eq!(cells(&resized), cells(&layout));
    server.finish();
}

#[test]
fn an_svg_keeps_its_own_size_at_the_top_left_as_a_picture_does() {
    if !host_found() {
        return;
    }
    let mut server = Server::start("svg");
    let hello = server.next("hello");
    let cell = hello.get("cell").expect("a cell size");
    let (width, height) = size_of(cell);
    let ratio = hello
        .get("ratio")
        .and_then(Json::as_f64)
        .expect("device pixels a CSS pixel");
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "small sizes"
    )]
    let device = |css: u64| (css as f64 * ratio).round() as u64;
    server.send(r##"{"op":"theme","scheme":"dark","background":"#202020"}"##);
    // 100×50 CSS px red rectangle (sized by viewBox alone) inside an 80×20 budget.
    server.send(
        r#"{"op":"open","view":"g1","spec":{"svg":"<?xml version='1.0'?><svg
            xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 50'><rect width='100'
            height='50' fill='#ff0000'/></svg>"},"cols":80,"rows":20}"#,
    );
    let layout = server.next("layout");
    assert_eq!(layout.get("kind").and_then(Json::as_str), Some("svg"));
    let natural = layout.get("natural").expect("its own size");
    assert_eq!(size_of(natural), (100, 50), "in CSS pixels");
    assert_eq!(layout.get("shown"), Some(natural), "it fits: not shrunk");
    assert_eq!(layout.get("shrunk"), Some(&Json::Bool(false)));
    assert_eq!(asked(&layout), (80, 20));
    let (cols, rows) = (device(100).div_ceil(width), device(50).div_ceil(height));
    assert_eq!(
        cells(&layout),
        (cols, rows),
        "its own cells, in device pixels"
    );
    // Anchored at top-left; remaining padding within the cell grid is filled with background.
    server.next("settled");
    server.send(r#"{"op":"snapshot","view":"g1","request":1,"width":4096}"#);
    let (pixels, frame_width) = snapshot_pixels(&server.next("snapshot"));
    assert_eq!(u64::try_from(frame_width).ok(), Some(cols * width));
    let red = |x: u64, y: u64| {
        let at = usize::try_from(y * cols * width + x).expect("a pixel") * 4;
        is_red(&pixels[at..at + 4])
    };
    assert!(
        red(0, 0) && red(device(100) - 1, device(50) - 1),
        "the picture"
    );
    if device(100) < cols * width {
        assert!(!red(device(100), 0), "nothing to its right");
    }
    if device(50) < rows * height {
        assert!(!red(0, device(50)), "nothing under it");
    }
    // Shrinking the budget below natural size scales the SVG down while preserving aspect ratio.
    server.send(r#"{"op":"resize","view":"g1","cols":2,"rows":20}"#);
    let shrunk = server.next("layout");
    assert_eq!(shrunk.get("shrunk"), Some(&Json::Bool(true)));
    assert_eq!(cells(&shrunk).0, 2);
    let (shown_width, shown_height) = size_of(shrunk.get("shown").expect("its size as shown"));
    assert!(shown_width < 100 && shown_width.abs_diff(2 * shown_height) <= 1);
    // An SVG passed via `image` path is handled the same way as inline SVG markup.
    let file = std::env::temp_dir().join(format!("tg-serve-{}.svg", std::process::id()));
    std::fs::write(
        &file,
        "<svg xmlns='http://www.w3.org/2000/svg' width='3in' height='1in'></svg>",
    )
    .expect("the file is written");
    server.send(&format!(
        r#"{{"op":"open","view":"g2","spec":{{"image":"{}"}},"cols":80,"rows":20}}"#,
        file.display()
    ));
    let from_file = server.next("layout");
    let _ = std::fs::remove_file(&file);
    assert_eq!(from_file.get("kind").and_then(Json::as_str), Some("svg"));
    assert_eq!(
        size_of(from_file.get("natural").expect("its own size")),
        (288, 96)
    );
    server.finish();
}

#[test]
fn an_svg_file_read_after_its_view_froze_leaves_it_frozen() {
    // Use a FIFO to simulate a slow disk read: freeze the view while blocked so the server
    // ignores the delayed read result and stays frozen until close.
    let fifo = std::env::temp_dir().join(format!("tg-serve-slow-{}.svg", std::process::id()));
    let _ = std::fs::remove_file(&fifo);
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo runs");
    assert!(made.success());
    let mut server = Server::start("svg-frozen");
    server.send(&format!(
        r#"{{"op":"open","view":"f1","spec":{{"image":"{}"}},"cols":40,"rows":10}}"#,
        fifo.display()
    ));
    server.send(r#"{"op":"freeze","view":"f1"}"#);
    server.next("frozen");
    std::fs::write(
        &fifo,
        "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'/>",
    )
    .expect("the file is written");
    let _ = std::fs::remove_file(&fifo);
    std::thread::sleep(Duration::from_millis(500));
    server.send(r#"{"op":"close","view":"f1"}"#);
    // Expect no view events (no layout or render) before `closed`.
    let mut heard = Vec::new();
    loop {
        let event = server.events.recv_timeout(TIMEOUT).expect("an event");
        let name = event
            .get("event")
            .and_then(Json::as_str)
            .unwrap_or_default();
        if name == "closed" {
            break;
        }
        if event.get("view").and_then(Json::as_str) == Some("f1") {
            heard.push(name.to_owned());
        }
    }
    assert!(heard.is_empty(), "{heard:?}");
    server.finish();
}

fn size_of(size: &Json) -> (u64, u64) {
    (number(size, "width"), number(size, "height"))
}

fn png_bytes(event: &Json) -> Vec<u8> {
    let png = event.get("png").and_then(Json::as_str).expect("a PNG file");
    let mut bytes = Vec::new();
    tgk_protocol::base64::decode(png.as_bytes(), &mut bytes).expect("base64");
    bytes
}

fn snapshot_pixels(snapshot: &Json) -> (Vec<u8>, usize) {
    let frame = tgk::png::decode(&png_bytes(snapshot)).expect("a PNG");
    let width = usize::try_from(frame.size().width).expect("a width");
    (frame.view().to_straight_rgba().0, width)
}

#[test]
fn data_appended_to_a_line_extends_it() {
    if !host_found() {
        return;
    }
    // Append two batches of points onto a line starting at x=0..=1 (axis 0..=5) until it reaches x=5.
    let mut server = Server::start("append");
    server.send(&format!(
        r#"{{"op":"open","view":"a1","spec":{{"chart":{RED_LINE}}},"cols":40,"rows":8}}"#
    ));
    server.next("rendered");
    for data in ["[[2,1],[3,2]]", "[[4,1],[5,2]]"] {
        server.send(&format!(
            r#"{{"op":"update","view":"a1","update":{{"appendData":{{"seriesIndex":0,"data":{data}}}}}}}"#
        ));
    }
    // Give the page a moment to paint before snapshotting.
    std::thread::sleep(Duration::from_millis(500));
    server.send(r#"{"op":"snapshot","view":"a1","request":1,"width":400}"#);
    let (pixels, width) = snapshot_pixels(&server.next("snapshot"));
    assert!(
        red_at(&pixels, width, width / 10),
        "the line's start is drawn"
    );
    assert!(
        red_at(&pixels, width, width * 6 / 10),
        "the first update's points"
    );
    assert!(red_at(&pixels, width, width * 19 / 20), "the second's");
    server.send(r#"{"op":"close","view":"a1"}"#);
    server.next("closed");
    server.finish();
}

#[test]
fn dark_charts_draw_every_series_light_enough_to_see() {
    if !host_found() {
        return;
    }
    // Nine single-bar series filling the view to inspect all dark-theme palette colors.
    let mut server = Server::start("palette");
    server.send(r##"{"op":"theme","scheme":"dark","background":"#202020"}"##);
    let series = [r#"{"type":"bar","data":[1],"barGap":"0%"}"#; 9].join(",");
    server.send(&format!(
        r#"{{"op":"open","view":"d1","spec":{{"chart":{{"animation":false,
            "grid":{{"left":0,"right":0,"top":0,"bottom":0}},
            "xAxis":{{"type":"category","show":false,"data":["a"]}},"yAxis":{{"show":false}},
            "series":[{series}]}}}},"cols":40,"rows":8}}"#
    ));
    server.next("rendered");
    server.send(r#"{"op":"snapshot","view":"d1","request":1,"width":400}"#);
    let (pixels, _) = snapshot_pixels(&server.next("snapshot"));
    let shows = |color: u32| {
        let [_, red, green, blue] = color.to_be_bytes();
        pixels.as_chunks::<4>().0.iter().any(|pixel| {
            pixel[0].abs_diff(red) <= 4
                && pixel[1].abs_diff(green) <= 4
                && pixel[2].abs_diff(blue) <= 4
        })
    };
    // Dark slate and dark purple are lightened for dark backgrounds; other colors stay as-is.
    assert!(shows(0x009b_9fbf), "the slate, made light");
    assert!(shows(0x009a_7fd1), "the purple, made light");
    assert!(
        shows(0x0050_70dd) && shows(0x003f_be95),
        "the others as they are"
    );
    assert!(
        !shows(0x0050_5372) && !shows(0x0078_5db0),
        "none too dark to see"
    );
    server.send(r#"{"op":"close","view":"d1"}"#);
    server.next("closed");
    server.finish();
}

/// Thick red line spanning x=0..=1 on a 0..=5 axis (no animation or margins).
const RED_LINE: &str = r##"{"animation":false,"grid":{"left":0,"right":0,"top":0,"bottom":0},
    "xAxis":{"type":"value","show":false,"min":0,"max":5},"yAxis":{"type":"value","show":false},
    "series":[{"type":"line","showSymbol":false,"color":"#ff0000","lineStyle":{"width":8},
    "data":[[0,1],[1,2]]}]}"##;

fn red_at(pixels: &[u8], width: usize, x: usize) -> bool {
    pixels
        .chunks(width * 4)
        .any(|row| is_red(&row[x * 4..x * 4 + 4]))
}

fn is_red(pixel: &[u8]) -> bool {
    matches!(pixel, [r, g, b, _] if *r > 200 && *g < 80 && *b < 80)
}

#[test]
fn a_feed_brings_what_its_file_held_before_the_chart_was_drawn() {
    if !host_found() {
        return;
    }
    // Pre-populate the feed file with 4 points before opening the view so the line reaches x=5.
    let feed = std::env::temp_dir().join(format!("tg-serve-feed-{}.ndjson", std::process::id()));
    let mut lines = String::new();
    for x in 2..=5 {
        let _ = writeln!(
            lines,
            "{{\"appendData\":{{\"seriesIndex\":0,\"data\":[[{x},{}]]}}}}",
            x % 3
        );
    }
    std::fs::write(&feed, lines).expect("the feed is written");
    let mut server = Server::start("feed");
    server.send(&format!(
        r#"{{"op":"open","view":"f1","spec":{{"chart":{RED_LINE},"feed":"{}"}},"cols":40,"rows":8}}"#,
        feed.display()
    ));
    server.next("rendered");
    std::thread::sleep(Duration::from_millis(800));
    server.send(r#"{"op":"snapshot","view":"f1","request":1,"width":400}"#);
    let (pixels, width) = snapshot_pixels(&server.next("snapshot"));
    let _ = std::fs::remove_file(&feed);
    assert!(red_at(&pixels, width, width / 10), "the chart's own points");
    assert!(
        red_at(&pixels, width, width * 9 / 10),
        "the points the file held"
    );
    server.send(r#"{"op":"close","view":"f1"}"#);
    server.next("closed");
    server.finish();
}

#[test]
fn a_chart_keeps_what_it_was_changed_by_when_its_colors_change() {
    if !host_found() {
        return;
    }
    // Queue an update immediately before the first draw completes.
    let mut server = Server::start("replay");
    server.send(&format!(
        r#"{{"op":"open","view":"r1","spec":{{"chart":{RED_LINE}}},"cols":40,"rows":8}}"#
    ));
    server.send(
        r#"{"op":"update","view":"r1","update":{"appendData":{"seriesIndex":0,"data":[[2,1],[3,2],[4,1],[5,2]]}}}"#,
    );
    server.next("rendered");
    // Switching theme redraws the chart and replays previously applied updates.
    server.send(r##"{"op":"theme","scheme":"light","background":"#fafaf0"}"##);
    // The snapshot waits for the chart in its new colors.
    server.send(r#"{"op":"snapshot","view":"r1","request":1,"width":400}"#);
    let (pixels, width) = snapshot_pixels(&server.next("snapshot"));
    assert!(
        pixels
            .chunks(4)
            .take(16)
            .all(|pixel| pixel[..3] == [250, 250, 240]),
        "drawn anew on the light background"
    );
    assert!(red_at(&pixels, width, width / 10), "the chart's own points");
    assert!(
        red_at(&pixels, width, width * 9 / 10),
        "the points appended"
    );
    // Reloading the page redraws the chart with its previous updates.
    server.send(r#"{"op":"reload","view":"r1"}"#);
    server.next("drawn");
    server.send(r#"{"op":"snapshot","view":"r1","request":2,"width":400}"#);
    let (pixels, width) = snapshot_pixels(&server.next("snapshot"));
    assert!(red_at(&pixels, width, width * 9 / 10), "after a reload");
    // A snapshot requested right after an update includes that update.
    server.send(r##"{"op":"update","view":"r1","update":{"backgroundColor":"#0000ff"}}"##);
    server.send(r#"{"op":"snapshot","view":"r1","request":3,"width":400}"#);
    let (pixels, _) = snapshot_pixels(&server.next("snapshot"));
    assert_eq!(pixels[..3], [0, 0, 255], "the update");
    server.send(r#"{"op":"close","view":"r1"}"#);
    server.next("closed");
    server.finish();
}

#[test]
fn a_chart_is_drawn_anew_when_it_is_to_stop_moving() {
    if !host_found() {
        return;
    }
    let mut server = Server::start("motion");
    server.send(
        r#"{"op":"open","view":"m1","spec":{"chart":{"series":[{"type":"pie","data":[1,2]}]}},
            "cols":20,"rows":6}"#,
    );
    server.next("drawn");
    // Toggling `motion` alone (without changing colors) triggers a redraw.
    server.send(r#"{"op":"theme","motion":false}"#);
    server.next("drawn");
    server.send(r#"{"op":"close","view":"m1"}"#);
    server.next("closed");
    server.finish();
}

#[test]
fn an_update_has_settled_once_it_shows() {
    if !host_found() {
        return;
    }
    let mut server = Server::start("slow-update");
    server.send(&format!(
        r#"{{"op":"open","view":"u1","spec":{{"chart":{RED_LINE}}},"cols":40,"rows":8}}"#
    ));
    server.next("settled");
    // Enough points to keep the page busy for longer than a quiet period.
    let mut points = String::new();
    for at in 0..60_000 {
        let _ = write!(points, "[{},{}],", f64::from(at) / 12_000.0, at % 3);
    }
    let points = points.trim_end_matches(',');
    server.send(&format!(
        r#"{{"op":"update","view":"u1","update":{{"series":[{{"data":[{points}]}}]}}}}"#
    ));
    server.next("settled");
    let mut snapshot = |request: u32| {
        server.send(&format!(
            r#"{{"op":"snapshot","view":"u1","request":{request},"width":400}}"#
        ));
        snapshot_pixels(&server.next("snapshot"))
    };
    let settled = snapshot(1);
    std::thread::sleep(Duration::from_secs(2));
    assert!(settled == snapshot(2), "it settled before it was drawn");
    server.send(r#"{"op":"close","view":"u1"}"#);
    server.next("closed");
    server.finish();
}

#[test]
fn an_update_settles_in_a_view_that_stops_drawing() {
    if !host_found() {
        return;
    }
    let mut server = Server::start("stopped-update");
    for (view, stop) in [
        ("s1", r#""op":"activity","activity":"hidden""#),
        ("s2", r#""op":"freeze""#),
    ] {
        server.send(&format!(
            r#"{{"op":"open","view":"{view}","spec":{{"chart":{RED_LINE}}},"cols":40,"rows":8}}"#
        ));
        server.next("settled");
        let update = r#"{"series":[{"data":[[0,2],[5,1]]}]}"#;
        server.send(&format!(
            r#"{{"op":"update","view":"{view}","update":{update}}}"#
        ));
        server.send(&format!(r#"{{{stop},"view":"{view}"}}"#));
        server.next("settled");
        server.send(&format!(
            r#"{{"op":"update","view":"{view}","update":{update}}}"#
        ));
        server.next("settled");
    }
    server.finish();
}

#[test]
fn views_say_when_they_have_settled_and_why_they_failed() {
    if !host_found() {
        return;
    }
    let mut server = Server::start("settled");
    server.send(&format!(
        r#"{{"op":"open","view":"s1","spec":{{"chart":{RED_LINE}}},"cols":40,"rows":8}}"#
    ));
    server.next("settled");
    // An update triggers another `settled` event once painted.
    server.send(r#"{"op":"update","view":"s1","update":{"title":{"text":"t"}}}"#);
    server.next("settled");
    // JS errors in chart code surface the raw error message with `cause: "content"`.
    server.send(
        r#"{"op":"open","view":"s2","spec":{"chart":"option = {series: [{type: 'line', data: missingData}]};"},"cols":40,"rows":8}"#,
    );
    let error = server.next("error");
    assert_eq!(error.get("cause").and_then(Json::as_str), Some("content"));
    assert!(
        error
            .get("message")
            .and_then(Json::as_str)
            .is_some_and(
                |message| message.contains("missingData") && !message.starts_with("the chart")
            ),
        "{error}"
    );
    // HTML pages report their configured zoom level in a `page` event.
    server.send(
        r#"{"op":"open","view":"s3","spec":{"html":"<p>hi</p>","zoom":1.5},"cols":20,"rows":4}"#,
    );
    let zoom = loop {
        let page = server.next("page");
        if let Some(zoom) = page.get("zoom").and_then(Json::as_f64) {
            break zoom;
        }
    };
    assert!((zoom - 1.5).abs() < f64::EPSILON);
    for view in ["s1", "s2", "s3"] {
        server.send(&format!(r#"{{"op":"close","view":"{view}"}}"#));
        server.next("closed");
    }
    server.finish();
}
