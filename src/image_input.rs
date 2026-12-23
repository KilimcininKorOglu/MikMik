use std::borrow::Cow;
use std::io::Cursor;

use base64::Engine as _;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, RgbaImage};
use serde_json::{json, Value};

mod jpeg;
mod vp8;

const BYTE_BUDGET: usize = 512_000;
/// Bun.Image's default `maxPixels` (Sharp's `0x3FFF * 0x3FFF`): a decode of
/// a larger image fails with `ERR_IMAGE_TOO_MANY_PIXELS`.
const MAX_PIXELS: u64 = 16_383 * 16_383;
const TILE: u32 = 28;
const SOURCE_ONLY: &str = "[Image source: ";
const COMPANION: &str = "[Image: ";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub max_width: u32,
    pub max_height: u32,
    pub max_image_tokens: Option<u64>,
    pub reject_max_width: u32,
    pub reject_max_height: u32,
    pub max_base64_size: usize,
    pub target_raw_size: usize,
}

const DEFAULT_LIMITS: Limits = Limits {
    max_width: 2000,
    max_height: 2000,
    max_image_tokens: None,
    reject_max_width: 2000,
    reject_max_height: 2000,
    max_base64_size: 5_242_880,
    target_raw_size: 3_932_160,
};

pub fn limits_for(model: &str) -> Limits {
    let id = crate::model::family_alias(model)
        .map(str::to_string)
        .unwrap_or_else(|| crate::model::rules_id(model));
    let catalog = matches!(
        id.as_str(),
        "claude-haiku-5-5"
            | "claude-sonnet-5"
            | "claude-sonnet-5-5"
            | "claude-sonnet-5-6"
            | "claude-opus-4-7"
            | "claude-opus-4-8"
            | "claude-opus-5"
            | "claude-opus-5-5"
            | "claude-opus-5-6"
            | "claude-fable-5"
            | "claude-fable-5-1"
            | "claude-fable-5-2"
            | "claude-mythos-5"
            | "claude-mythos-5-1"
            | "claude-mythos-5-2"
    );
    if catalog {
        Limits { max_image_tokens: Some(4784), ..DEFAULT_LIMITS }
    } else {
        DEFAULT_LIMITS
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dimensions {
    pub original_width: u32,
    pub original_height: u32,
    pub display_width: u32,
    pub display_height: u32,
}

pub struct Prepared {
    pub bytes: Vec<u8>,
    pub subtype: &'static str,
    pub dimensions: Option<Dimensions>,
}

pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 4 {
        return None;
    }
    if bytes.starts_with(&[137, 80, 78, 71]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[255, 216, 255]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && bytes.starts_with(b"GIF8") && matches!(bytes[4], b'7' | b'9') && bytes[5] == b'a' {
        return Some("image/gif");
    }
    if bytes.starts_with(b"RIFF") && bytes.len() >= 12 && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

pub fn media_type(bytes: &[u8]) -> &'static str {
    sniff(bytes).unwrap_or("image/png")
}

fn jpeg_frame(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < 4 || bytes[0] != 255 || bytes[1] != 216 {
        return None;
    }
    let mut at = 2;
    while at + 9 < bytes.len() {
        if bytes[at] != 255 {
            at += 1;
            continue;
        }
        let marker = bytes[at + 1];
        if marker == 255 {
            at += 1;
            continue;
        }
        if (192..=207).contains(&marker) && !matches!(marker, 196 | 200 | 204) {
            return Some(at);
        }
        if (208..=217).contains(&marker) || marker == 1 {
            at += 2;
            continue;
        }
        let length = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        if length < 2 {
            return None;
        }
        at += 2 + length;
    }
    None
}

pub fn header_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 10 {
        return None;
    }
    let be32 = |at: usize| u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let le16 = |at: usize| u32::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]));
    let le24 = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], 0]);
    if bytes.starts_with(&[137, 80, 78, 71]) && bytes.len() >= 24 {
        return Some((be32(16), be32(20)));
    }
    if bytes.starts_with(b"GIF") {
        return Some((le16(6), le16(8)));
    }
    if let Some(frame) = jpeg_frame(bytes) {
        let height = u32::from(u16::from_be_bytes([bytes[frame + 5], bytes[frame + 6]]));
        let width = u32::from(u16::from_be_bytes([bytes[frame + 7], bytes[frame + 8]]));
        return Some((width, height));
    }
    if bytes[0] == 255 && bytes[1] == 216 {
        return None;
    }
    if bytes.starts_with(b"RIFF") && bytes.len() >= 30 && &bytes[8..12] == b"WEBP" {
        match &bytes[12..16] {
            b"VP8 " => return Some((le16(26) & 16383, le16(28) & 16383)),
            b"VP8L" => {
                let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
                return Some(((bits & 16383) + 1, ((bits >> 14) & 16383) + 1));
            }
            b"VP8X" => return Some((le24(24) + 1, le24(27) + 1)),
            _ => {}
        }
    }
    None
}

fn tiles(width: u32, height: u32) -> u64 {
    if width == 0 || height == 0 {
        return 0;
    }
    u64::from(width.div_ceil(TILE)) * u64::from(height.div_ceil(TILE))
}

fn js_round(value: f64) -> u32 {
    (value + 0.5).floor() as u32
}

fn fit_tiles(width: u32, height: u32, side: u32, budget: u64) -> (u32, u32) {
    if width <= side && height <= side && tiles(width, height) <= budget {
        return (width, height);
    }
    if height > width {
        let (long, short) = fit_tiles(height, width, side, budget);
        return (short, long);
    }
    let ratio = f64::from(width) / f64::from(height);
    let (mut low, mut high) = (1u32, width);
    while low + 1 < high {
        let mid = (low + high) >> 1;
        let other = js_round(f64::from(mid) / ratio).max(1);
        if mid <= side && tiles(mid, other) <= budget {
            low = mid;
        } else {
            high = mid;
        }
    }
    (low, js_round(f64::from(low) / ratio).max(1))
}

