use super::{Color, blend};
use anyhow::{Context, Result};
use fontdue::Font;
use image::{
    GrayImage, Luma, RgbImage,
    imageops::{self, FilterType},
};
use std::sync::Arc;

pub struct Fonts {
    pub bold: Arc<Font>,
    pub heavy: Arc<Font>,
    pub condensed: Arc<Font>,
}

fn load(name: &str) -> Option<Font> {
    let path = format!("/System/Library/Fonts/Supplemental/{name}.ttf");
    std::fs::read(path)
        .ok()
        .and_then(|b| Font::from_bytes(b, Default::default()).ok())
}

impl Fonts {
    pub fn load() -> Result<Self> {
        let bold = load("Arial Bold")
            .or_else(|| load("Verdana Bold"))
            .or_else(|| {
                let bytes = std::fs::read("/System/Library/Fonts/Helvetica.ttc").ok()?;
                Font::from_bytes(
                    bytes,
                    fontdue::FontSettings {
                        collection_index: 1,
                        ..Default::default()
                    },
                )
                .ok()
            })
            .context("No supported macOS fonts found")?;
        Ok(Self::with_faces(
            Arc::new(bold),
            load("Arial Black"),
            load("Arial Narrow Bold"),
        ))
    }

    fn with_faces(bold: Arc<Font>, heavy: Option<Font>, condensed: Option<Font>) -> Self {
        Self {
            heavy: heavy.map(Arc::new).unwrap_or_else(|| bold.clone()),
            condensed: condensed.map(Arc::new).unwrap_or_else(|| bold.clone()),
            bold,
        }
    }
}

// Measure ink rather than the line height, so tight black-on-orange type and
// small labels use the same fitting rules. Reserve equal advances for digits.
pub fn label(
    img: &mut RgbImage,
    font: &Font,
    text: &str,
    bounds: [u32; 4],
    color: Color,
    outline: bool,
) {
    aligned(img, font, text, bounds, color, outline, Align::Center)
}

pub enum Align {
    Left,
    Center,
    Right,
}

pub fn aligned(
    img: &mut RgbImage,
    font: &Font,
    text: &str,
    [x, y, w, h]: [u32; 4],
    color: Color,
    outline: bool,
    align: Align,
) {
    const EM: f32 = 64.;
    let digit = font.metrics('0', EM).advance_width;
    let mut pen = 0.0_f32;
    let mut glyphs = Vec::new();
    let (mut left, mut top, mut right, mut bottom) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for c in text.chars() {
        let (m, alpha) = font.rasterize(c, EM);
        let advance = if c.is_ascii_digit() {
            digit
        } else {
            m.advance_width
        };
        let gx = (pen + (advance - m.advance_width) / 2.).round() as i32 + m.xmin;
        let gy = -m.ymin - m.height as i32;
        pen += advance;
        if m.width == 0 || m.height == 0 {
            continue;
        }
        left = left.min(gx);
        right = right.max(gx + m.width as i32);
        top = top.min(gy);
        bottom = bottom.max(gy + m.height as i32);
        glyphs.push((gx, gy, m, alpha));
    }
    if glyphs.is_empty() {
        return;
    }
    let mut mask = GrayImage::new((right - left) as u32, (bottom - top) as u32);
    for (gx, gy, m, alpha) in glyphs {
        for (i, a) in alpha.into_iter().enumerate() {
            let px = mask.get_pixel_mut(
                (gx - left) as u32 + (i % m.width) as u32,
                (gy - top) as u32 + (i / m.width) as u32,
            );
            px[0] = px[0].max(a);
        }
    }
    let (y, h) = if text == "--" {
        (y + h / 2 - 1, (h / 6).max(2))
    } else {
        (y, h)
    };
    let natural = mask.width() as f32 * h as f32 / mask.height() as f32;
    let width = w.min(natural.round() as u32);
    let height = h.min((h as f32 * w as f32 / (natural * 0.80)).round() as u32);
    let mask = imageops::resize(&mask, width, height, FilterType::Lanczos3);
    let ox = x + match align {
        Align::Left => 0,
        Align::Center => (w - width) / 2,
        Align::Right => w - width,
    };
    let oy = y + (h - height) / 2;
    if outline {
        for (i, j, Luma([a])) in mask.enumerate_pixels() {
            for (dx, dy) in [(0, 1), (2, 1), (1, 0), (1, 2)] {
                blend(
                    img.get_pixel_mut(ox + i + dx - 1, oy + j + dy - 1),
                    [0; 3],
                    *a as f32 / 320.,
                );
            }
        }
    }
    for (i, j, Luma([a])) in mask.enumerate_pixels() {
        blend(img.get_pixel_mut(ox + i, oy + j), color, *a as f32 / 255.);
    }
}

#[test]
fn fallback_faces_share_the_parsed_font() {
    let bold = Fonts::load().unwrap().bold;
    let fonts = Fonts::with_faces(bold, None, None);
    assert!(Arc::ptr_eq(&fonts.bold, &fonts.heavy));
    assert!(Arc::ptr_eq(&fonts.bold, &fonts.condensed));
}
