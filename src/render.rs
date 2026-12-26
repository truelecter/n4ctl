//! Image loading and sizing helpers.
//!
//! Supports raster formats via the `image` crate (PNG/JPEG/BMP/GIF) and vector
//! SVG via `resvg`. SVGs are rasterised at the exact key size so they stay
//! crisp regardless of the source artwork's native resolution. Animated GIFs are
//! decoded to frames at key size; playback is driven by the app event loop (see
//! `state::AppHandle::render_current_page`).

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Local};
use font8x8::UnicodeFonts;
use image::{AnimationDecoder, DynamicImage, ImageBuffer, Rgb, codecs::gif::GifDecoder, imageops::FilterType};
use mirajazz::types::{ImageFormat, ImageMirroring, ImageMode, ImageRotation};
use resvg::{tiny_skia, usvg};

/// Image format used by the N4-family for displayed keys (112x112 JPEG rot 180).
pub fn key_format() -> ImageFormat {
    ImageFormat {
        mode: ImageMode::JPEG,
        size: (112, 112),
        rotation: ImageRotation::Rot180,
        mirror: ImageMirroring::None,
    }
}

/// Key tile size as `(u32, u32)`; avoids repeating the `as u32` casts that most
/// pixel-layout math needs.
fn key_size_u32() -> (u32, u32) {
    let (w, h) = key_format().size;
    (w as u32, h as u32)
}

/// Loaded artwork for one key: a single bitmap or an animated GIF (frames + delays).
pub enum KeyImage {
    Static(DynamicImage),
    Animated {
        frames: Vec<DynamicImage>,
        /// Sleep duration after showing each frame (milliseconds).
        delays_ms: Vec<u32>,
    },
}

/// Load an image from disk and scale to the N4 key size.
///
/// GIF files with multiple frames become [`KeyImage::Animated`]; all other
/// supported rasters and SVG stay [`KeyImage::Static`].
pub fn load_key_visual(path: &Path) -> Result<KeyImage> {
    let (w, h) = key_format().size;
    let w = w as u32;
    let h = h as u32;
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.trim().to_ascii_lowercase());
    match ext.as_deref() {
        Some("svg") | Some("svgz") => Ok(KeyImage::Static(load_svg(path, w, h)?)),
        Some("gif") => load_gif(path, w, h),
        Some("png") | Some("jpg") | Some("jpeg") | Some("bmp") => {
            let img = image::open(path).with_context(|| format!("open image {}", path.display()))?;
            Ok(KeyImage::Static(img.resize_exact(w, h, FilterType::Lanczos3)))
        }
        _ => {
            if sniff_is_gif(path)? {
                return load_gif(path, w, h);
            }
            let img = image::open(path).with_context(|| format!("open image {}", path.display()))?;
            Ok(KeyImage::Static(img.resize_exact(w, h, FilterType::Lanczos3)))
        }
    }
}

/// True if the file begins with a GIF signature (extensionless or mis-labelled `.gif`).
fn sniff_is_gif(path: &Path) -> Result<bool> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut buf = [0u8; 6];
    let n = f.read(&mut buf).with_context(|| format!("read {}", path.display()))?;
    if n < 6 {
        return Ok(false);
    }
    Ok(&buf == b"GIF87a" || &buf == b"GIF89a")
}

fn load_gif(path: &Path, w: u32, h: u32) -> Result<KeyImage> {
    let file = BufReader::new(
        File::open(path).with_context(|| format!("open gif {}", path.display()))?,
    );
    let decoder = GifDecoder::new(file).with_context(|| format!("gif decoder {}", path.display()))?;
    let frames = decoder
        .into_frames()
        .collect_frames()
        .with_context(|| format!("decode gif {}", path.display()))?;
    if frames.is_empty() {
        return Err(anyhow!("empty gif {}", path.display()));
    }

    let mut imgs = Vec::with_capacity(frames.len());
    let mut delays_ms = Vec::with_capacity(frames.len());
    for frame in frames {
        delays_ms.push(gif_frame_delay_ms(frame.delay()));
        let rgba = DynamicImage::ImageRgba8(frame.into_buffer());
        imgs.push(rgba.resize_exact(w, h, FilterType::Lanczos3));
    }

    if imgs.len() == 1 {
        Ok(KeyImage::Static(imgs.pop().expect("one frame")))
    } else {
        Ok(KeyImage::Animated {
            frames: imgs,
            delays_ms,
        })
    }
}