pub fn display_size(width: u32, height: u32, limits: &Limits) -> (u32, u32) {
    let (mut width, mut height) = (width, height);
    if width > limits.max_width {
        height = js_round(f64::from(height) * f64::from(limits.max_width) / f64::from(width));
        width = limits.max_width;
    }
    if height > limits.max_height {
        width = js_round(f64::from(width) * f64::from(limits.max_height) / f64::from(height));
        height = limits.max_height;
    }
    match limits.max_image_tokens {
        Some(budget) => fit_tiles(width, height, u32::MAX, budget),
        None => (width, height),
    }
}

enum Failure {
    Decode(String),
    Other(String),
}

impl Failure {
    fn message(&self) -> &str {
        match self {
            Failure::Decode(message) | Failure::Other(message) => message,
        }
    }
}

enum Stop {
    Refuse(String),
    Fail(Failure),
}

impl From<image::ImageError> for Stop {
    fn from(error: image::ImageError) -> Self {
        let message = error.to_string();
        Stop::Fail(match error {
            image::ImageError::Decoding(_) => Failure::Decode(message),
            _ => Failure::Other(message),
        })
    }
}

/// Decodes like Bun.Image: no allocation cap, but more than `MAX_PIXELS`
/// pixels is refused before the pixel buffer exists.
fn decode(bytes: &[u8], format: ImageFormat) -> Result<DynamicImage, image::ImageError> {
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    reader.no_limits();
    let decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(image::ImageError::Limits(image::error::LimitError::from_kind(image::error::LimitErrorKind::DimensionError)));
    }
    DynamicImage::from_decoder(decoder)
}

fn decode_any(bytes: &[u8]) -> Result<DynamicImage, image::ImageError> {
    decode(bytes, image::guess_format(bytes)?)
}

/// Bun.Image works on 8-bit RGBA whatever the source held.
fn rgba(image: &DynamicImage) -> Cow<'_, RgbaImage> {
    match image {
        DynamicImage::ImageRgba8(pixels) => Cow::Borrowed(pixels),
        other => Cow::Owned(other.to_rgba8()),
    }
}

/// `.jpeg({ quality })`: libjpeg's defaults with 4:2:0 chroma.
fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, image::ImageError> {
    let encoded = match image {
        DynamicImage::ImageRgb8(pixels) => jpeg::encode(pixels.width(), pixels.height(), pixels.as_raw(), 3, quality),
        other => {
            let pixels = rgba(other);
            jpeg::encode(pixels.width(), pixels.height(), pixels.as_raw(), 4, quality)
        }
    };
    encoded.ok_or_else(|| image::ImageError::Limits(image::error::LimitError::from_kind(image::error::LimitErrorKind::DimensionError)))
}

/// `.png()`: 8-bit RGBA, zlib level 6, adaptive row filters.
fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, image::ImageError> {
    let pixels = rgba(image);
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Default, PngFilter::Adaptive).write_image(
        pixels.as_raw(),
        pixels.width(),
        pixels.height(),
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(out)
}

/// `.png({ compressionLevel: 9, palette: true, colors })`: an indexed PNG of
/// at most `colors` entries, unfiltered rows, zlib level 9. An image with no
/// more colors than that keeps them exactly.
fn encode_png_palette(image: &DynamicImage, colors: usize) -> Result<Vec<u8>, image::ImageError> {
    use std::io::Write as _;

    let pixels = rgba(image);
    let (width, height) = pixels.dimensions();
    let raw = pixels.as_raw();
    let mut exact: std::collections::HashMap<[u8; 4], u8> = std::collections::HashMap::new();
    for pixel in raw.chunks_exact(4) {
        let key = [pixel[0], pixel[1], pixel[2], pixel[3]];
        if !exact.contains_key(&key) {
            if exact.len() == colors {
                exact.clear();
                break;
            }
            let index = exact.len() as u8;
            exact.insert(key, index);
        }
    }
    let quantized = exact.is_empty().then(|| color_quant::NeuQuant::new(10, colors, raw));
    let table: Vec<[u8; 4]> = match &quantized {
        Some(quant) => quant.color_map_rgba().chunks_exact(4).map(|entry| [entry[0], entry[1], entry[2], entry[3]]).collect(),
        None => {
            let mut table = vec![[0u8; 4]; exact.len()];
            for (color, index) in &exact {
                table[usize::from(*index)] = *color;
            }
            table
        }
    };
    let mut rows = Vec::with_capacity((width as usize + 1) * height as usize);
    for row in raw.chunks_exact(width as usize * 4) {
        rows.push(0);
        match &quantized {
            Some(quant) => rows.extend(row.chunks_exact(4).map(|pixel| quant.index_of(pixel) as u8)),
            None => rows.extend(row.chunks_exact(4).map(|pixel| exact[&[pixel[0], pixel[1], pixel[2], pixel[3]]])),
        }
    }
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(9));
    zlib.write_all(&rows)?;
    let data = zlib.finish()?;
    let palette: Vec<u8> = table.iter().flat_map(|entry| [entry[0], entry[1], entry[2]]).collect();
    let opaque_tail = table.iter().rev().take_while(|entry| entry[3] == u8::MAX).count();
    let alphas: Vec<u8> = table[..table.len() - opaque_tail].iter().map(|entry| entry[3]).collect();
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 3, 0, 0, 0]);
    let mut out = Vec::with_capacity(data.len() + palette.len() + alphas.len() + 64);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut chunk = |kind: &[u8; 4], body: &[u8]| {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(body);
        out.extend_from_slice(&crc.sum().to_be_bytes());
    };
    chunk(b"IHDR", &header);
    chunk(b"PLTE", &palette);
    if !alphas.is_empty() {
        chunk(b"tRNS", &alphas);
    }
    chunk(b"IDAT", &data);
    chunk(b"IEND", &[]);
    Ok(out)
}

/// `.webp({ quality: 80 })`, also what a WebP source re-encodes to.
fn encode_webp(image: &DynamicImage) -> Vec<u8> {
    vp8::encode(&rgba(image), 80)
}

