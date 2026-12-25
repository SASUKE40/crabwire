//! Pictures: the creature each preset agent shows, files the owner put into `<data dir>/avatars`, and uploaded bot
//! icons. Served at `GET /avatars/<file>`.

use crate::{Error, Result, app::SharedApp, http::guard, util};
use axum::{
    Router,
    body::Bytes,
    extract::{Request, State},
    http::{HeaderName, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, Rgba, RgbaImage,
    codecs::{jpeg::JpegDecoder, png::PngDecoder, webp::WebPDecoder},
    imageops::FilterType,
};
use regex::Regex;
use std::{
    collections::HashMap,
    io::Cursor,
    path::PathBuf,
    sync::{LazyLock, Mutex, PoisonError},
    time::UNIX_EPOCH,
};

/// The neutral picture, for bots without one of their own.
pub const NEUTRAL: &str = "crabwire.png";
/// Pictures of people, which only the owner may see.
const PRIVATE: &str = "slack-profile-";
/// Side of a drawn picture in pixels.
const SIDE: u32 = 256;
const ICON_SIDE: u32 = 512;
const ICON_MAX_SIDE: u32 = 2048;
const ICON_MAX_BYTES: usize = 2 * 1024 * 1024;

// ---- Drawings ----

type Colour = u32;

/// Shapes on a canvas of 100 by 100.
#[derive(Debug, Clone, Copy)]
enum Shape {
    /// Centre and radii.
    Oval(f32, f32, f32, f32),
    /// Two ends and half the width.
    Bar(f32, f32, f32, f32, f32),
    /// Three corners.
    Tri(f32, f32, f32, f32, f32, f32),
}
use Shape::{Bar, Oval, Tri};

#[derive(Debug)]
struct Drawing {
    name: &'static str,
    ground: Colour,
    /// Painted in this order.
    shapes: &'static [(Colour, Shape)],
}

const INK: Colour = 0x1c2330;
const WHITE: Colour = 0xffffff;

const DRAWINGS: &[Drawing] = &[
    // A crab.
    Drawing {
        name: "crabwire",
        ground: 0x17324d,
        shapes: &[
            (0xd9512c, Bar(30.0, 66.0, 16.0, 78.0, 2.6)),
            (0xd9512c, Bar(36.0, 72.0, 26.0, 86.0, 2.6)),
            (0xd9512c, Bar(70.0, 66.0, 84.0, 78.0, 2.6)),
            (0xd9512c, Bar(64.0, 72.0, 74.0, 86.0, 2.6)),
            (0xd9512c, Bar(28.0, 56.0, 18.0, 40.0, 3.4)),
            (0xd9512c, Bar(72.0, 56.0, 82.0, 40.0, 3.4)),
            (0xf26b3f, Oval(18.0, 30.0, 11.0, 12.0)),
            (0xf26b3f, Oval(82.0, 30.0, 11.0, 12.0)),
            (0x17324d, Tri(18.0, 31.0, 11.0, 14.0, 25.0, 14.0)),
            (0x17324d, Tri(82.0, 31.0, 75.0, 14.0, 89.0, 14.0)),
            (0xf26b3f, Bar(41.0, 50.0, 40.0, 36.0, 2.2)),
            (0xf26b3f, Bar(59.0, 50.0, 60.0, 36.0, 2.2)),
            (0xf26b3f, Oval(50.0, 61.0, 28.0, 19.0)),
            (WHITE, Oval(40.0, 34.0, 6.5, 6.5)),
            (WHITE, Oval(60.0, 34.0, 6.5, 6.5)),
            (INK, Oval(41.0, 35.0, 3.0, 3.0)),
            (INK, Oval(59.0, 35.0, 3.0, 3.0)),
            (0x9c3216, Bar(43.0, 66.0, 50.0, 69.0, 1.4)),
            (0x9c3216, Bar(50.0, 69.0, 57.0, 66.0, 1.4)),
        ],
    },
    // A fox.
    Drawing {
        name: "claude",
        ground: 0xf3dcc0,
        shapes: &[
            (0xc96a2b, Tri(20.0, 14.0, 22.0, 54.0, 50.0, 38.0)),
            (0xc96a2b, Tri(80.0, 14.0, 78.0, 54.0, 50.0, 38.0)),
            (0x5a2c14, Tri(26.0, 25.0, 27.0, 44.0, 40.0, 37.0)),
            (0x5a2c14, Tri(74.0, 25.0, 73.0, 44.0, 60.0, 37.0)),
            (0xc96a2b, Oval(50.0, 52.0, 30.0, 22.0)),
            (WHITE, Oval(35.0, 62.0, 14.0, 11.0)),
            (WHITE, Oval(65.0, 62.0, 14.0, 11.0)),
            (WHITE, Tri(26.0, 66.0, 74.0, 66.0, 50.0, 88.0)),
            (0xc96a2b, Tri(38.0, 48.0, 62.0, 48.0, 50.0, 80.0)),
            (INK, Oval(38.0, 53.0, 3.6, 4.4)),
            (INK, Oval(62.0, 53.0, 3.6, 4.4)),
            (INK, Oval(50.0, 82.0, 5.0, 4.0)),
        ],
    },
    // A beaver.
    Drawing {
        name: "claude-code",
        ground: 0x2f5d50,
        shapes: &[
            (0x6b3f22, Oval(27.0, 30.0, 9.0, 9.0)),
            (0x6b3f22, Oval(73.0, 30.0, 9.0, 9.0)),
            (0xd9a066, Oval(27.0, 31.0, 4.5, 4.5)),
            (0xd9a066, Oval(73.0, 31.0, 4.5, 4.5)),
            (0x8a5430, Oval(50.0, 50.0, 31.0, 29.0)),
            (WHITE, Bar(47.0, 76.0, 47.0, 84.0, 2.8)),
            (WHITE, Bar(53.0, 76.0, 53.0, 84.0, 2.8)),
            (0xe8c190, Oval(41.0, 66.0, 12.0, 10.0)),
            (0xe8c190, Oval(59.0, 66.0, 12.0, 10.0)),
            (INK, Oval(50.0, 58.0, 7.0, 5.0)),
            (INK, Oval(37.0, 44.0, 3.8, 4.4)),
            (INK, Oval(63.0, 44.0, 3.8, 4.4)),
        ],
    },
    // A parrot.
    Drawing {
        name: "chatgpt",
        ground: 0xffe2a8,
        shapes: &[
            (0x1f8a5b, Bar(46.0, 18.0, 38.0, 8.0, 3.0)),
            (0x1f8a5b, Bar(50.0, 18.0, 50.0, 6.0, 3.0)),
            (0x1f8a5b, Bar(54.0, 18.0, 62.0, 8.0, 3.0)),
            (0x2ba36c, Oval(50.0, 58.0, 30.0, 42.0)),
            (0xf5f0dc, Oval(37.0, 42.0, 11.0, 12.0)),
            (0xf5f0dc, Oval(63.0, 42.0, 11.0, 12.0)),
            (INK, Oval(39.0, 42.0, 4.2, 4.8)),
            (INK, Oval(61.0, 42.0, 4.2, 4.8)),
            (0xe2483d, Oval(50.0, 80.0, 16.0, 16.0)),
            (0xf08a24, Tri(39.0, 50.0, 61.0, 50.0, 50.0, 72.0)),
            (0xf08a24, Oval(50.0, 51.0, 11.0, 6.0)),
        ],
    },
    // An octopus.
    Drawing {
        name: "codex",
        ground: 0x1f2a44,
        shapes: &[
            (0x8f7be8, Bar(28.0, 58.0, 14.0, 74.0, 5.0)),
            (0x8f7be8, Bar(37.0, 62.0, 30.0, 84.0, 5.0)),
            (0x8f7be8, Bar(50.0, 64.0, 50.0, 88.0, 5.0)),
            (0x8f7be8, Bar(63.0, 62.0, 70.0, 84.0, 5.0)),
            (0x8f7be8, Bar(72.0, 58.0, 86.0, 74.0, 5.0)),
            (0xa996f5, Oval(50.0, 42.0, 28.0, 27.0)),
            (WHITE, Oval(40.0, 46.0, 7.0, 8.0)),
            (WHITE, Oval(60.0, 46.0, 7.0, 8.0)),
            (INK, Oval(41.0, 47.0, 3.4, 4.2)),
            (INK, Oval(59.0, 47.0, 3.4, 4.2)),
            (0xc9bcff, Oval(38.0, 26.0, 5.0, 3.4)),
        ],
    },
    // A cat.
    Drawing {
        name: "cursor",
        ground: 0xbfd9ea,
        shapes: &[
            (0x3b4252, Tri(22.0, 14.0, 22.0, 50.0, 48.0, 34.0)),
            (0x3b4252, Tri(78.0, 14.0, 78.0, 50.0, 52.0, 34.0)),
            (0xe79aa6, Tri(27.0, 24.0, 27.0, 40.0, 39.0, 33.0)),
            (0xe79aa6, Tri(73.0, 24.0, 73.0, 40.0, 61.0, 33.0)),
            (0x3b4252, Oval(50.0, 56.0, 32.0, 28.0)),
            (0xc6e26a, Oval(37.0, 52.0, 7.0, 7.5)),
            (0xc6e26a, Oval(63.0, 52.0, 7.0, 7.5)),
            (INK, Oval(37.0, 52.0, 2.2, 6.0)),
            (INK, Oval(63.0, 52.0, 2.2, 6.0)),
            (0xe79aa6, Tri(45.0, 63.0, 55.0, 63.0, 50.0, 69.0)),
            (WHITE, Bar(38.0, 68.0, 16.0, 64.0, 0.9)),
            (WHITE, Bar(38.0, 72.0, 17.0, 74.0, 0.9)),
            (WHITE, Bar(62.0, 68.0, 84.0, 64.0, 0.9)),
            (WHITE, Bar(62.0, 72.0, 83.0, 74.0, 0.9)),
        ],
    },
    // A turtle.
    Drawing {
        name: "dsh",
        ground: 0xf6d7d0,
        shapes: &[
            (0x6fae5c, Oval(26.0, 74.0, 9.0, 7.0)),
            (0x6fae5c, Oval(60.0, 74.0, 9.0, 7.0)),
            (0x6fae5c, Tri(10.0, 70.0, 22.0, 60.0, 24.0, 70.0)),
            (0x6fae5c, Bar(66.0, 62.0, 78.0, 48.0, 6.5)),
            (0x6fae5c, Oval(80.0, 42.0, 11.0, 10.0)),
            (0x2f6b46, Oval(44.0, 54.0, 30.0, 23.0)),
            (0xf6d7d0, Bar(10.0, 86.0, 90.0, 86.0, 5.0)),
            (0x4c9162, Oval(44.0, 46.0, 9.0, 8.0)),
            (0x4c9162, Oval(27.0, 55.0, 6.5, 7.0)),
            (0x4c9162, Oval(61.0, 55.0, 6.5, 7.0)),
            (0x4c9162, Oval(44.0, 65.0, 9.0, 6.0)),
            (INK, Oval(83.0, 40.0, 2.4, 2.8)),
            (INK, Bar(82.0, 47.0, 87.0, 46.0, 0.9)),
        ],
    },
    // A butterfly.
    Drawing {
        name: "gemini",
        ground: 0x24345c,
        shapes: &[
            (0xf2a33c, Oval(29.0, 36.0, 20.0, 19.0)),
            (0xf2a33c, Oval(71.0, 36.0, 20.0, 19.0)),
            (0xe5674b, Oval(33.0, 67.0, 15.0, 16.0)),
            (0xe5674b, Oval(67.0, 67.0, 15.0, 16.0)),
            (0xffe3b0, Oval(27.0, 35.0, 8.0, 8.0)),
            (0xffe3b0, Oval(73.0, 35.0, 8.0, 8.0)),
            (0xffc9b8, Oval(33.0, 69.0, 5.5, 6.0)),
            (0xffc9b8, Oval(67.0, 69.0, 5.5, 6.0)),
            (WHITE, Bar(49.0, 28.0, 41.0, 14.0, 1.2)),
            (WHITE, Bar(51.0, 28.0, 59.0, 14.0, 1.2)),
            (WHITE, Bar(50.0, 32.0, 50.0, 78.0, 4.4)),
        ],
    },
    // A frog.
    Drawing {
        name: "grok",
        ground: 0xe9e4f5,
        shapes: &[
            (0x4f9a4a, Oval(30.0, 34.0, 13.0, 13.0)),
            (0x4f9a4a, Oval(70.0, 34.0, 13.0, 13.0)),
            (0x5fb257, Oval(50.0, 58.0, 36.0, 26.0)),
            (WHITE, Oval(30.0, 33.0, 8.0, 8.0)),
            (WHITE, Oval(70.0, 33.0, 8.0, 8.0)),
            (INK, Oval(31.0, 34.0, 4.0, 4.0)),
            (INK, Oval(69.0, 34.0, 4.0, 4.0)),
            (0x2f6630, Bar(32.0, 62.0, 42.0, 68.0, 1.6)),
            (0x2f6630, Bar(42.0, 68.0, 58.0, 68.0, 1.6)),
            (0x2f6630, Bar(58.0, 68.0, 68.0, 62.0, 1.6)),
            (0xf0a3a3, Oval(24.0, 60.0, 4.5, 3.4)),
            (0xf0a3a3, Oval(76.0, 60.0, 4.5, 3.4)),
        ],
    },
    // A songbird.
    Drawing {
        name: "muse",
        ground: 0xcfe8dc,
        shapes: &[
            (0x2f5fa8, Tri(8.0, 44.0, 14.0, 62.0, 40.0, 60.0)),
            (0x3f78c9, Oval(48.0, 58.0, 27.0, 22.0)),
            (0xf4a261, Oval(56.0, 66.0, 17.0, 14.0)),
            (0x3f78c9, Oval(66.0, 38.0, 17.0, 16.0)),
            (0xf2b632, Tri(80.0, 34.0, 80.0, 44.0, 95.0, 40.0)),
            (INK, Oval(71.0, 35.0, 3.0, 3.4)),
            (0x2f5fa8, Oval(38.0, 55.0, 15.0, 9.0)),
            (0x7a4b2a, Bar(48.0, 79.0, 46.0, 90.0, 1.3)),
            (0x7a4b2a, Bar(57.0, 79.0, 57.0, 90.0, 1.3)),
        ],
    },
    // A bee.
    Drawing {
        name: "capy",
        ground: 0x7fb7d9,
        shapes: &[
            (0xeaf6ff, Oval(36.0, 32.0, 13.0, 18.0)),
            (0xeaf6ff, Oval(58.0, 30.0, 13.0, 18.0)),
            (0x2b2320, Tri(10.0, 60.0, 24.0, 54.0, 24.0, 66.0)),
            (0xf6c431, Oval(48.0, 60.0, 30.0, 20.0)),
            (0x2b2320, Bar(36.0, 45.0, 36.0, 75.0, 3.4)),
            (0x2b2320, Bar(51.0, 44.0, 51.0, 76.0, 3.4)),
            (0xf6c431, Oval(74.0, 56.0, 15.0, 15.0)),
            (0x2b2320, Bar(76.0, 42.0, 80.0, 30.0, 1.3)),
            (0x2b2320, Bar(82.0, 44.0, 90.0, 34.0, 1.3)),
            (0x2b2320, Oval(78.0, 54.0, 3.0, 3.6)),
            (0x2b2320, Bar(77.0, 63.0, 83.0, 61.0, 1.1)),
        ],
    },
];

impl Shape {
    /// Distance from a point to the edge, negative inside. Close enough near the edge, where it matters.
    fn distance(self, x: f32, y: f32) -> f32 {
        match self {
            Oval(cx, cy, rx, ry) => {
                let (dx, dy) = ((x - cx) / rx, (y - cy) / ry);
                let slope = (dx / rx).hypot(dy / ry);
                let level = dx.hypot(dy);
                if slope == 0.0 { -rx.min(ry) } else { level * (level - 1.0) / slope }
            }
            Bar(ax, ay, bx, by, half) => to_segment((x, y), (ax, ay), (bx, by)) - half,
            Tri(ax, ay, bx, by, cx, cy) => {
                let corners = [(ax, ay), (bx, by), (cx, cy)];
                let sides = [(corners[0], corners[1]), (corners[1], corners[2]), (corners[2], corners[0])];
                let edge = sides.iter().map(|(a, b)| to_segment((x, y), *a, *b)).fold(f32::MAX, f32::min);
                let turns = sides.map(|((ax, ay), (bx, by))| (bx - ax) * (y - ay) - (by - ay) * (x - ax));
                let inside = turns.iter().all(|t| *t >= 0.0) || turns.iter().all(|t| *t <= 0.0);
                if inside { -edge } else { edge }
            }
        }
    }
}

fn to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length = dx * dx + dy * dy;
    let t = if length > 0.0 { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length).clamp(0.0, 1.0) } else { 0.0 };
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

