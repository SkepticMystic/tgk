//! JSONL request parser and event builder for `tg serve`.

use std::path::PathBuf;

use tgk::json::Json;
use tgk::term::{Modifiers, MouseButton};
use tgk::{ColorScheme, GridSize, PointerKind, Rgba8};

use super::svg::SvgSize;
use crate::chart::Chartable;

// Protocol versions are major.minor; minor versions are backwards-compatible.
// 1.1: `asked` field on `layout`; 1.2: intrinsic SVG sizing & SVG files via `image`;
// 1.3: `frames` op for inline base64 PNG delivery.
pub(crate) const PROTOCOL: &str = "1.3";

const MAX_CELLS: u16 = 1000;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Request {
    Open {
        view: String,
        spec: Spec,
        cells: GridSize,
        activity: Activity,
    },
    Theme {
        scheme: Option<ColorScheme>,
        background: Option<Rgba8>,
        motion: Option<bool>,
    },
    Frames(Frames),
    View {
        view: String,
        op: ViewOp,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Frames {
    #[default]
    SharedMemory,
    /// Inline base64 PNGs in `frame` events (and posters), downscaled if needed to fit `limit`.
    Png { limit: Option<usize> },
}

impl Frames {
    pub(crate) fn limit(self) -> Option<usize> {
        match self {
            Self::SharedMemory => None,
            Self::Png { limit } => limit,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ViewOp {
    Resize(GridSize),
    Activity(Activity),
    Credit,
    Ack {
        frame: u64,
        shown: bool,
        credit: bool,
    },
    Refresh,
    Pointer(Pointer),
    Wheel(Wheel),
    Key(KeyPress),
    Text(String),
    Focus(bool),
    Navigate(String),
    History(i32),
    Reload,
    Stop,
    Zoom(f64),
    Update(Json),
    Dialog(Option<String>),
    Menu(Option<u32>),
    Snapshot {
        request: u64,
        width: u32,
    },
    Freeze,
    Close,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Spec {
    Chart {
        chart: Chartable,
        feed: Option<PathBuf>,
    },
    Page {
        url: String,
        zoom: Option<f64>,
    },
    Html {
        html: String,
        zoom: Option<f64>,
    },
    Svg {
        svg: String,
        size: SvgSize,
    },
    Image {
        path: PathBuf,
    },
}

impl Spec {
    /// Whether this is markup that has nothing to change it after its first paint.
    ///
    /// This only searches the text, so it says `false` when in doubt. That costs a quiet period.
    pub(crate) fn is_still(&self) -> bool {
        /// Scripts, other documents and their styles, media, lazy images, and CSS or SMIL animation.
        const MOVING: [&str; 14] = [
            "<script",
            "<iframe",
            "<frame",
            "<object",
            "<embed",
            "<link",
            "<video",
            "loading",
            "<marquee",
            "<set",
            "http-equiv",
            "@import",
            "animat",
            "transition",
        ];
        let markup = match self {
            Self::Html { html, .. } => html.to_ascii_lowercase(),
            Self::Svg { svg, .. } => svg.to_ascii_lowercase(),
            _ => return false,
        };
        !MOVING.iter().any(|moving| markup.contains(moving)) && !has_handler(&markup)
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Chart { .. } => "chart",
            Self::Page { .. } => "page",
            Self::Html { .. } => "html",
            Self::Svg { .. } => "svg",
            Self::Image { .. } => "image",
        }
    }

    pub(crate) fn svg(markup: String) -> Self {
        Self::Svg {
            size: SvgSize::of(&markup),
            svg: markup,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Activity {
    Focused,
    Visible,
    Background,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Pointer {
    pub(crate) kind: PointerKind,
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) modifiers: Modifiers,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Wheel {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) dx: f64,
    pub(crate) dy: f64,
    pub(crate) modifiers: Modifiers,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyPress {
    pub(crate) key: String,
    pub(crate) modifiers: Modifiers,
}

pub(crate) fn parse(line: &str) -> Result<Request, String> {
    let json = Json::parse(line).map_err(|error| error.to_string())?;
    let op = text(&json, "op")?;
    if op == "theme" {
        return Ok(Request::Theme {
            scheme: json
                .get("scheme")
                .and_then(Json::as_str)
                .and_then(parse_scheme),
            background: match json.get("background") {
                Some(Json::String(color)) if !color.trim().is_empty() => Some(parse_color(color)?),
                _ => None,
            },
            motion: json.get("motion").and_then(Json::as_bool),
        });
    }
    if op == "frames" {
        return Ok(Request::Frames(frames(&json)?));
    }
    let view = view_id(&json)?;
    if op == "open" {
        return Ok(Request::Open {
            spec: spec(json.get("spec").ok_or("missing `spec` field")?)?,
            cells: cells(&json)?,
            activity: match json.get("activity") {
                Some(activity) => self::activity(activity)?,
                None => Activity::Visible,
            },
            view,
        });
    }
    Ok(Request::View {
        op: view_op(op, &json)?,
        view,
    })
}

fn view_op(op: &str, json: &Json) -> Result<ViewOp, String> {
    Ok(match op {
        "resize" => ViewOp::Resize(cells(json)?),
        "activity" => ViewOp::Activity(activity(
            json.get("activity").ok_or("missing `activity` field")?,
        )?),
        "credit" => ViewOp::Credit,
        "ack" => ViewOp::Ack {
            frame: json
                .get("frame")
                .and_then(Json::as_u64)
                .ok_or("missing `frame` field")?,
            shown: flag(json, "shown"),
            credit: flag(json, "credit"),
        },
        "refresh" => ViewOp::Refresh,
        "pointer" => ViewOp::Pointer(Pointer {
            kind: pointer_kind(json)?,
            x: number(json, "x")?,
            y: number(json, "y")?,
            modifiers: modifiers(json),
        }),
        "wheel" => ViewOp::Wheel(Wheel {
            x: number(json, "x")?,
            y: number(json, "y")?,
            dx: json.get("dx").and_then(Json::as_f64).unwrap_or(0.0),
            dy: json.get("dy").and_then(Json::as_f64).unwrap_or(0.0),
            modifiers: modifiers(json),
        }),
        "key" => ViewOp::Key(KeyPress {
            key: text(json, "key")?.to_owned(),
            modifiers: modifiers(json),
        }),
        "text" => ViewOp::Text(text(json, "text")?.to_owned()),
        "focus" => ViewOp::Focus(flag(json, "focused")),
        "navigate" => ViewOp::Navigate(text(json, "url")?.to_owned()),
        "history" => ViewOp::History(
            json.get("delta")
                .and_then(Json::as_i64)
                .and_then(|delta| i32::try_from(delta).ok())
                .ok_or("missing `delta` field")?,
        ),
        "reload" => ViewOp::Reload,
        "stop" => ViewOp::Stop,
        "zoom" => ViewOp::Zoom(zoom(json.get("level")).ok_or("`level` must be between 0.3 and 5")?),
        "update" => ViewOp::Update(match json.get("update") {
            Some(update @ Json::Object(_)) => update.clone(),
            _ => return Err("`update` must be a JSON object".to_owned()),
        }),
        "dialog" => ViewOp::Dialog(flag(json, "accept").then(|| {
            json.get("text")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned()
        })),
        "menu" => ViewOp::Menu(
            json.get("item")
                .and_then(Json::as_u64)
                .and_then(|item| u32::try_from(item).ok()),
        ),
        "snapshot" => ViewOp::Snapshot {
            request: json.get("request").and_then(Json::as_u64).unwrap_or(0),
            width: json
                .get("width")
                .and_then(Json::as_u64)
                .and_then(|width| u32::try_from(width).ok())
                .unwrap_or(1280)
                .clamp(64, 4096),
        },
        "freeze" => ViewOp::Freeze,
        "close" => ViewOp::Close,
        other => return Err(format!("unknown op: {other:.40}")),
    })
}

// Restricted to path-safe ASCII characters because view IDs are used in poster filenames.
fn view_id(json: &Json) -> Result<String, String> {
    let view = text(json, "view")?;
    let valid = (1..=64).contains(&view.len())
        && view
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if valid {
        Ok(view.to_owned())
    } else {
        Err(format!("invalid view id: {view:.80}"))
    }
}

fn spec(json: &Json) -> Result<Spec, String> {
    let given = ["chart", "url", "html", "svg", "image"]
        .into_iter()
        .filter(|key| json.get(key).is_some_and(|value| *value != Json::Null))
        .collect::<Vec<_>>();
    let zoom = zoom(json.get("zoom"));
    match given.as_slice() {
        ["chart"] => {
            let chart = match json.get("chart") {
                Some(option @ Json::Object(_)) => Chartable::Option(option.clone()),
                Some(Json::String(source)) => Chartable::Source(source.clone()),
                _ => {
                    return Err(
                        "`chart` must be an ECharts JSON object or JavaScript string".to_owned(),
                    );
                }
            };
            Ok(Spec::Chart {
                chart,
                feed: json.get("feed").and_then(Json::as_str).map(PathBuf::from),
            })
        }
        ["url"] => Ok(Spec::Page {
            url: text(json, "url")?.to_owned(),
            zoom,
        }),
        ["html"] => Ok(Spec::Html {
            html: text(json, "html")?.to_owned(),
            zoom,
        }),
        ["svg"] => Ok(Spec::svg(text(json, "svg")?.to_owned())),
        ["image"] => Ok(Spec::Image {
            path: PathBuf::from(text(json, "image")?),
        }),
        [] => Err("`spec` must include one of: chart, url, html, svg, or image".to_owned()),
        _ => Err(format!(
            "`spec` must specify only one content type, got {}",
            given.join(" and ")
        )),
    }
}

fn frames(json: &Json) -> Result<Frames, String> {
    match json.get("as").and_then(Json::as_str) {
        Some("shm") => Ok(Frames::SharedMemory),
        Some("png") => {
            let limit = match json.get("limit") {
                None | Some(Json::Null) => None,
                Some(limit) => Some(
                    limit
                        .as_u64()
                        .and_then(|limit| usize::try_from(limit).ok())
                        .filter(|&limit| limit > 0)
                        .ok_or("`limit` must be a positive byte count")?,
                ),
            };
            Ok(Frames::Png { limit })
        }
        _ => Err("`as` must be `shm` or `png`".to_owned()),
    }
}

fn cells(json: &Json) -> Result<GridSize, String> {
    let side = |key| {
        json.get(key)
            .and_then(Json::as_u64)
            .and_then(|value| u16::try_from(value).ok())
            .filter(|value| (1..=MAX_CELLS).contains(value))
            .ok_or_else(|| format!("`{key}` must be a cell count from 1 to {MAX_CELLS}"))
    };
    Ok(GridSize::new(side("cols")?, side("rows")?))
}

fn activity(json: &Json) -> Result<Activity, String> {
    match json.as_str() {
        Some("focused") => Ok(Activity::Focused),
        Some("visible") => Ok(Activity::Visible),
        Some("background") => Ok(Activity::Background),
        Some("hidden") => Ok(Activity::Hidden),
        _ => Err("`activity` must be focused, visible, background, or hidden".to_owned()),
    }
}

fn pointer_kind(json: &Json) -> Result<PointerKind, String> {
    let button = || match json.get("button").and_then(Json::as_str) {
        Some("left") | None => Ok(MouseButton::Left),
        Some("middle") => Ok(MouseButton::Middle),
        Some("right") => Ok(MouseButton::Right),
        Some(other) => Err(format!("unknown mouse button: {other:.20}")),
    };
    match text(json, "kind")? {
        "move" => Ok(PointerKind::Move),
        "press" => Ok(PointerKind::Press(button()?)),
        "release" => Ok(PointerKind::Release(button()?)),
        "leave" => Ok(PointerKind::Leave),
        other => Err(format!("unknown pointer kind: {other:.20}")),
    }
}

fn modifiers(json: &Json) -> Modifiers {
    let held = |key, modifier| {
        if flag(json, key) {
            modifier
        } else {
            Modifiers::NONE
        }
    };
    held("shift", Modifiers::SHIFT)
        | held("alt", Modifiers::ALT)
        | held("meta", Modifiers::ALT)
        | held("ctrl", Modifiers::CTRL)
}

fn zoom(json: Option<&Json>) -> Option<f64> {
    json.and_then(Json::as_f64)
        .filter(|level| (0.3..=5.0).contains(level))
}

fn text<'a>(json: &'a Json, key: &str) -> Result<&'a str, String> {
    json.get(key)
        .and_then(Json::as_str)
        .ok_or_else(|| format!("missing `{key}` field"))
}

fn number(json: &Json, key: &str) -> Result<f64, String> {
    json.get(key)
        .and_then(Json::as_f64)
        .filter(|value| value.is_finite())
        .ok_or_else(|| format!("missing `{key}` field"))
}

fn flag(json: &Json, key: &str) -> bool {
    json.get(key).and_then(Json::as_bool).unwrap_or(false)
}

pub(crate) fn parse_color(text: &str) -> Result<Rgba8, String> {
    let hex = text.trim().trim_start_matches('#');
    let channel = |at: usize| u8::from_str_radix(hex.get(at..at + 2).unwrap_or("x"), 16);
    match (hex.len(), channel(0), channel(2), channel(4)) {
        (6, Ok(r), Ok(g), Ok(b)) => Ok(Rgba8::opaque(r, g, b)),
        _ => Err(format!("invalid hex color: {text:.20}")),
    }
}

pub(crate) fn parse_scheme(text: &str) -> Option<ColorScheme> {
    match text {
        "dark" => Some(ColorScheme::Dark),
        "light" => Some(ColorScheme::Light),
        _ => None,
    }
}

pub(crate) fn event<'a>(name: &str, fields: impl IntoIterator<Item = (&'a str, Json)>) -> Json {
    Json::object(std::iter::once(("event", Json::from(name))).chain(fields))
}

/// Whether lowercase `markup` has something like an `onload=` attribute.
fn has_handler(markup: &str) -> bool {
    markup.match_indices("on").any(|(at, _)| {
        let starts_name = markup[..at]
            .ends_with(|before: char| before.is_ascii_whitespace() || "\"'/".contains(before));
        starts_name
            && markup[at..]
                .trim_start_matches(|name: char| name.is_ascii_alphabetic())
                .trim_start()
                .starts_with('=')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_is_still_without_anything_that_could_change_it() {
        let html = |html: &str| Spec::Html {
            html: html.to_owned(),
            zoom: None,
        };
        for still in [
            "<p>hi</p>",
            "<style>p { color: red }</style><p title='x'>Based on 1 = 1, on a line</p>",
            "<table><tr><td>one</td></tr></table>",
        ] {
            assert!(html(still).is_still(), "{still}");
        }
        for moving in [
            "<SCRIPT>draw()</SCRIPT>",
            "<body onload=draw()>",
            "<img src=x\nonerror = 'draw()'>",
            "<img src='x'onerror=draw()>",
            "<svg/onload=draw()>",
            "<style>p { animation: spin 1s }</style>",
            "<link rel=stylesheet href=a.css>",
            "<img loading=lazy src=a.png>",
            "<meta http-equiv=refresh content=1>",
        ] {
            assert!(!html(moving).is_still(), "{moving}");
        }
        assert!(Spec::svg("<svg><rect/></svg>".to_owned()).is_still());
        assert!(!Spec::svg("<svg><rect><animate/></rect></svg>".to_owned()).is_still());
        let page = Spec::Page {
            url: "https://example.com".to_owned(),
            zoom: None,
        };
        assert!(!page.is_still());
    }

    #[test]
    fn views_open_with_what_they_show() {
        let open = parse(
            r#"{"op":"open","view":"tool_1","spec":{"chart":{"series":[]}},"cols":80,"rows":20}"#,
        )
        .unwrap();
        assert_eq!(
            open,
            Request::Open {
                view: "tool_1".to_owned(),
                spec: Spec::Chart {
                    chart: Chartable::Option(Json::object([("series", Json::Array(Vec::new()))])),
                    feed: None,
                },
                cells: GridSize::new(80, 20),
                activity: Activity::Visible,
            }
        );
        let page = parse(
            r#"{"op":"open","view":"v","spec":{"url":"example.com","zoom":1.5},"cols":1,"rows":1,
                "activity":"background"}"#,
        )
        .unwrap();
        assert!(matches!(
            page,
            Request::Open {
                spec: Spec::Page {
                    zoom: Some(1.5),
                    ..
                },
                activity: Activity::Background,
                ..
            }
        ));
        let svg = parse(
            r#"{"op":"open","view":"v","spec":{"svg":"<svg width='8' viewBox='0 0 4 2'/>"},"cols":1,"rows":1}"#,
        );
        assert!(matches!(
            svg,
            Ok(Request::Open { spec: Spec::Svg { ref svg, size }, .. })
                if svg.contains("<svg") && size == SvgSize { width: 8.0, height: 4.0 }
        ));
    }

    #[test]
    fn requests_that_make_no_sense_are_refused() {
        for line in [
            "",
            "[]",
            r#"{"op":"open"}"#,
            r#"{"op":"open","view":"a b","spec":{"url":"x"},"cols":1,"rows":1}"#,
            r#"{"op":"open","view":"v","spec":{},"cols":1,"rows":1}"#,
            r#"{"op":"open","view":"v","spec":{"url":"x","html":"y"},"cols":1,"rows":1}"#,
            r#"{"op":"open","view":"v","spec":{"chart":7},"cols":1,"rows":1}"#,
            r#"{"op":"open","view":"v","spec":{"url":"x"},"cols":0,"rows":1}"#,
            r#"{"op":"open","view":"v","spec":{"url":"x"},"cols":1,"rows":1001}"#,
            r#"{"op":"pointer","view":"v","kind":"wiggle","x":1,"y":1}"#,
            r#"{"op":"update","view":"v","update":[1]}"#,
            r#"{"op":"zoom","view":"v","level":9}"#,
            r#"{"op":"fly","view":"v"}"#,
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn input_comes_in_cells_with_its_modifiers() {
        assert_eq!(
            parse(
                r#"{"op":"pointer","view":"v","kind":"press","button":"right","x":1.5,"y":2,"ctrl":true}"#
            ),
            Ok(Request::View {
                view: "v".to_owned(),
                op: ViewOp::Pointer(Pointer {
                    kind: PointerKind::Press(MouseButton::Right),
                    x: 1.5,
                    y: 2.0,
                    modifiers: Modifiers::CTRL,
                }),
            })
        );
        assert_eq!(
            parse(r#"{"op":"key","view":"v","key":"a","meta":true}"#),
            Ok(Request::View {
                view: "v".to_owned(),
                op: ViewOp::Key(KeyPress {
                    key: "a".to_owned(),
                    modifiers: Modifiers::ALT,
                }),
            })
        );
    }

    #[test]
    fn frames_come_in_shared_memory_or_as_png_files_within_a_limit() {
        assert_eq!(
            parse(r#"{"op":"frames","as":"png","limit":2097152}"#),
            Ok(Request::Frames(Frames::Png {
                limit: Some(2_097_152)
            }))
        );
        assert_eq!(
            parse(r#"{"op":"frames","as":"png"}"#),
            Ok(Request::Frames(Frames::Png { limit: None }))
        );
        assert_eq!(
            parse(r#"{"op":"frames","as":"shm"}"#),
            Ok(Request::Frames(Frames::SharedMemory))
        );
        for line in [
            r#"{"op":"frames"}"#,
            r#"{"op":"frames","as":"jpeg"}"#,
            r#"{"op":"frames","as":"png","limit":0}"#,
            r#"{"op":"frames","as":"png","limit":"2 MiB"}"#,
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn colors_are_hex() {
        assert_eq!(parse_color("#282c34"), Ok(Rgba8::opaque(0x28, 0x2c, 0x34)));
        assert_eq!(parse_color("FBFAF7"), Ok(Rgba8::opaque(0xfb, 0xfa, 0xf7)));
        for bad in ["", "#28", "#28x c34", "black", "#282c34ff"] {
            assert!(parse_color(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn events_lead_with_their_name() {
        let frame = event(
            "frame",
            [("view", Json::from("v")), ("frame", Json::from(3_u64))],
        );
        assert_eq!(
            frame.to_string(),
            r#"{"event":"frame","view":"v","frame":3}"#
        );
    }
}