fn fit_inside(image: &DynamicImage, width: u32, height: u32) -> Cow<'_, DynamicImage> {
    let (from_width, from_height) = (image.width(), image.height());
    if from_width <= width && from_height <= height {
        return Cow::Borrowed(image);
    }
    let across = f64::from(width) / f64::from(from_width);
    let down = f64::from(height) / f64::from(from_height);
    let (to_width, to_height) = if across <= down {
        (width, js_round(f64::from(from_height) * across).max(1))
    } else {
        (js_round(f64::from(from_width) * down).max(1), height)
    };
    Cow::Owned(image.resize_exact(to_width, to_height, FilterType::Lanczos3))
}

pub fn prepare(bytes: &[u8], limits: &Limits) -> Result<Prepared, String> {
    if bytes.is_empty() {
        return Err("Image file is empty (0 bytes)".into());
    }
    match attempt(bytes, limits) {
        Ok(prepared) => Ok(prepared),
        Err(Stop::Refuse(message)) => Err(message),
        Err(Stop::Fail(failure)) => recover(bytes, limits, failure),
    }
}

fn attempt(bytes: &[u8], limits: &Limits) -> Result<Prepared, Stop> {
    let format = image::guess_format(bytes)?;
    let subtype = match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::Gif => "gif",
        ImageFormat::WebP => "webp",
        other => return Err(Stop::Fail(Failure::Other(format!("Unsupported image format {other:?}")))),
    };
    let (width, height) = image::ImageReader::with_format(Cursor::new(bytes), format).into_dimensions()?;
    let target = limits.target_raw_size;
    if width == 0 || height == 0 {
        let measured = header_dimensions(bytes)
            .filter(|(width, height)| *width <= limits.reject_max_width && *height <= limits.reject_max_height);
        if measured.is_none() {
            return Err(Stop::Refuse(format!(
                "Unable to resize image \u{2014} could not verify image dimensions are within the {}x{}px API limit.",
                limits.reject_max_width, limits.reject_max_height
            )));
        }
        if bytes.len() > target {
            let image = decode(bytes, format)?;
            return Ok(Prepared { bytes: encode_jpeg(&image, 80)?, subtype: "jpeg", dimensions: None });
        }
        return Ok(Prepared { bytes: bytes.to_vec(), subtype, dimensions: None });
    }
    let (display_width, display_height) = display_size(width, height, limits);
    let resized = (display_width, display_height) != (width, height);
    let dimensions = Dimensions { original_width: width, original_height: height, display_width, display_height };
    if bytes.len() <= target && !resized {
        return Ok(Prepared { bytes: bytes.to_vec(), subtype, dimensions: Some(dimensions) });
    }
    let done = |bytes: Vec<u8>, subtype: &'static str| -> Result<Prepared, Stop> {
        Ok(Prepared { bytes, subtype, dimensions: Some(dimensions) })
    };
    let image = decode(bytes, format)?;
    let png = subtype == "png";
    let budget = Some(BYTE_BUDGET).filter(|budget| png && *budget < target);
    let fit = budget.unwrap_or(target);
    if !resized && bytes.len() > target {
        let plain = budget.map(|_| encode_png(&image)).transpose()?;
        let palette_worth = match &plain {
            None => true,
            Some(plain) => plain.len() > fit && (plain.len() <= target || may_be_transparent(bytes) && thumbnail_transparent(&image)),
        };
        if png && palette_worth {
            let smaller = encode_png_palette(&image, 256)?;
            if smaller.len() <= fit {
                return done(smaller, "png");
            }
        }
        if let Some(plain) = plain {
            return done(plain, "png");
        }
        for quality in [80, 60, 40, 20] {
            let jpeg = encode_jpeg(&image, quality)?;
            if jpeg.len() <= target {
                return done(jpeg, "jpeg");
            }
        }
    }
    crate::skills::debug_log_line(&format!("Resizing to {display_width}x{display_height}"));
    let output = match subtype {
        "jpeg" => "jpeg",
        "webp" => "webp",
        _ => "png",
    };
    let scaled = fit_inside(&image, display_width, display_height);
    let encoded = match output {
        "jpeg" => encode_jpeg(&scaled, 80)?,
        "webp" => encode_webp(&scaled),
        _ => encode_png(&scaled)?,
    };
    if encoded.len() <= target {
        return done(encoded, output);
    }
    if png && (budget.is_none() || may_be_transparent(bytes) && thumbnail_transparent(&scaled)) {
        let smaller = encode_png_palette(&scaled, 256)?;
        if smaller.len() <= fit {
            return done(smaller, "png");
        }
    }
    if budget.is_some() {
        return done(encoded, output);
    }
    for quality in [80, 60, 40, 20] {
        let jpeg = encode_jpeg(&scaled, quality)?;
        if jpeg.len() <= target {
            return done(jpeg, "jpeg");
        }
    }
    let small_width = display_width.min(1000);
    let small_height = js_round(f64::from(display_height) * f64::from(small_width) / f64::from(display_width.max(1)));
    crate::skills::debug_log_line("Still too large, compressing with JPEG");
    let jpeg = encode_jpeg(&fit_inside(&image, small_width, small_height), 20)?;
    crate::skills::debug_log_line(&format!("JPEG compressed buffer size: {}", jpeg.len()));
    Ok(Prepared {
        bytes: jpeg,
        subtype: "jpeg",
        dimensions: Some(Dimensions { display_width: small_width, display_height: small_height, ..dimensions }),
    })
}

fn may_be_transparent(png: &[u8]) -> bool {
    const IHDR: u32 = 0x4948_4452;
    const TRNS: u32 = 0x7452_4e53;
    const IDAT: u32 = 0x4944_4154;
    let word = |at: usize| png.get(at..at + 4).map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    if sniff(png) != Some("image/png") || png.len() < 26 || word(8) != Some(13) || word(12) != Some(IHDR) {
        return true;
    }
    if !matches!(png[25], 0 | 2 | 3) {
        return true;
    }
    let mut at = 8usize;
    for _ in 0..1000 {
        let (Some(length), Some(kind)) = (word(at), word(at + 4)) else { break };
        if kind == TRNS {
            return true;
        }
        if kind == IDAT {
            return false;
        }
        at = at.saturating_add(12).saturating_add(length as usize);
    }
    true
}