impl Drawing {
    fn render(&self) -> RgbaImage {
        let scale = 100.0 / SIDE as f32;
        RgbaImage::from_fn(SIDE, SIDE, |x, y| {
            let (x, y) = ((x as f32 + 0.5) * scale, (y as f32 + 0.5) * scale);
            let cover = |distance: f32| (0.5 - distance / scale).clamp(0.0, 1.0);
            let mut pixel = channels(self.ground);
            for (colour, shape) in self.shapes {
                let part = cover(shape.distance(x, y));
                for (now, new) in pixel.iter_mut().zip(channels(*colour)) {
                    *now += (new - *now) * part;
                }
            }
            // The corners are round.
            let outside = |v: f32| ((v - 50.0).abs() - 28.0).max(0.0);
            let alpha = cover(outside(x).hypot(outside(y)) - 22.0) * 255.0;
            let [r, g, b] = pixel.map(|c| c.round() as u8);
            Rgba([r, g, b, alpha.round() as u8])
        })
    }
}

fn channels(colour: Colour) -> [f32; 3] {
    [16, 8, 0].map(|shift| f32::from((colour >> shift) as u8))
}

fn png(picture: &RgbaImage) -> Result<Vec<u8>> {
    let mut out = Cursor::new(vec![]);
    picture.write_to(&mut out, ImageFormat::Png).map_err(|e| Error::internal(format!("picture not written: {e}")))?;
    Ok(out.into_inner())
}

