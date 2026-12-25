//! Pictures that Slack fetches: `GET /avatars/<file>`, monograms drawn for targets, and uploaded bot icons.

use super::config::is_picture;
use crate::{Error, Result, app::SharedApp, config::Config, http::login, util};
use axum::{
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use image::{DynamicImage, ImageDecoder, ImageFormat, Rgba, RgbaImage, codecs, imageops::FilterType};
use std::{
    collections::{BTreeMap, HashMap},
    io::Cursor,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::UNIX_EPOCH,
};

pub const NEUTRAL: &str = "crabwire.png";
pub const DEFAULT_COLOUR: &str = "#5b6b7a";
const SIDE: u32 = 512;
const MAX_ICON_BYTES: usize = 2 * 1024 * 1024;
const MAX_ICON_SIDE: u32 = 2048;
/// Pictures of people, which only the owner may see.
const PRIVATE_PREFIX: &str = "slack-profile-";

/// Marks that exist without any file: initials and background.
const MARKS: &[(&str, &str, &str)] = &[
    (NEUTRAL, "CW", "#2457d6"),
    ("claude.png", "C", "#c4633f"),
    ("claude-code.png", "CC", "#8f3f22"),
    ("chatgpt.png", "G", "#0f8f70"),
    ("codex.png", "CX", "#1b2430"),
    ("gemini.png", "GE", "#3b6fe0"),
    ("capy.png", "CA", "#7a5236"),
];

/// Strokes of each letter on a grid of 5 by 7 points, as pairs of `x` and `y`; a space starts a new stroke.
const STROKES: &[(char, &str)] = &[
    ('A', "062046 1434"),
    ('B', "06003041423303 3344453606"),
    ('C', "4130100105163645"),
    ('D', "06003041453606"),
    ('E', "40000646 0333"),
    ('F', "400006 0333"),
    ('G', "41301001051636454323"),
    ('H', "0006 4046 0343"),
    ('I', "2026 1030 1636"),
    ('J', "4045361605"),
    ('K', "0006 400346"),
    ('L', "000646"),
    ('M', "0600234046"),
    ('N', "06004640"),
    ('O', "103041453616050110"),
    ('P', "06003041423303"),
    ('Q', "103041453616050110 2446"),
    ('R', "06003041423303 2346"),
    ('S', "413010010213334445361605"),
    ('T', "0040 2026"),
    ('U', "000516364540"),
    ('V', "002640"),
    ('W', "0016223640"),
    ('X', "0046 4006"),
    ('Y', "002340 2326"),
    ('Z', "00400646"),
    ('0', "103041453616050110"),
    ('1', "112026 1636"),
    ('2', "01103041420646"),
    ('3', "0110304142334445361605 1333"),
    ('4', "36300444"),
    ('5', "400003334445361605"),
    ('6', "4130100105163645443303"),
    ('7', "004026"),
    ('8', "103041423313020110 133344453616050413"),
    ('9', "0516364541301001021343"),
];

/// Pictures known by file name.
#[derive(Default)]
pub struct Pictures {
    /// Searched before anything drawn or bundled.
    pub dirs: Vec<PathBuf>,
    /// Monograms of the current targets: initials and background.
    drawn: Mutex<BTreeMap<String, (String, String)>>,
}

/// Where a picture comes from, with a version that changes with its content.
enum Source {
    File(PathBuf, u128),
    Drawn(String, String),
}

impl Source {
    fn version(&self) -> String {
        match self {
            Self::File(_, changed) => changed.to_string(),
            Self::Drawn(text, colour) => util::sha256_hex(format!("{text}|{colour}"))[..12].to_string(),
        }
    }
}

fn file(dir: &Path, name: &str) -> Option<Source> {
    let path = dir.join(name);
    let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file())?;
    let changed = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    Some(Source::File(path, changed))
}

impl Pictures {
    /// Looks into these folders before anything crabwire drew itself.
    pub fn new(dirs: Vec<PathBuf>) -> Self {
        Self { dirs, ..Self::default() }
    }

    fn find(&self, cfg: &Config, name: &str) -> Option<Source> {
        if !is_picture(name) {
            return None;
        }
        let drawn = || {
            let drawn = self.drawn.lock().unwrap_or_else(|e| e.into_inner());
            drawn.get(name).map(|(text, colour)| Source::Drawn(text.clone(), colour.clone()))
        };
        file(&saved_dir(cfg), name)
            .or_else(|| self.dirs.iter().find_map(|dir| file(dir, name)))
            .or_else(drawn)
            .or_else(|| mark(name))
    }

    /// Path of a picture below the public address, `None` when there is no such picture.
    pub fn path(&self, cfg: &Config, name: &str) -> Option<String> {
        self.find(cfg, name).map(|found| format!("/avatars/{name}?v={}", found.version()))
    }