fn thumbnail_transparent(image: &DynamicImage) -> bool {
    image.color().has_alpha() && fit_inside(image, 256, 256).to_rgba8().pixels().any(|pixel| pixel[3] < u8::MAX)
}

fn png_over_target(target: usize) -> String {
    let tenths = (target as f64 / 1024.0 / 1024.0 * 10.0).floor();
    let megabytes = if tenths % 10.0 == 0.0 { format!("{}", tenths / 10.0) } else { format!("{:.1}", tenths / 10.0) };
    format!("it is over the {megabytes}MB limit and compression failed. Resize it or use a smaller image.")
}

fn recover(bytes: &[u8], limits: &Limits, failure: Failure) -> Result<Prepared, String> {
    let message = failure.message();
    match failure {
        Failure::Other(_) => crate::skills::debug_log_at("ERROR", message),
        Failure::Decode(_) => crate::skills::debug_log_at("ERROR", &format!("Image resize failed: {message}")),
    }
    let raw = bytes.len();
    let base64 = (raw * 4).div_ceil(3);
    let Some((width, height)) = header_dimensions(bytes) else {
        return Err("Unable to resize image \u{2014} image processing is unavailable and dimensions could not be read from the file header. Please convert the image to PNG, JPEG, GIF, or WebP.".into());
    };
    let (limit_width, limit_height) = (limits.reject_max_width, limits.reject_max_height);
    let over = width > limit_width || height > limit_height;
    if base64 <= limits.max_base64_size && !over {
        return Ok(Prepared { bytes: bytes.to_vec(), subtype: &media_type(bytes)[6..], dimensions: None });
    }
    let size = |bytes: usize| crate::tools::files::human_bytes(bytes as u64);
    Err(match failure {
        Failure::Decode(_) => {
            let (reason, advice) = undecodable(bytes);
            let what = if over {
                format!("at {width}x{height}px it is over the {limit_width}x{limit_height}px limit")
            } else {
                format!("it is over the {} API limit ({} raw, {} base64)", size(limits.max_base64_size), size(raw), size(base64))
            };
            format!("Unable to resize image \u{2014} {reason}, and {what}, so it cannot be sent. {advice}")
        }
        Failure::Other(_) if over => format!(
            "Unable to resize image \u{2014} dimensions exceed the {limit_width}x{limit_height}px limit and image processing failed. Please resize the image to reduce its pixel dimensions."
        ),
        Failure::Other(_) => format!(
            "Unable to resize image ({} raw, {} base64). The image exceeds the {} API limit and compression failed. Please resize the image manually or use a smaller image.",
            size(raw),
            size(base64),
            size(limits.max_base64_size)
        ),
    })
}

fn undecodable(bytes: &[u8]) -> (&'static str, &'static str) {
    if jpeg_frame(bytes).and_then(|frame| bytes.get(frame + 9)) == Some(&4) {
        return ("it is a CMYK JPEG, which Claude Code cannot decode", "Re-save it as an RGB PNG or JPEG and try again.");
    }
    let animated = bytes.len() >= 30
        && bytes.starts_with(b"RIFF")
        && &bytes[8..12] == b"WEBP"
        && &bytes[12..16] == b"VP8X"
        && bytes[20] & 2 != 0;
    if animated {
        return (
            "it is an animated WebP whose first frame Claude Code cannot decode",
            "Save its first frame as a PNG or JPEG and try again.",
        );
    }
    (
        "its pixels could not be decoded (the file may be damaged, or use an encoding Claude Code cannot read)",
        "Re-save it as a PNG or JPEG and try again.",
    )
}

fn budget_jpeg(bytes: &[u8], subtype: &str) -> Result<Option<Vec<u8>>, image::ImageError> {
    let image = decode_any(bytes)?;
    let mut smallest: Option<Vec<u8>> = None;
    let mut smallest_len = bytes.len();
    let mut high: i32 = 90;
    if subtype != "jpeg" {
        let first = encode_jpeg(&image, 90)?;
        if first.len() <= BYTE_BUDGET {
            return Ok(Some(first));
        }
        if first.len() < smallest_len {
            smallest_len = first.len();
            smallest = Some(first);
        }
        high = 89;
    }
    let mut low: i32 = 1;
    let mut fits = None;
    for _ in 0..5 {
        let quality = (low + high) / 2;
        let encoded = encode_jpeg(&image, quality as u8)?;
        if encoded.len() <= BYTE_BUDGET {
            fits = Some(encoded);
            low = quality + 1;
        } else {
            if encoded.len() < smallest_len {
                smallest_len = encoded.len();
                smallest = Some(encoded);
            }
            high = quality - 1;
        }
        if low > high {
            break;
        }
    }
    Ok(fits.or(smallest))
}

pub struct Block {
    pub block: Value,
    pub dimensions: Option<Dimensions>,
}

impl Block {
    pub fn is_image(&self) -> bool {
        self.block.get("type").and_then(Value::as_str) == Some("image")
    }
}

pub fn image_block(bytes: &[u8], limits: &Limits) -> Block {
    let prepared = match prepare(bytes, limits) {
        Ok(prepared) => prepared,
        Err(message) => {
            return Block {
                block: json!({"type": "text", "text": format!("[Image could not be processed: {message}]")}),
                dimensions: None,
            };
        }
    };
    let mut data = prepared.bytes;
    if data.len() > BYTE_BUDGET {
        match budget_jpeg(&data, prepared.subtype) {
            Ok(Some(smaller)) => data = smaller,
            Ok(None) => {}
            Err(error) => crate::skills::debug_log_at(
                "ERROR",
                &format!("Image byte-budget compression failed, passing through unbudgeted: {error}"),
            ),
        }
    }
    if prepared.subtype == "png" && data.len() > limits.target_raw_size {
        return Block {
            block: json!({"type": "text", "text": format!("[Image could not be processed: {}]", png_over_target(limits.target_raw_size))}),
            dimensions: None,
        };
    }
    Block {
        block: json!({
            "type": "image",
            "source": {
                "type": "base64",
                "data": base64::engine::general_purpose::STANDARD.encode(&data),
                "media_type": media_type(&data),
            },
        }),
        dimensions: prepared.dimensions,
    }
}