/// GIF delay → milliseconds; `0` is treated as 100 ms (common convention).
fn gif_frame_delay_ms(delay: image::Delay) -> u32 {
    let dur = std::time::Duration::from(delay);
    let ms = dur.as_millis().min(u128::from(u32::MAX)) as u32;
    if ms == 0 { 100 } else { ms }
}

/// A solid-color placeholder tile at the key size (used as fallback / clear).
pub fn solid_tile(rgb: [u8; 3]) -> DynamicImage {
    let (w, h) = key_size_u32();
    let mut buf = image::RgbImage::new(w, h);
    for p in buf.pixels_mut() {
        *p = image::Rgb(rgb);
    }
    DynamicImage::ImageRgb8(buf)
}

/// Local-time tile: top row = hours (`%H`), bottom row = minutes (`%M`); 8×8 glyphs at 4× scale.
pub fn render_clock_image(now: DateTime<Local>) -> DynamicImage {
    let (tw, th) = key_size_u32();
    let scale = 4u32;
    let gap = 2u32;
    let row_h = 8 * scale;
    let row_gap = 8u32;
    let hours = now.format("%H").to_string();
    let minutes = now.format("%M").to_string();
    let total_h = row_h + row_gap + row_h;
    let y0 = th.saturating_sub(total_h) / 2;
    let mut img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_pixel(tw, th, Rgb([0u8, 0u8, 0u8]));
    let fg = Rgb([235u8, 235u8, 235u8]);
    blit_text_centered_row(&mut img, &hours, y0, scale, fg, gap);
    blit_text_centered_row(&mut img, &minutes, y0 + row_h + row_gap, scale, fg, gap);
    DynamicImage::ImageRgb8(img)
}

fn rect_fill(
    img: &mut ImageBuffer<Rgb<u8>, Vec<u8>>,
    x0: u32,
    y0: u32,
    w: u32,
    h: u32,
    color: Rgb<u8>,
) {
    let tw = img.width();
    let th = img.height();
    for y in y0..(y0 + h).min(th) {
        for x in x0..(x0 + w).min(tw) {
            img.put_pixel(x, y, color);
        }
    }
}

/// Draw a rectangular bar: flat `track` fill with a 1px `border` outline.
///
/// Returns the interior rectangle `(inner_x, inner_y, inner_w, inner_h)` suitable
/// for subsequent fill calls, where `inner_*` = the 2-pixel-inset region that
/// `draw_bar_fill_*` expects.
fn draw_bar(
    img: &mut ImageBuffer<Rgb<u8>, Vec<u8>>,
    bx: u32,
    by: u32,
    bw: u32,
    bh: u32,
    track: Rgb<u8>,
    border: Rgb<u8>,
) -> (u32, u32, u32, u32) {
    rect_fill(img, bx, by, bw, bh, track);
    rect_fill(img, bx, by, 1, bh, border);
    rect_fill(img, bx + bw - 1, by, 1, bh, border);
    rect_fill(img, bx, by, bw, 1, border);
    rect_fill(img, bx, by + bh - 1, bw, 1, border);
    (bx + 2, by + 2, bw.saturating_sub(4), bh.saturating_sub(4))
}