fn drawing(file: &str) -> Option<&'static Drawing> {
    let name = file.strip_suffix(".png")?;
    DRAWINGS.iter().find(|d| d.name == name)
}

/// Changes when any drawing does.
static DRAWINGS_VERSION: LazyLock<String> =
    LazyLock::new(|| util::sha256_hex(format!("{SIDE} {DRAWINGS:?}"))[..16].to_string());

/// The PNG of a drawing. Each is rendered once.
fn drawn(drawing: &'static Drawing) -> Result<Bytes> {
    static DONE: LazyLock<Mutex<HashMap<&'static str, Bytes>>> = LazyLock::new(Default::default);
    let done = || DONE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(png) = done().get(drawing.name) {
        return Ok(png.clone());
    }
    let made = Bytes::from(png(&drawing.render())?);
    done().insert(drawing.name, made.clone());
    Ok(made)
}

// ---- Lookup ----

/// Where a picture comes from.
enum Source {
    File(PathBuf, u128),
    Drawn(&'static Drawing),
}

/// Media type of a plain picture file name; `None` for anything else.
fn media_type(file: &str) -> Option<&'static str> {
    static NAME: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9_.-]{0,99}\.(png|jpe?g|gif|webp)\z").ok());
    Some(match NAME.as_ref()?.captures(file)?.get(1)?.as_str() {
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "image/jpeg",
    })
}