pub struct Pasted {
    pub block: Value,
    pub dimensions: Option<Dimensions>,
    pub cache: bool,
}

pub fn pasted(bytes: &[u8], limits: &Limits) -> Pasted {
    let converted = if is_bmp(bytes) { bmp_to_png(bytes).ok() } else { None };
    let prepared = image_block(converted.as_deref().unwrap_or(bytes), limits);
    Pasted { cache: prepared.is_image(), dimensions: prepared.dimensions, block: prepared.block }
}

fn two_places(value: f64) -> String {
    let scaled = value * 100.0;
    let rounded = if scaled.fract() == 0.5 { scaled.ceil() } else { scaled.round() };
    format!("{:.2}", rounded / 100.0)
}

pub fn companion(dimensions: Option<Dimensions>, source: Option<&str>) -> Option<String> {
    let measured = dimensions.filter(|size| {
        size.original_width > 0 && size.original_height > 0 && size.display_width > 0 && size.display_height > 0
    });
    let Some(size) = measured else {
        return source.map(|source| format!("{SOURCE_ONLY}{source}]"));
    };
    let resized = size.original_width != size.display_width || size.original_height != size.display_height;
    if !resized && source.is_none() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(source) = source {
        parts.push(format!("source: {source}"));
    }
    if resized {
        let scale = f64::from(size.original_width) / f64::from(size.display_width);
        parts.push(format!(
            "original {}x{}, displayed at {}x{}. Multiply coordinates by {} to map to original image.",
            size.original_width,
            size.original_height,
            size.display_width,
            size.display_height,
            two_places(scale)
        ));
    }
    Some(format!("{COMPANION}{}]", parts.join(", ")))
}

pub fn is_bmp(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == b'B' && bytes[1] == b'M'
}

pub fn describe_bytes(bytes: &[u8]) -> String {
    let head = &bytes[..bytes.len().min(32)];
    let shown: String = head.iter().map(|&byte| if (0x20..=0x7e).contains(&byte) { byte as char } else { '.' }).collect();
    let lower = shown.to_lowercase();
    let lead: String = shown.chars().take(24).collect();
    if lower.contains("<!doctype") || lower.contains("<html") {
        return format!("HTML document (starts with \"{lead}\")");
    }
    if lower.starts_with("<?xml") || lower.starts_with("<svg") {
        return format!("XML/SVG document (starts with \"{lead}\")");
    }
    if lower.starts_with('{') || lower.starts_with('[') {
        return format!("JSON/text (starts with \"{lead}\")");
    }
    if head.len() >= 4 && head[..4].eq_ignore_ascii_case(b"%pdf") {
        return "PDF document".into();
    }
    if head.starts_with(&[80, 75, 3, 4]) {
        return "ZIP archive (Office documents such as .pptx/.docx/.xlsx are ZIPs)".into();
    }
    let hex: Vec<String> = head.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    format!("unrecognized bytes (hex: {})", hex.join(" "))
}

pub struct ReadImage {
    pub bytes: Vec<u8>,
    pub subtype: &'static str,
    pub dimensions: Option<Dimensions>,
}

pub fn read_image(bytes: &[u8], limits: &Limits, max_tokens: u64, path: &str) -> Result<ReadImage, String> {
    let original = || ReadImage { bytes: bytes.to_vec(), subtype: &media_type(bytes)[6..], dimensions: None };
    let prepared = prepare(bytes, limits)?;
    let read = if prepared.bytes.len() > BYTE_BUDGET {
        match budget_jpeg(&prepared.bytes, prepared.subtype) {
            Ok(smaller) => {
                let data = smaller.unwrap_or(prepared.bytes);
                ReadImage { subtype: &media_type(&data)[6..], bytes: data, dimensions: prepared.dimensions }
            }
            Err(error) => {
                crate::skills::debug_log_at("ERROR", &format!("Image budget pass failed: {error}"));
                original()
            }
        }
    } else {
        ReadImage { subtype: &media_type(&prepared.bytes)[6..], bytes: prepared.bytes, dimensions: prepared.dimensions }
    };
    let cost = match read.dimensions {
        Some(size) if size.display_width > 0 && size.display_height > 0 => tiles(size.display_width, size.display_height),
        _ => header_dimensions(bytes)
            .map_or_else(|| tiles(limits.max_width, limits.max_height), |(width, height)| tiles(width, height)),
    };
    if cost <= max_tokens {
        return Ok(read);
    }
    let max_bytes = ((max_tokens as f64 / 0.125).floor() * 0.75).floor() as usize;
    match compress_to(bytes, max_bytes) {
        Ok((data, subtype)) => Ok(ReadImage { bytes: data, subtype, dimensions: None }),
        Err(message) => {
            crate::skills::debug_log_at("ERROR", &format!("Image compression failed for {path}: {message}"));
            let fallback = decode_any(bytes)
                .map_err(|error| error.to_string())
                .and_then(|image| encode_jpeg(&fit_inside(&image, 400, 400), 20).map_err(|error| error.to_string()));
            match fallback {
                Ok(jpeg) => Ok(ReadImage { bytes: jpeg, subtype: "jpeg", dimensions: None }),
                Err(error) => {
                    crate::skills::debug_log_at("ERROR", &format!("Fallback image compression failed for {path}: {error}"));
                    Ok(original())
                }
            }
        }
    }
}