/// Flat-color fill of a bar interior to `level` (0.0..=1.0 of `inner_w`).
fn draw_bar_fill_solid(
    img: &mut ImageBuffer<Rgb<u8>, Vec<u8>>,
    inner: (u32, u32, u32, u32),
    level: f32,
    color: Rgb<u8>,
) {
    let (ix, iy, iw, ih) = inner;
    let level = level.clamp(0.0, 1.0);
    let fill_w = ((iw as f32) * level).round() as u32;
    let fill_w = fill_w.max(u32::from(level > 0.0)).min(iw);
    rect_fill(img, ix, iy, fill_w, ih, color);
}

/// Per-column gradient fill: `color_at_frac(x/inner_w)` is evaluated for each
/// filled column to produce a horizontal gradient up to `level`.
fn draw_bar_fill_gradient<F>(
    img: &mut ImageBuffer<Rgb<u8>, Vec<u8>>,
    inner: (u32, u32, u32, u32),
    level: f32,
    mut color_at_frac: F,
) where
    F: FnMut(f32) -> Rgb<u8>,
{
    let (ix, iy, iw, ih) = inner;
    let level = level.clamp(0.0, 1.0);
    let fill_w = ((iw as f32) * level).round() as u32;
    let fill_w = fill_w.max(u32::from(level > 0.001)).min(iw);
    for xi in 0..fill_w {
        let frac = (xi as f32 + 0.5) / iw as f32;
        let c = color_at_frac(frac);
        rect_fill(img, ix + xi, iy, 1, ih, c);
    }
}

/// Bitmap text at `scale_num / scale_den` (e.g. 3/2 is 1.5x, ~25% smaller than scale 2).
#[allow(clippy::too_many_arguments)]
fn blit_text_scaled_rational(
    img: &mut ImageBuffer<Rgb<u8>, Vec<u8>>,
    text: &str,
    mut x: u32,
    y: u32,
    scale_num: u32,
    scale_den: u32,
    fg: Rgb<u8>,
    gap: u32,
) {
    debug_assert!(scale_den > 0);
    let tw = img.width();
    let th = img.height();
    let char_w = (8 * scale_num) / scale_den;
    for ch in text.chars() {
        let rows = UnicodeFonts::get(&font8x8::BASIC_FONTS, ch)
            .or_else(|| UnicodeFonts::get(&font8x8::BASIC_FONTS, '?'))
            .expect("font8x8 fallback");
        for row in 0u32..8 {
            let bits = rows[row as usize];
            for col in 0u32..8 {
                let on = bits & (1 << col) != 0;
                if on {
                    let x0 = x + col * scale_num / scale_den;
                    let x1 = x + (col + 1) * scale_num / scale_den;
                    let y0 = y + row * scale_num / scale_den;
                    let y1 = y + (row + 1) * scale_num / scale_den;
                    for py in y0..y1 {
                        for px in x0..x1 {
                            if px < tw && py < th {
                                img.put_pixel(px, py, fg);
                            }
                        }
                    }
                }
            }
        }
        x = x.saturating_add(char_w.saturating_add(gap));
    }
}

fn blit_text_centered_row(
    img: &mut ImageBuffer<Rgb<u8>, Vec<u8>>,
    text: &str,
    y: u32,
    scale: u32,
    fg: Rgb<u8>,
    gap: u32,
) {
    let char_w = 8 * scale;
    let n = text.chars().count() as u32;
    let text_w = n.saturating_mul(char_w).saturating_add(n.saturating_sub(1).saturating_mul(gap));
    let x0 = img.width().saturating_sub(text_w) / 2;
    blit_text_scaled_rational(img, text, x0, y, scale, 1, fg, gap);
}

/// Default playback volume 0.0..=1.0 as a percentage.
pub fn render_system_volume_meter(level: f32) -> DynamicImage {
    let level = level.clamp(0.0, 1.0);
    let pct = (level * 100.0).round() as i32;
    DynamicImage::ImageRgb8(draw_level_meter("SYSTEM", &format!("{pct}%"), level, METER_VALUE_COLOR, None))
}
const VM_GAIN_MIN_DB: f32 = -60.0;
const VM_GAIN_MAX_DB: f32 = 12.0;
/// dB at which the bar color starts blending from green toward red.
const VM_GAIN_GRADIENT_START_DB: f32 = -15.0;