    /// Offers a monogram under a file name.
    pub fn draw(&self, name: &str, title: &str, colour: &str) {
        let mut drawn = self.drawn.lock().unwrap_or_else(|e| e.into_inner());
        drawn.insert(name.into(), (initials(title), colour.into()));
    }

    /// The bytes of a picture and their media type.
    async fn load(&self, cfg: &Config, name: &str) -> Option<(Vec<u8>, &'static str)> {
        let bytes = match self.find(cfg, name)? {
            Source::File(path, _) => tokio::fs::read(path).await.ok()?,
            Source::Drawn(text, colour) => tokio::task::spawn_blocking(move || monogram(&text, &colour)).await.ok()?,
        };
        let media = match name.rsplit('.').next() {
            Some("png") => "image/png",
            Some("gif") => "image/gif",
            Some("webp") => "image/webp",
            _ => "image/jpeg",
        };
        Some((bytes, media))
    }
}

fn saved_dir(cfg: &Config) -> PathBuf {
    cfg.data_dir().join("avatars")
}

fn mark(name: &str) -> Option<Source> {
    let found = MARKS.iter().find(|(file, ..)| *file == name);
    found.map(|(_, text, colour)| Source::Drawn((*text).into(), (*colour).into()))
}

/// `GET /avatars/{file}`. Pictures of people are for the owner only.
pub async fn serve(pictures: &Pictures, app: &SharedApp, name: &str, is_owner: bool) -> Response {
    let private = name.starts_with(PRIVATE_PREFIX);
    let found = if private && !is_owner { None } else { pictures.load(&app.cfg, name).await };
    let Some((bytes, media)) = found else { return StatusCode::NOT_FOUND.into_response() };
    let cache = if private { "private, no-store" } else { "public, max-age=3600" };
    let headers = [
        (header::CONTENT_TYPE, media),
        (header::CACHE_CONTROL, cache),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox"),
    ];
    (headers, bytes).into_response()
}

/// Signed-in owner of a request, for pictures that are not public.
pub async fn owner_of(app: &SharedApp, headers: &HeaderMap) -> Option<login::Owner> {
    use axum::extract::FromRequestParts;
    let mut request = axum::http::Request::get("/").body(()).ok()?;
    *request.headers_mut() = headers.clone();
    login::Owner::from_request_parts(&mut request.into_parts().0, app).await.ok()
}

/// First letters of the first two words.
fn initials(title: &str) -> String {
    let words = title.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty());
    words.filter_map(|w| w.chars().next()).take(2).flat_map(char::to_uppercase).collect()
}

fn colour(text: &str) -> [u8; 3] {
    let parse = |text: &str| -> Option<[u8; 3]> { hex::decode(text.strip_prefix('#')?).ok()?.try_into().ok() };
    parse(text).or_else(|| parse(DEFAULT_COLOUR)).unwrap_or_default()
}

/// Initials in white on a rounded square, as PNG.
fn monogram(text: &str, background: &str) -> Vec<u8> {
    type Cache = Mutex<HashMap<(String, String), Vec<u8>>>;
    static DRAWN: LazyLock<Cache> = LazyLock::new(Default::default);
    let key = (text.to_string(), background.to_string());
    let cache = || DRAWN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(png) = cache().get(&key) {
        return png.clone();
    }
    let png = png(&render(text, colour(background))).unwrap_or_default();
    cache().insert(key, png.clone());
    png
}

type Point = (f32, f32);

fn render(text: &str, [r, g, b]: [u8; 3]) -> RgbaImage {
    let glyphs: Vec<&str> =
        text.chars().filter_map(|c| STROKES.iter().find(|(l, _)| *l == c)).map(|(_, s)| *s).take(2).collect();
    let unit = if glyphs.len() > 1 { 34.0 } else { 46.0 };
    let pen = unit * 0.42;
    let width = unit * (glyphs.len() as f32 * 4.0 + glyphs.len().saturating_sub(1) as f32 * 1.6);
    let half = SIDE as f32 / 2.0;
    let (left, top) = (half - width / 2.0, half - unit * 3.0);
    let mut lines: Vec<(Point, Point)> = vec![];
    for (i, glyph) in glyphs.iter().enumerate() {
        let at = |pair: &[u8; 2]| {
            let grid = |digit: u8| f32::from(digit - b'0') * unit;
            (left + i as f32 * unit * 5.6 + grid(pair[0]), top + grid(pair[1]))
        };
        for stroke in glyph.split(' ') {
            let points: Vec<Point> = stroke.as_bytes().as_chunks::<2>().0.iter().map(at).collect();
            lines.extend(points.windows(2).map(|w| (w[0], w[1])));
        }
    }
    if lines.is_empty() {
        lines.push(((half, half), (half, half)));
    }
    RgbaImage::from_fn(SIDE, SIDE, |x, y| {
        let p = (x as f32 + 0.5, y as f32 + 0.5);
        let ink = lines.iter().map(|(a, b)| distance(p, *a, *b)).fold(f32::MAX, f32::min);
        let ink = (pen + 0.5 - ink).clamp(0.0, 1.0);
        let corner = half * 0.44;
        let outside = |v: f32| ((v - half).abs() - (half - corner)).max(0.0);
        let edge = (corner + 0.5 - outside(p.0).hypot(outside(p.1))).clamp(0.0, 1.0);
        let mix = |c: u8| (f32::from(c) + (255.0 - f32::from(c)) * ink) as u8;
        Rgba([mix(r), mix(g), mix(b), (edge * 255.0) as u8])
    })
}