fn compress_to(bytes: &[u8], max_bytes: usize) -> Result<(Vec<u8>, &'static str), String> {
    let attempt = || -> Result<(Vec<u8>, &'static str), Stop> {
        let format = image::guess_format(bytes)?;
        let mut image = decode(bytes, format)?;
        let (mut data, subtype) = match format {
            ImageFormat::Png => (Cow::Borrowed(bytes), "png"),
            ImageFormat::Jpeg => (Cow::Borrowed(bytes), "jpeg"),
            ImageFormat::Gif => (Cow::Borrowed(bytes), "gif"),
            ImageFormat::WebP => (Cow::Borrowed(bytes), "webp"),
            _ => {
                let png = encode_png(&image)?;
                image = decode(&png, ImageFormat::Png)?;
                (Cow::Owned(png), "png")
            }
        };
        if data.len() <= max_bytes {
            return Ok((std::mem::take(&mut data).into_owned(), subtype));
        }
        let output = match subtype {
            "jpeg" => "jpeg",
            "webp" => "webp",
            _ => "png",
        };
        for scale in [1.0, 0.75, 0.5, 0.25] {
            let width = js_round(f64::from(image.width()) * scale);
            let height = js_round(f64::from(image.height()) * scale);
            let scaled = fit_inside(&image, width, height);
            let encoded = match output {
                "jpeg" => encode_jpeg(&scaled, 80)?,
                "webp" => encode_webp(&scaled),
                _ => encode_png_palette(&scaled, 256)?,
            };
            if encoded.len() <= max_bytes {
                return Ok((encoded, output));
            }
        }
        if subtype == "png" {
            let small = encode_png_palette(&fit_inside(&image, 800, 800), 64)?;
            if small.len() <= max_bytes {
                return Ok((small, "png"));
            }
        }
        let medium = encode_jpeg(&fit_inside(&image, 600, 600), 50)?;
        if medium.len() <= max_bytes {
            return Ok((medium, "jpeg"));
        }
        Ok((encode_jpeg(&fit_inside(&image, 400, 400), 20)?, "jpeg"))
    };
    match attempt() {
        Ok(done) => Ok(done),
        Err(Stop::Refuse(message)) => Err(message),
        Err(Stop::Fail(failure)) => {
            crate::skills::debug_log_at("ERROR", &format!("Image compression failed: {}", failure.message()));
            if bytes.len() <= max_bytes {
                return Ok((bytes.to_vec(), &media_type(bytes)[6..]));
            }
            let size = |bytes: usize| crate::tools::files::human_bytes(bytes as u64);
            Err(match failure {
                Failure::Decode(_) => {
                    let (reason, advice) = undecodable(bytes);
                    format!("Unable to compress image ({}) to fit within {} \u{2014} {reason}. {advice}", size(bytes.len()), size(max_bytes))
                }
                Failure::Other(_) => format!(
                    "Unable to compress image ({}) to fit within {}. Please use a smaller image.",
                    size(bytes.len()),
                    size(max_bytes)
                ),
            })
        }
    }
}