fn vm_bar_color_for_db(db: f32) -> Rgb<u8> {
    let db = db.clamp(VM_GAIN_MIN_DB, VM_GAIN_MAX_DB);
    let green = Rgb([72u8, 200u8, 130u8]);
    let red = Rgb([240u8, 50u8, 55u8]);
    if db <= VM_GAIN_GRADIENT_START_DB {
        green
    } else {
        let span = VM_GAIN_MAX_DB - VM_GAIN_GRADIENT_START_DB;
        let t = ((db - VM_GAIN_GRADIENT_START_DB) / span).clamp(0.0, 1.0);
        let lerp = |a: u8, b: u8| -> u8 { (a as f32 + (b as f32 - a as f32) * t).round() as u8 };
        Rgb([
            lerp(green.0[0], red.0[0]),
            lerp(green.0[1], red.0[1]),
            lerp(green.0[2], red.0[2]),
        ])
    }
}

/// Voicemeeter `Gain` in dB (`VM_GAIN_MIN_DB`..=`VM_GAIN_MAX_DB`), rounded; `label` is the strip/bus name (e.g. `BUS 0`).
pub fn render_voicemeeter_gain_meter(db: f32, label: &str) -> DynamicImage {
    let db = db.clamp(VM_GAIN_MIN_DB, VM_GAIN_MAX_DB);
    let span = VM_GAIN_MAX_DB - VM_GAIN_MIN_DB;
    let n = ((db - VM_GAIN_MIN_DB) / span).clamp(0.0, 1.0);
    let value = format!("{}", db.round() as i32);
    DynamicImage::ImageRgb8(draw_level_meter(label, &value, n, METER_VALUE_COLOR, None))
}

const METER_VALUE_COLOR: Rgb<u8> = Rgb([228u8, 228u8, 228u8]);
const METER_DIM_COLOR: Rgb<u8> = Rgb([90u8, 90u8, 98u8]);