fn distance(p: Point, a: Point, b: Point) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length = dx * dx + dy * dy;
    let t = if length > 0.0 { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length).clamp(0.0, 1.0) } else { 0.0 };
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

fn png(picture: &RgbaImage) -> Option<Vec<u8>> {
    let mut out = Cursor::new(vec![]);
    picture.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

fn bad_icon(why: &str) -> Error {
    Error::new(400, "invalid_icon", format!("Use another picture: {why}."))
}

/// Checks an uploaded icon and returns it as a square PNG with its file name.
pub fn icon(bytes: &[u8]) -> Result<(String, Vec<u8>)> {
    let unreadable = |_| bad_icon("this one cannot be read");
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
        return Err(bad_icon("it may have at most 2 MiB"));
    }
    let picture = match image::guess_format(bytes) {
        Ok(ImageFormat::Png) => {
            let decoder = codecs::png::PngDecoder::new(Cursor::new(bytes)).map_err(unreadable)?;
            decode(decoder.is_apng().map_err(unreadable)?, decoder)
        }
        Ok(ImageFormat::WebP) => {
            let decoder = codecs::webp::WebPDecoder::new(Cursor::new(bytes)).map_err(unreadable)?;
            decode(decoder.has_animation(), decoder)
        }
        Ok(ImageFormat::Jpeg) => decode(false, codecs::jpeg::JpegDecoder::new(Cursor::new(bytes)).map_err(unreadable)?),
        _ => Err(bad_icon("it must be PNG, JPEG or WebP")),
    }?;
    let square = picture.resize_to_fill(SIDE, SIDE, FilterType::Lanczos3).into_rgba8();
    let png = png(&square).ok_or_else(|| bad_icon("this one cannot be converted"))?;
    Ok((format!("bot-{}.png", &util::sha256_hex(&png)[..48]), png))
}

fn decode(animated: bool, decoder: impl ImageDecoder) -> Result<DynamicImage> {
    let (width, height) = decoder.dimensions();
    if animated {
        return Err(bad_icon("it must not be animated"));
    }
    if width.max(height) > MAX_ICON_SIDE || width.min(height) == 0 {
        return Err(bad_icon("each side may have at most 2048 pixels"));
    }
    DynamicImage::from_decoder(decoder).map_err(|_| bad_icon("this one cannot be read"))
}

pub fn save_icon(cfg: &Config, name: &str, png: &[u8]) -> std::io::Result<()> {
    let dir = saved_dir(cfg);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(name), png)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(vec![]);
        DynamicImage::new_rgb8(width, height).write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    #[test]
    fn icons_become_square_png_files() {
        for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
            let (name, png) = icon(&encoded(40, 90, format)).unwrap();
            assert!(name.len() == 56 && name.starts_with("bot-") && is_picture(&name), "{name}");
            let back = image::load_from_memory_with_format(&png, ImageFormat::Png).unwrap();
            assert_eq!((back.width(), back.height()), (512, 512));
        }
        for wrong in [vec![], b"GIF89a....".to_vec(), encoded(2049, 4, ImageFormat::Png), vec![0; 2 * 1024 * 1024 + 1]]
        {
            assert_eq!(icon(&wrong).unwrap_err().code, "invalid_icon");
        }
    }

    #[test]
    fn monograms_have_letters_and_round_corners() {
        assert_eq!((initials("Blue Heron two"), initials("ops"), initials("")), ("BH".into(), "O".into(), "".into()));
        let picture = render("BH", colour(DEFAULT_COLOUR));
        assert_eq!(picture.get_pixel(0, 0)[3], 0);
        assert_eq!(picture.get_pixel(256, 20), &Rgba([0x5b, 0x6b, 0x7a, 255]));
        assert!(picture.pixels().filter(|p| p[0] == 255).count() > 5000);
        for (letter, strokes) in STROKES {
            let ok = strokes.split(' ').all(|s| s.len() % 2 == 0 && s.bytes().all(|b| (b'0'..=b'6').contains(&b)));
            assert!(ok, "{letter}");
        }
    }
}