fn find(app: &SharedApp, file: &str) -> Option<Source> {
    media_type(file)?;
    let own = || {
        let path = app.cfg.data_dir().join("avatars").join(file);
        let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file())?;
        let changed = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
        Some(Source::File(path, changed))
    };
    own().or_else(|| drawing(file).map(Source::Drawn))
}

/// Path of a picture with a version that changes with its content. `None` when there is no such picture.
pub fn path(app: &SharedApp, file: &str) -> Option<String> {
    Some(match find(app, file)? {
        Source::File(_, changed) => format!("/avatars/{file}?v={changed}"),
        Source::Drawn(_) => format!("/avatars/{file}?v={}", *DRAWINGS_VERSION),
    })
}

/// Picture of an agent: file name and path.
pub fn of_agent(app: &SharedApp, agent: &str) -> Option<(String, String)> {
    let file = format!("{agent}.png");
    let path = path(app, &file)?;
    Some((file, path))
}

/// Media type and bytes of a picture.
pub async fn load(app: &SharedApp, file: &str) -> Result<Option<(&'static str, Bytes)>> {
    let Some(media) = media_type(file) else { return Ok(None) };
    Ok(match find(app, file) {
        None => None,
        Some(Source::File(path, _)) => match tokio::fs::read(path).await {
            Ok(bytes) => Some((media, bytes.into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        },
        Some(Source::Drawn(drawing)) => {
            let made = tokio::task::spawn_blocking(move || drawn(drawing)).await;
            Some((media, made.map_err(|e| Error::internal(format!("picture task: {e}")))??))
        }
    })
}

// ---- HTTP ----

/// Serves `GET /avatars/<file>`. A block may serve pictures of its own there: what it does not have is looked up here.
/// This is a layer and no route, because two routes for one path cannot be merged.
pub fn layer(app: SharedApp, router: Router<SharedApp>) -> Router<SharedApp> {
    router.layer(middleware::from_fn_with_state(app, serve))
}

async fn serve(State(app): State<SharedApp>, req: Request, next: Next) -> Response {
    let read = matches!(*req.method(), Method::GET | Method::HEAD);
    let Some(file) = req.uri().path().strip_prefix("/avatars/").filter(|_| read).map(str::to_string) else {
        return next.run(req).await;
    };
    let private = file.starts_with(PRIVATE);
    let (parts, body) = req.into_parts();
    let asked = parts.clone();
    let answer = next.run(Request::from_parts(parts, body)).await;
    if answer.status() != StatusCode::NOT_FOUND || (private && guard::page_owner(&app, &asked).await.is_none()) {
        return answer;
    }
    match load(&app, &file).await {
        Ok(Some((media, bytes))) => picture(media, bytes, private),
        Ok(None) => answer,
        Err(e) => e.into_response(),
    }
}

/// Answer with a picture. A private one stays out of caches.
pub fn picture(media: &'static str, bytes: impl Into<Bytes>, private: bool) -> Response {
    let headers: [(HeaderName, &str); 4] = [
        (header::CONTENT_TYPE, media),
        (header::CACHE_CONTROL, if private { "private, no-store" } else { "public, max-age=3600" }),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox"),
    ];
    (headers, bytes.into()).into_response()
}

// ---- Uploaded icons ----

/// Checks an icon the owner uploaded, a still PNG, JPEG or WebP, and returns it as a square PNG.
pub fn icon(bytes: &[u8]) -> Result<Vec<u8>> {
    let bad = |why: &str| Error::new(400, "invalid_icon", format!("Use another picture: {why}."));
    let unreadable = |_| bad("this one cannot be read");
    if bytes.is_empty() || bytes.len() > ICON_MAX_BYTES {
        return Err(bad("it can have at most 2 MiB"));
    }
    let read = || Cursor::new(bytes);
    let still = |decoder: DynamicDecoder, moves: bool| {
        let (width, height) = decoder.dimensions();
        if moves {
            return Err(bad("this one moves"));
        }
        if width.max(height) > ICON_MAX_SIDE {
            return Err(bad("it can be at most 2048 pixels wide and high"));
        }
        DynamicImage::from_decoder(decoder).map_err(unreadable)
    };
    let picture = match image::guess_format(bytes) {
        Ok(ImageFormat::Png) => {
            let decoder = PngDecoder::new(read()).map_err(unreadable)?;
            let moves = decoder.is_apng().map_err(unreadable)?;
            still(Box::new(decoder), moves)
        }
        Ok(ImageFormat::WebP) => {
            let decoder = WebPDecoder::new(read()).map_err(unreadable)?;
            let moves = decoder.has_animation();
            still(Box::new(decoder), moves)
        }
        Ok(ImageFormat::Jpeg) => still(Box::new(JpegDecoder::new(read()).map_err(unreadable)?), false),
        _ => Err(bad("it must be PNG, JPEG or WebP")),
    }?;
    // Cut before scaling: a long narrow picture would grow very large otherwise.
    let side = picture.width().min(picture.height());
    let (left, top) = ((picture.width() - side) / 2, (picture.height() - side) / 2);
    png(&picture.crop_imm(left, top, side, side).resize_exact(ICON_SIDE, ICON_SIDE, FilterType::Lanczos3).into_rgba8())
}

type DynamicDecoder<'a> = Box<dyn ImageDecoder + 'a>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::App,
        config::test_config,
        http::api::system::testing::{Console, Got, raw},
    };
    use serde_json::json;

    fn app() -> (SharedApp, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("avatars")).unwrap();
        (App::for_tests(test_config(json!({"data_dir": dir.path()}))), dir)
    }

    async fn get(router: &Router, path: &str) -> Got {
        raw(router, Request::get(path).body(Default::default()).unwrap()).await
    }

    #[test]
    fn drawings_are_small_and_all_different() {
        let made: Vec<_> = DRAWINGS.iter().map(|d| drawn(d).unwrap()).collect();
        for (n, png) in made.iter().enumerate() {
            let read = image::load_from_memory(png).unwrap();
            assert_eq!((read.width(), read.height()), (SIDE, SIDE));
            assert!(png.len() < 40_000, "{} has {} bytes", DRAWINGS[n].name, png.len());
            assert!(!made[..n].contains(png));
        }
    }

    #[tokio::test]
    async fn pictures_are_served_with_a_version() {
        let (app, dir) = app();
        let (file, path) = of_agent(&app, "codex").unwrap();
        assert_eq!(file, "codex.png");
        assert!(path.starts_with("/avatars/codex.png?v="), "{path}");
        assert!(of_agent(&app, "goose").is_none() && of_agent(&app, "../codex").is_none());
        let router = crate::http::router(app.clone());
        let got = get(&router, &path).await;
        assert_eq!((got.status, &got.headers["content-type"]), (200, &"image/png".parse().unwrap()));
        assert_eq!(got.headers["cache-control"], "public, max-age=3600");
        for none in ["/avatars/goose.png", "/avatars/codex.svg", "/avatars/..%2Fseal.key", "/avatars/"] {
            assert_eq!(get(&router, none).await.status, 404, "{none}");
        }

        std::fs::write(dir.path().join("avatars/codex.png"), b"mine").unwrap();
        assert_ne!(of_agent(&app, "codex").unwrap().1, path);
        assert_eq!(get(&router, "/avatars/codex.png").await.text, "mine");
    }

    #[tokio::test]
    async fn pictures_of_people_are_for_the_owner() {
        let (app, dir) = app();
        std::fs::write(dir.path().join("avatars/slack-profile-U1.png"), b"face").unwrap();
        let console = Console::new(&app).await;
        let path = "/avatars/slack-profile-U1.png";
        assert_eq!(get(&console.router, path).await.status, 404);
        let cookie = console.request("GET", "").body(()).unwrap().headers()["cookie"].clone();
        let request = Request::get(path).header("cookie", cookie).body(Default::default()).unwrap();
        let got = raw(&console.router, request).await;
        assert_eq!((got.status, got.text.as_str()), (200, "face"));
        assert_eq!(got.headers["cache-control"], "private, no-store");
    }

    #[test]
    fn icons_become_square_pngs() {
        let encoded = |w, h, format| {
            let mut out = Cursor::new(vec![]);
            image::RgbImage::new(w, h).write_to(&mut out, format).unwrap();
            out.into_inner()
        };
        for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
            let made = image::load_from_memory(&icon(&encoded(300, 20, format)).unwrap()).unwrap();
            assert_eq!((made.width(), made.height()), (ICON_SIDE, ICON_SIDE));
        }
        let bad = [
            vec![],
            b"text".to_vec(),
            encoded(8, 8, ImageFormat::Gif),
            encoded(ICON_MAX_SIDE + 1, 1, ImageFormat::Png),
            encoded(8, 8, ImageFormat::Png)[..40].to_vec(),
            vec![0; ICON_MAX_BYTES + 1],
        ];
        assert!(bad.iter().all(|b| icon(b).is_err_and(|e| (e.status, e.code) == (400, "invalid_icon"))));
    }
}