/// Shared look of the volume tiles, top to bottom: dim `title`, large `value`, and
/// a bar filled to `level` (0.0..=1.0). The bar is `flat_fill`, or by default green
/// for the first 5/8 (-15 dB on Voicemeeter), then blending to red.
fn draw_level_meter(
    title: &str,
    value: &str,
    level: f32,
    value_color: Rgb<u8>,
    flat_fill: Option<Rgb<u8>>,
) -> ImageBuffer<Rgb<u8>, Vec<u8>> {
    let (tw, th) = key_size_u32();
    let mut img = ImageBuffer::from_pixel(tw, th, Rgb([0u8, 0u8, 0u8]));

    let n = title.chars().count() as u32;
    if n <= 6 {
        blit_text_centered_row(&mut img, title, 6, 2, METER_DIM_COLOR, 1);
    } else {
        let x = tw.saturating_sub(n * 13 - 1) / 2;
        blit_text_scaled_rational(&mut img, title, x, 8, 3, 2, METER_DIM_COLOR, 1);
    }
    blit_text_centered_row(&mut img, value, 33, 3, value_color, 2);

    let inner = draw_bar(
        &mut img,
        8,
        66,
        tw - 16,
        20,
        Rgb([42u8, 42u8, 42u8]),
        Rgb([130u8, 130u8, 130u8]),
    );
    draw_bar_fill_gradient(&mut img, inner, level, |frac| {
        flat_fill.unwrap_or_else(|| {
            vm_bar_color_for_db(VM_GAIN_MIN_DB + frac * (VM_GAIN_MAX_DB - VM_GAIN_MIN_DB))
        })
    });
    img
}
/// Discord voice-channel user tile: name, listen volume, selection / mute / speaking.
pub fn render_discord_user_tile(
    name: &str,
    volume: i32,
    selected: bool,
    mute: bool,
    speaking: bool,
) -> DynamicImage {
    let (tw, th) = key_size_u32();
    let bg = if selected {
        Rgb([28u8, 32u8, 72u8])
    } else {
        Rgb([12u8, 14u8, 22u8])
    };
    let mut img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_pixel(tw, th, bg);

    let border = if speaking {
        Rgb([72u8, 200u8, 130u8])
    } else if selected {
        Rgb([88u8, 101u8, 242u8])
    } else {
        Rgb([48u8, 52u8, 68u8])
    };
    rect_fill(&mut img, 0, 0, tw, 3, border);
    rect_fill(&mut img, 0, th - 3, tw, 3, border);
    rect_fill(&mut img, 0, 0, 3, th, border);
    rect_fill(&mut img, tw - 3, 0, 3, th, border);

    let name_color = if mute {
        Rgb([160u8, 90u8, 90u8])
    } else {
        Rgb([235u8, 235u8, 235u8])
    };
    blit_user_name(&mut img, name, 27, name_color);

    let level = (volume.clamp(0, 200) as f32) / 200.0;
    let bx = 10u32;
    let bw = tw.saturating_sub(20);
    let by = 48u32;
    let bh = 16u32;
    let inner = draw_bar(
        &mut img,
        bx,
        by,
        bw,
        bh,
        Rgb([42u8, 42u8, 42u8]),
        Rgb([130u8, 130u8, 130u8]),
    );
    let fill = if mute {
        Rgb([120u8, 50u8, 50u8])
    } else if volume > 100 {
        Rgb([240u8, 160u8, 50u8])
    } else {
        Rgb([88u8, 101u8, 242u8])
    };
    draw_bar_fill_solid(&mut img, inner, level, fill);

    let value = if mute {
        "MUTE".to_string()
    } else {
        format!("{:>3}%", volume.clamp(0, 200))
    };
    blit_text_centered_row(&mut img, &value, 74, 2, Rgb([228u8, 228u8, 228u8]), 1);

    DynamicImage::ImageRgb8(img)
}

/// User key with nobody on it: a dim person outline in the frame of a user tile.
pub fn render_discord_empty_tile() -> DynamicImage {
    let (tw, th) = key_size_u32();
    let frame = Rgb([30u8, 33u8, 44u8]);
    let person = Rgb([46u8, 50u8, 66u8]);
    let (cx, cy) = (tw as f32 / 2.0, th as f32 / 2.0);
    let img = ImageBuffer::from_fn(tw, th, |x, y| {
        if x < 3 || y < 3 || x >= tw - 3 || y >= th - 3 {
            return frame;
        }
        let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
        let head = dx.hypot(dy + 14.0) <= 13.0;
        let shoulders = (dx / 25.0).hypot((dy - 27.0) / 22.0) <= 1.0 && dy <= 27.0;
        if head || shoulders { person } else { Rgb([12u8, 14u8, 22u8]) }
    });
    DynamicImage::ImageRgb8(img)
}

/// Status / pager tile used on a `discord_voice` page.
pub fn render_discord_status_tile(title: &str, subtitle: &str) -> DynamicImage {
    let (tw, th) = key_size_u32();
    let mut img: ImageBuffer<Rgb<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(tw, th, Rgb([12u8, 14u8, 22u8]));
    blit_text_centered_row(&mut img, title, 22, 2, Rgb([88u8, 101u8, 242u8]), 1);
    if !subtitle.is_empty() {
        let text = truncate_label(subtitle, usize::MAX);
        // 1.5x when every word fits a line whole, otherwise small.
        let large = wrap_words(&text, NAME_LINE);
        let fits = large.len() <= 3 && text.split_whitespace().all(|w| w.len() <= NAME_LINE);
        let (lines, num, den) = if fits { (large, 3, 2) } else { (wrap_words(&text, 11), 1, 1) };
        let char_px = 8 * num / den;
        for (i, line) in lines.iter().take(4).enumerate() {
            let width = line.len() as u32 * (char_px + 1) - 1;
            let x = tw.saturating_sub(width) / 2;
            let y = 50 + i as u32 * (char_px + 4);
            blit_text_scaled_rational(&mut img, line, x, y, num, den, Rgb([180u8, 180u8, 190u8]), 1);
        }
    }
    DynamicImage::ImageRgb8(img)
}