pub fn bmp_to_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let u16le = |at: usize| bytes.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32le = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let malformed = || "Malformed BMP image".to_string();
    let offset = u32le(10).ok_or_else(malformed)? as usize;
    let header = u32le(14).ok_or_else(malformed)?;
    let width = u32le(18).ok_or_else(malformed)? as i32;
    let height = u32le(22).ok_or_else(malformed)? as i32;
    let bits = u16le(28).ok_or_else(malformed)?;
    let compression = u32le(30).ok_or_else(malformed)?;
    if header < 40 || width <= 0 || height == 0 {
        return Err(malformed());
    }
    let (width, rows) = (width as u32, height.unsigned_abs());
    if u64::from(width) * u64::from(rows) > 100_000_000 {
        return Err("BMP image is too large".into());
    }
    let masks = match (compression, bits) {
        (0, 24 | 32) => None,
        (3 | 6, 32) => {
            let alpha = if header >= 56 { u32le(66).ok_or_else(malformed)? } else { 0 };
            Some([u32le(54).ok_or_else(malformed)?, u32le(58).ok_or_else(malformed)?, u32le(62).ok_or_else(malformed)?, alpha])
        }
        _ => return Err(format!("Unsupported BMP encoding ({bits} bits, compression {compression})")),
    };
    let channel = |pixel: u32, mask: u32| -> u8 {
        if mask == 0 {
            return 255;
        }
        let value = (pixel & mask) >> mask.trailing_zeros();
        let max = mask >> mask.trailing_zeros();
        ((u64::from(value) * 255 + u64::from(max) / 2) / u64::from(max)) as u8
    };
    let step = usize::from(bits / 8);
    let stride = (usize::from(bits) * width as usize).div_ceil(32) * 4;
    let mut pixels = Vec::with_capacity(width as usize * rows as usize * 4);
    for row in 0..rows as usize {
        let source = if height < 0 { row } else { rows as usize - 1 - row };
        let start = offset + source * stride;
        let line = bytes.get(start..start + step * width as usize).ok_or_else(malformed)?;
        for pixel in line.chunks_exact(step) {
            match masks {
                None => pixels.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]),
                Some([red, green, blue, alpha]) => {
                    let value = u32::from_le_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
                    pixels.extend_from_slice(&[
                        channel(value, red),
                        channel(value, green),
                        channel(value, blue),
                        channel(value, alpha),
                    ]);
                }
            }
        }
    }
    let image = image::RgbaImage::from_raw(width, rows, pixels).ok_or_else(malformed)?;
    encode_png(&DynamicImage::ImageRgba8(image)).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        encode_png(&DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]))))
            .unwrap()
    }

    #[test]
    fn display_size_follows_side_and_token_limits() {
        let catalog = limits_for("claude-haiku-5-5");
        assert_eq!(catalog.max_image_tokens, Some(4784));
        assert_eq!(display_size(800, 600, &catalog), (800, 600));
        assert_eq!(display_size(4000, 1000, &DEFAULT_LIMITS), (2000, 500));
        let (width, height) = display_size(2000, 2000, &catalog);
        assert!(tiles(width, height) <= 4784 && width == height);
        assert_eq!(limits_for("some-custom-model"), DEFAULT_LIMITS);
    }

    #[test]
    fn a_small_image_passes_through_unchanged() {
        let bytes = png(40, 30);
        let prepared = prepare(&bytes, &DEFAULT_LIMITS).unwrap();
        assert_eq!(prepared.bytes, bytes);
        assert_eq!(prepared.subtype, "png");
        assert_eq!(prepared.dimensions.unwrap().display_width, 40);
        let block = image_block(&bytes, &DEFAULT_LIMITS);
        assert!(block.is_image());
        assert_eq!(block.block["source"]["media_type"], "image/png");
        assert!(block.block["source"].to_string().starts_with(r#"{"type":"base64","data":"iVBOR"#));
    }

    #[test]
    fn a_wide_image_is_resized_and_named() {
        let bytes = png(3000, 100);
        let prepared = prepare(&bytes, &DEFAULT_LIMITS).unwrap();
        let size = prepared.dimensions.unwrap();
        assert_eq!((size.display_width, size.display_height), (2000, 67));
        assert_eq!(header_dimensions(&prepared.bytes), Some((2000, 67)));
        assert_eq!(
            companion(Some(size), Some("/tmp/a.png")).unwrap(),
            "[Image: source: /tmp/a.png, original 3000x100, displayed at 2000x67. Multiply coordinates by 1.50 to map to original image.]"
        );
        assert_eq!(companion(None, Some("/tmp/a.png")).unwrap(), "[Image source: /tmp/a.png]");
        assert_eq!(companion(prepare(&png(4, 4), &DEFAULT_LIMITS).unwrap().dimensions, None), None);
    }

    #[test]
    fn unreadable_images_explain_themselves() {
        assert_eq!(prepare(&[], &DEFAULT_LIMITS).err().unwrap(), "Image file is empty (0 bytes)");
        let block = image_block(b"\x89PNG\r\n\x1a\n not really", &DEFAULT_LIMITS);
        assert!(!block.is_image());
        assert!(block.block["text"].as_str().unwrap().starts_with("[Image could not be processed: Unable to resize image"));
    }

    #[test]
    fn bitmaps_become_png() {
        let mut bmp = vec![0u8; 54];
        bmp[0] = b'B';
        bmp[1] = b'M';
        bmp[10] = 54;
        bmp[14] = 40;
        bmp[18] = 2;
        bmp[22] = 1;
        bmp[28] = 24;
        bmp.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
        let png = bmp_to_png(&bmp).unwrap();
        let image = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(image.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [0, 255, 0, 255]);
    }

    fn noise(width: u32, height: u32, seed: u32) -> image::RgbImage {
        let mut seed = seed;
        image::RgbImage::from_fn(width, height, |_, _| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let [a, b, c, _] = seed.to_be_bytes();
            image::Rgb([a, b, c])
        })
    }

    fn png_with(image: &DynamicImage, compression: CompressionType) -> Vec<u8> {
        let mut out = Vec::new();
        PngEncoder::new_with_quality(&mut out, compression, PngFilter::Adaptive)
            .write_image(image.as_bytes(), image.width(), image.height(), image.color().into())
            .unwrap();
        out
    }

    fn encoded(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut out = Vec::new();
        image.write_to(&mut Cursor::new(&mut out), format).unwrap();
        out
    }

    /// (subtype, decoded size, PNG color type) of what `prepare` sends.
    fn sent(bytes: &[u8], limits: &Limits) -> (&'static str, (u32, u32), Option<u8>) {
        let prepared = prepare(bytes, limits).unwrap();
        let decoded = image::load_from_memory(&prepared.bytes).unwrap();
        let color = (prepared.subtype == "png").then(|| prepared.bytes[25]);
        (prepared.subtype, (decoded.width(), decoded.height()), color)
    }

    const SMALL: Limits = Limits {
        max_width: 200,
        max_height: 200,
        max_image_tokens: None,
        reject_max_width: 200,
        reject_max_height: 200,
        ..DEFAULT_LIMITS
    };

    #[test]
    fn a_resized_png_is_eight_bit_rgba_at_zlib_level_six() {
        let gray = DynamicImage::ImageLuma8(image::GrayImage::from_fn(600, 450, |x, y| image::Luma([((x * 7 + y * 3) % 251) as u8])));
        let deep = DynamicImage::ImageRgb16(image::ImageBuffer::from_fn(600, 450, |x, y| image::Rgb([x as u16 * 97, y as u16 * 131, 40_000])));
        for source in [gray, deep] {
            let bytes = png_with(&source, CompressionType::Fast);
            assert_eq!(sent(&bytes, &SMALL), ("png", (200, 150), Some(6)));
            let prepared = prepare(&bytes, &SMALL).unwrap();
            assert_eq!(prepared.bytes[24], 8);
            let idat = prepared.bytes.windows(4).position(|window| window == b"IDAT").unwrap();
            assert_eq!(&prepared.bytes[idat + 4..idat + 6], &[0x78, 0x9c]);
        }
    }

    #[test]
    fn a_stored_png_over_the_target_whose_palette_fits_becomes_a_palette_png() {
        let colors = [[200, 30, 30], [30, 200, 30], [30, 30, 200], [240, 240, 240], [10, 10, 10], [250, 200, 0], [0, 200, 250], [120, 0, 120]];
        let mut seed = 3u32;
        let pixels = image::RgbaImage::from_fn(1200, 900, |_, _| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let [r, g, b] = colors[(seed >> 16) as usize % colors.len()];
            image::Rgba([r, g, b, 255])
        });
        let bytes = png_with(&DynamicImage::ImageRgba8(pixels), CompressionType::Uncompressed);
        assert!(bytes.len() > DEFAULT_LIMITS.target_raw_size);
        let plain = encode_png(&image::load_from_memory(&bytes).unwrap()).unwrap();
        assert!(plain.len() > BYTE_BUDGET && plain.len() <= DEFAULT_LIMITS.target_raw_size);
        assert_eq!(sent(&bytes, &DEFAULT_LIMITS), ("png", (1200, 900), Some(3)));
    }

    #[test]
    fn a_stored_png_over_the_target_that_compresses_is_sent_as_plain_png() {
        let flat = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(1200, 900, image::Rgba([246, 246, 248, 255])));
        let bytes = png_with(&flat, CompressionType::Uncompressed);
        assert!(bytes.len() > DEFAULT_LIMITS.target_raw_size);
        assert_eq!(sent(&bytes, &DEFAULT_LIMITS), ("png", (1200, 900), Some(6)));
    }

    #[test]
    fn a_resized_transparent_png_over_the_target_becomes_a_palette_png() {
        let mut pixels = DynamicImage::ImageRgb8(noise(1000, 1000, 11)).to_rgba8();
        for (x, _, pixel) in pixels.enumerate_pixels_mut() {
            pixel[3] = if x < 500 { 128 } else { 255 };
        }
        let bytes = png_with(&DynamicImage::ImageRgba8(pixels), CompressionType::Fast);
        let limits = Limits { max_width: 500, max_height: 500, target_raw_size: 520_000, ..DEFAULT_LIMITS };
        let resized = encode_png(&fit_inside(&image::load_from_memory(&bytes).unwrap(), 500, 500)).unwrap();
        assert!(resized.len() > limits.target_raw_size);
        let (subtype, size, color) = sent(&bytes, &limits);
        assert_eq!((subtype, size, color), ("png", (500, 500), Some(3)));
        let prepared = prepare(&bytes, &limits).unwrap();
        assert!(prepared.bytes.windows(4).any(|window| window == b"tRNS"));
    }

    #[test]
    fn a_resized_jpeg_stays_jpeg() {
        let bytes = encoded(&DynamicImage::ImageRgb8(noise(400, 300, 5)), ImageFormat::Jpeg);
        assert_eq!(sent(&bytes, &SMALL), ("jpeg", (200, 150), None));
    }

    #[test]
    fn a_resized_gif_becomes_png() {
        let bytes = encoded(&DynamicImage::ImageRgba8(image::RgbaImage::from_fn(400, 300, |x, y| image::Rgba([(x % 256) as u8, (y % 256) as u8, 90, 255]))), ImageFormat::Gif);
        assert_eq!(sent(&bytes, &SMALL), ("png", (200, 150), Some(6)));
    }

    #[test]
    fn a_resized_webp_stays_lossy_webp() {
        let bytes = encoded(&DynamicImage::ImageRgba8(DynamicImage::ImageRgb8(noise(400, 300, 9)).to_rgba8()), ImageFormat::WebP);
        let prepared = prepare(&bytes, &SMALL).unwrap();
        assert_eq!(prepared.subtype, "webp");
        assert_eq!(&prepared.bytes[12..16], b"VP8 ");
        assert_eq!(header_dimensions(&prepared.bytes), Some((200, 150)));
        assert_eq!(sent(&bytes, &SMALL).1, (200, 150));
    }

    #[test]
    fn an_unresized_jpeg_over_the_target_steps_down_its_quality() {
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 100).encode_image(&noise(600, 400, 13)).unwrap();
        let limits = Limits { target_raw_size: bytes.len() * 2 / 3, ..DEFAULT_LIMITS };
        let prepared = prepare(&bytes, &limits).unwrap();
        assert_eq!(prepared.subtype, "jpeg");
        assert!(prepared.bytes.len() <= limits.target_raw_size);
        assert_eq!(header_dimensions(&prepared.bytes), Some((600, 400)));
    }

    #[test]
    fn more_pixels_than_bun_decodes_are_refused() {
        let header = |width: u32, height: u32| {
            let mut ihdr = Vec::new();
            ihdr.extend_from_slice(&width.to_be_bytes());
            ihdr.extend_from_slice(&height.to_be_bytes());
            ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            let mut chunk = |kind: &[u8], body: &[u8]| {
                bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
                bytes.extend_from_slice(kind);
                bytes.extend_from_slice(body);
                let mut crc = flate2::Crc::new();
                crc.update(kind);
                crc.update(body);
                bytes.extend_from_slice(&crc.sum().to_be_bytes());
            };
            chunk(b"IHDR", &ihdr);
            chunk(b"IDAT", &[0x78, 0x9c, 0x63, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01]);
            chunk(b"IEND", &[]);
            bytes
        };
        let over = decode(&header(16_384, 16_383), ImageFormat::Png).err().unwrap();
        assert!(matches!(over, image::ImageError::Limits(_)), "{over}");
        let at = decode(&header(16_383, 16_383), ImageFormat::Png).err().unwrap();
        assert!(!matches!(at, image::ImageError::Limits(_)), "{at}");
        assert_eq!(
            prepare(&header(16_384, 16_383), &DEFAULT_LIMITS).err().unwrap(),
            "Unable to resize image \u{2014} dimensions exceed the 2000x2000px limit and image processing failed. Please resize the image to reduce its pixel dimensions."
        );
    }

    #[test]
    fn an_opaque_large_png_goes_to_the_budget_jpeg_pass() {
        let bytes = png_with(&DynamicImage::ImageRgb8(noise(800, 800, 7)), CompressionType::Default);
        assert!(!may_be_transparent(&bytes));
        assert!(may_be_transparent(&png(2, 2)));
        let limits = Limits { max_width: 700, max_height: 700, target_raw_size: 600_000, ..DEFAULT_LIMITS };
        let prepared = prepare(&bytes, &limits).unwrap();
        assert_eq!(prepared.subtype, "png");
        let block = image_block(&bytes, &limits).block;
        assert_eq!(block["source"]["media_type"], "image/jpeg", "{}", block["type"]);
        assert_eq!(png_over_target(3_932_160), "it is over the 3.7MB limit and compression failed. Resize it or use a smaller image.");
        assert_eq!(png_over_target(5_242_880), "it is over the 5MB limit and compression failed. Resize it or use a smaller image.");
    }
}