/// Break ASCII text into lines of at most `width`, splitting only longer words.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.len() + 1 + word.len() <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => {
                let chars: Vec<char> = word.chars().collect();
                lines.extend(chars.chunks(width).map(|c| c.iter().collect::<String>()));
            }
        }
    }
    lines
}

/// Strip tile above the user volume knob, in the look of the other volume tiles
/// plus the name: the selected user's `(name, volume 0..=200, muted)`. With nobody
/// selected: a hint to pick someone, or dashes when there is nobody to pick.
pub fn render_discord_volume_meter(
    user: Option<(&str, i32, bool)>,
    can_select: bool,
) -> DynamicImage {
    const TITLE: &str = "VOICE";
    let img = match user {
        Some((name, volume, mute)) => {
            let volume = volume.clamp(0, 200);
            let level = volume as f32 / 200.0;
            let mut img = if mute {
                draw_level_meter(TITLE, "MUTE", level, METER_VALUE_COLOR, Some(Rgb([120u8, 50u8, 50u8])))
            } else {
                draw_level_meter(TITLE, &format!("{volume}%"), level, METER_VALUE_COLOR, None)
            };
            let name = truncate_label(name, 12);
            blit_text_centered_row(&mut img, &name, 96, 1, Rgb([200u8, 200u8, 210u8]), 1);
            img
        }
        None if can_select => {
            let mut img = draw_level_meter(TITLE, "", 0.0, METER_VALUE_COLOR, None);
            for (y, line) in [(31, "select a"), (47, "person")] {
                let x = img.width().saturating_sub(line.len() as u32 * 13 - 1) / 2;
                blit_text_scaled_rational(&mut img, line, x, y, 3, 2, Rgb([240u8, 160u8, 50u8]), 1);
            }
            img
        }
        None => draw_level_meter(TITLE, "--", 0.0, METER_DIM_COLOR, None),
    };
    DynamicImage::ImageRgb8(img)
}
/// Which page is showing: its name over one dot per page, the current one lit.
/// Too many pages for dots show as `3/12`.
pub fn render_page_indicator(name: &str, index: usize, count: usize) -> DynamicImage {
    let (tw, th) = key_size_u32();
    let mut img: ImageBuffer<Rgb<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(tw, th, Rgb([0u8, 0u8, 0u8]));
    let accent = Rgb([88u8, 101u8, 242u8]);

    // The largest text size the name fits at, as (numerator, denominator).
    let label = truncate_label(name, 12);
    let chars = label.chars().count() as u32;
    let gap = 1u32;
    let width = |num: u32, den: u32| chars * (8 * num / den + gap) - gap;
    let (num, den) = [(3, 1), (2, 1), (3, 2)]
        .into_iter()
        .find(|&(num, den)| width(num, den) <= tw - 8)
        .unwrap_or((1, 1));
    let text_h = 8 * num / den;
    blit_text_scaled_rational(
        &mut img,
        &label,
        tw.saturating_sub(width(num, den)) / 2,
        44u32.saturating_sub(text_h / 2),
        num,
        den,
        Rgb([235u8, 235u8, 235u8]),
        gap,
    );

    let y = 70u32;
    if count <= MAX_DOTS {
        draw_page_dots(&mut img, index, count, y);
    } else {
        blit_text_centered_row(&mut img, &format!("{}/{count}", index + 1), y, 2, accent, 1);
    }
    DynamicImage::ImageRgb8(img)
}

/// Most pages that fit a tile as dots.
const MAX_DOTS: usize = 8;

/// One dot per page, centered, with the one at `index` lit.
fn draw_page_dots(img: &mut ImageBuffer<Rgb<u8>, Vec<u8>>, index: usize, count: usize, y: u32) {
    let (dot, space) = (8u32, 5u32);
    let n = count as u32;
    let x0 = img.width().saturating_sub((n * (dot + space)).saturating_sub(space)) / 2;
    for i in 0..n {
        let color = if i as usize == index { Rgb([88u8, 101u8, 242u8]) } else { Rgb([70u8, 70u8, 78u8]) };
        rect_fill(img, x0 + i * (dot + space), y, dot, dot, color);
    }
}

/// Which group of voice-channel users the keys show, as (number from 1, count),
/// titled like the volume tiles. Dashes when there is nobody.
pub fn render_discord_users_indicator(group: Option<(usize, usize)>) -> DynamicImage {
    let (tw, th) = key_size_u32();
    let mut img = ImageBuffer::from_pixel(tw, th, Rgb([0u8, 0u8, 0u8]));
    blit_text_centered_row(&mut img, "PEOPLE", 6, 2, METER_DIM_COLOR, 1);
    match group {
        Some((page, pages)) => {
            let text = format!("{page}/{pages}");
            let scale = if text.len() <= 4 { 3 } else { 2 };
            blit_text_centered_row(&mut img, &text, 33, scale, METER_VALUE_COLOR, 2);
            if pages <= MAX_DOTS {
                draw_page_dots(&mut img, page - 1, pages, 72);
            }
        }
        None => blit_text_centered_row(&mut img, "--", 33, 3, METER_DIM_COLOR, 2),
    }
    DynamicImage::ImageRgb8(img)
}

/// Longest name line that fits a tile at 1.5x.
const NAME_LINE: usize = 8;

/// Draw a user name centered on `center_y`: large when short, otherwise smaller
/// and on two lines when needed.
fn blit_user_name(
    img: &mut ImageBuffer<Rgb<u8>, Vec<u8>>,
    name: &str,
    center_y: u32,
    fg: Rgb<u8>,
) {
    let lines = wrap_name(name);
    if lines.len() == 1 && lines[0].chars().count() <= 6 {
        blit_text_centered_row(img, &lines[0], center_y - 8, 2, fg, 1);
        return;
    }
    let (char_px, line_gap) = (12u32, 4u32);
    let n = lines.len() as u32;
    let mut y = center_y - (n * (char_px + line_gap) - line_gap) / 2;
    for line in &lines {
        let width = line.chars().count() as u32 * (char_px + 1) - 1;
        let x = img.width().saturating_sub(width) / 2;
        blit_text_scaled_rational(img, line, x, y, 3, 2, fg, 1);
        y += char_px + line_gap;
    }
}

/// Split a name into one or two lines of at most [`NAME_LINE`] characters,
/// preferably at a separator. Names too long even for that end in `..`.
fn wrap_name(name: &str) -> Vec<String> {
    let mut chars: Vec<char> = truncate_label(name.trim(), usize::MAX).chars().collect();
    let n = chars.len();
    if n <= NAME_LINE {
        return vec![chars.into_iter().collect()];
    }
    for i in (1..=NAME_LINE).rev() {
        // A space disappears at the break; other separators stay on line one.
        let (first_end, second_start) = match chars[i] {
            ' ' => (i, i + 1),
            '_' | '-' | '.' if i < NAME_LINE => (i + 1, i + 1),
            _ => continue,
        };
        if (1..=NAME_LINE).contains(&(n - second_start)) {
            return vec![
                chars[..first_end].iter().collect(),
                chars[second_start..].iter().collect(),
            ];
        }
    }
    if n > 2 * NAME_LINE {
        chars.truncate(2 * NAME_LINE - 2);
        chars.extend(['.', '.']);
    }
    let (first, second) = chars.split_at(chars.len().div_ceil(2));
    vec![first.iter().collect(), second.iter().collect()]
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            break;
        }
        if ch.is_ascii() {
            out.push(ch);
        } else {
            out.push('?');
        }
    }
    if out.is_empty() {
        "?".to_string()
    } else {
        out
    }
}

/// Placeholder when a volume source is unavailable (e.g. Voicemeeter on non-Windows).
#[cfg(not(windows))]
pub fn render_volume_stub(message: &str) -> DynamicImage {
    let (tw, th) = key_size_u32();
    let mut img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_pixel(tw, th, Rgb([24u8, 20u8, 28u8]));
    blit_text_centered_row(
        &mut img,
        message,
        th / 2 - 4,
        1,
        Rgb([180u8, 140u8, 100u8]),
        1,
    );
    DynamicImage::ImageRgb8(img)
}

/// Rasterise an SVG file to a `DynamicImage` at exactly `w`x`h` pixels.
/// The SVG is scaled uniformly to fit inside the target while preserving
/// aspect ratio, centered on an opaque black background (since the N4
/// displays do not do alpha).
fn load_svg(path: &Path, w: u32, h: u32) -> Result<DynamicImage> {
    let data = std::fs::read(path).with_context(|| format!("read svg {}", path.display()))?;
    let opts = usvg::Options::default();
    let tree = usvg::Tree::from_data(&data, &opts)
        .with_context(|| format!("parse svg {}", path.display()))?;

    let svg_size = tree.size();
    let scale = (w as f32 / svg_size.width()).min(h as f32 / svg_size.height());
    let tx = (w as f32 - svg_size.width() * scale) * 0.5;
    let ty = (h as f32 - svg_size.height() * scale) * 0.5;

    let mut pixmap = tiny_skia::Pixmap::new(w, h)
        .ok_or_else(|| anyhow!("failed to allocate {w}x{h} pixmap"))?;
    pixmap.fill(tiny_skia::Color::BLACK);

    let transform = tiny_skia::Transform::from_scale(scale, scale).post_translate(tx, ty);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // tiny_skia stores premultiplied RGBA. Because we pre-filled the pixmap
    // with opaque black, every pixel ends up fully opaque and the
    // premultiplied channels equal the final composited RGB - just copy
    // them straight out with alpha forced to 255.
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for px in pixmap.pixels() {
        rgba.extend_from_slice(&[px.red(), px.green(), px.blue(), 255]);
    }
    let buf = image::RgbaImage::from_raw(w, h, rgba)
        .ok_or_else(|| anyhow!("could not build rgba image"))?;
    Ok(DynamicImage::ImageRgba8(buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text_breaks_between_words() {
        assert_eq!(wrap_words("join a channel", 8), ["join a", "channel"]);
        assert_eq!(wrap_words("abcdefghijk", 8), ["abcdefgh", "ijk"]);
    }

    #[test]
    fn names_wrap_within_the_tile() {
        assert_eq!(wrap_name("Bob"), ["Bob"]);
        assert_eq!(wrap_name("truelect"), ["truelect"]);
        assert_eq!(wrap_name("truelecter"), ["truel", "ecter"]);
        assert_eq!(wrap_name("John Smithson"), ["John", "Smithson"]);
        assert_eq!(wrap_name("dark_knight"), ["dark_", "knight"]);
        assert_eq!(wrap_name("averyveryverylongname"), ["averyver", "yveryl.."]);
        for name in ["a b c d e f g h i j k", "12345678 ", "_________", "x-y-z-x-y-z-x-y-z", ""] {
            let lines = wrap_name(name);
            assert!(lines.len() <= 2, "{name:?}");
            assert!(lines.iter().all(|l| (1..=NAME_LINE).contains(&l.chars().count())), "{name:?}: {lines:?}");
        }
    }
}
