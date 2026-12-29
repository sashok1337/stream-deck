mod meeting;
pub use meeting::{meeting, reminder};
mod codex;
mod mic;
pub use codex::CodexKey;
pub use mic::icon as microphone;
mod text;
use crate::model::{History, Limits, Metrics, SAMPLES, Window, countdown};
use chrono::NaiveDateTime;
use image::{Rgb, RgbImage};
use std::sync::{Arc, LazyLock};
pub use text::Fonts;
use text::label;

type Color = [u8; 3];
const WHITE: Color = [255; 3];
const BLACK: Color = [0; 3];
pub const ORANGE: Color = [0xee, 0x44, 0x23];
const HIGH_USAGE: f64 = 90.;
pub type Keys = [Arc<RgbImage>; 8];
static BLANK: LazyLock<Arc<RgbImage>> = LazyLock::new(|| Arc::new(key(BLACK)));

fn blend(px: &mut Rgb<u8>, color: Color, alpha: f32) {
    for (v, c) in px.0.iter_mut().zip(color) {
        *v = (*v as f32 * (1. - alpha) + c as f32 * alpha).round() as u8;
    }
}

fn key(color: Color) -> RgbImage {
    RgbImage::from_pixel(96, 96, Rgb(color))
}

fn graph_y(percent: f32) -> f32 {
    90. - percent.clamp(0., 100.) * 0.26
}

fn graph(img: &mut RgbImage, history: &History) {
    let values = history.samples();
    if values.is_empty() {
        return;
    }
    // Map 60 fixed slots to the plot width. Missing history stays blank.
    for x in 6..=89 {
        let t = (x - 6) as f32 / 83. * (SAMPLES - 1) as f32 - (SAMPLES - values.len()) as f32;
        if t < 0. {
            continue;
        }
        let i = t.floor() as usize;
        let a = values[i];
        let b = values.get(i + 1).copied().unwrap_or(a);
        let line = graph_y(a + (b - a) * t.fract());
        for y in 63..=91 {
            let px = img.get_pixel_mut(x, y);
            let d = y as f32 - line;
            if d >= 0. && y <= 90 {
                *px = Rgb([0x20, 0x4f, 0x2a]);
            }
            blend(px, [0x3c, 0xd1, 0x5d], (1.45 - d.abs()).clamp(0., 1.));
        }
    }
}

fn meter(fonts: &Fonts, heading: &str, value: &str, history: &History, height: u32) -> RgbImage {
    let mut img = key([0x17; 3]);
    let width = if heading.starts_with("RAM ") { 74 } else { 28 };
    label(
        &mut img,
        &fonts.bold,
        heading,
        [8, 9, width, 12],
        [0xb6; 3],
        false,
    );
    label(
        &mut img,
        &fonts.bold,
        value,
        [6, 42 - height / 2, 84, height],
        WHITE,
        false,
    );
    graph(&mut img, history);
    img
}

#[derive(PartialEq)]
struct Bar {
    used: f64,
    percent: String,
    remaining: String,
}

impl Bar {
    fn at(window: Option<Window>, now: i64) -> Self {
        if let Some(window) = window.filter(|w| w.current(now)) {
            let stale = if window.stale(now) { "~" } else { "" };
            Self {
                used: window.used,
                percent: format!("{stale}{:.0}%", window.used),
                remaining: window
                    .reset
                    .map_or_else(|| "--".into(), |t| countdown(t - now)),
            }
        } else {
            Self {
                used: 0.,
                percent: "--".into(),
                remaining: "--".into(),
            }
        }
    }

    fn draw(&self, img: &mut RgbImage, fonts: &Fonts, y: u32, track: Color, fill: Color) {
        let end = 84. * self.used as f32 / 100.;
        for j in 0..20 {
            for i in 0..84 {
                let x = (i as f32 + 0.5 - 42.).abs();
                let dy = ((j as f32 + 0.5 - 10.).abs() - 5.).max(0.);
                let dx = (x - 37.).max(0.);
                let alpha = (5.5 - dx.hypot(dy)).clamp(0., 1.);
                let px = img.get_pixel_mut(i + 6, y + j);
                let mut color = Rgb(track);
                blend(&mut color, fill, (end - i as f32).clamp(0., 1.));
                blend(px, color.0, alpha);
            }
        }
        label(
            img,
            &fonts.bold,
            &self.remaining,
            [10, y + 5, 76, 11],
            WHITE,
            true,
        );
    }
}

fn claude_bars(limits: Limits, now: i64) -> [Bar; 2] {
    [limits.claude.five_hour, limits.claude.seven_day].map(|w| Bar::at(w, now))
}

fn claude(fonts: &Fonts, bars: &[Bar; 2]) -> RgbImage {
    let mut img = key([0x21, 0x1d, 0x1a]);
    for (y, title, bar) in [(8, "Session", &bars[0]), (51, "Week", &bars[1])] {
        label(
            &mut img,
            &fonts.bold,
            &bar.percent,
            [5, y, 34, 10],
            WHITE,
            false,
        );
        label(
            &mut img,
            &fonts.bold,
            title,
            [44, y, 47, 10],
            [0xda, 0xce, 0xc8],
            false,
        );
        let fill = if bar.used >= HIGH_USAGE {
            [0xf3, 0x57, 0x50]
        } else {
            [0xe6, 0x81, 0x5a]
        };
        bar.draw(&mut img, fonts, y + 15, [0x37, 0x2c, 0x29], fill);
    }
    img
}

fn weekly_only(fonts: &Fonts, limits: Limits, now: i64) -> RgbImage {
    let mut img = key([0x11; 3]);
    let bar = Bar::at(limits.codex, now);
    label(
        &mut img,
        &fonts.bold,
        "Codex",
        [6, 7, 84, 12],
        [0xd5; 3],
        false,
    );
    label(
        &mut img,
        &fonts.bold,
        &bar.percent,
        [6, 25, 84, 23],
        WHITE,
        false,
    );
    label(
        &mut img,
        &fonts.bold,
        "Week",
        [6, 54, 84, 10],
        [0xd5; 3],
        false,
    );
    bar.draw(&mut img, fonts, 69, [0x28; 3], [0x7d; 3]);
    img
}

// Only pixels are cached. The live frame always carries the newest device
// generation, Teams state and launch target, even on a cache hit.
#[derive(Default)]
pub struct KeyCache {
    codex: CodexKey,
    claude: Option<([Bar; 2], Arc<RgbImage>)>,
    mic: Option<(crate::audio::State, Arc<RgbImage>)>,
    meeting: Option<(crate::calendar::View, Arc<RgbImage>)>,
}

fn cached<T: PartialEq>(
    slot: &mut Option<(T, Arc<RgbImage>)>,
    state: T,
    draw: impl FnOnce(&T) -> RgbImage,
) -> &Arc<RgbImage> {
    if slot.as_ref().is_none_or(|(last, _)| *last != state) {
        let pixels = draw(&state);
        *slot = Some((state, Arc::new(pixels)));
    }
    &slot.as_ref().unwrap().1
}

pub fn keys(
    fonts: &Fonts,
    metrics: &Metrics,
    limits: Limits,
    now: i64,
    cache: &mut KeyCache,
    bottom: Option<(crate::audio::State, crate::calendar::View)>,
) -> Keys {
    let cpu = metrics
        .cpu
        .samples()
        .back()
        .map_or_else(|| "--".into(), |v| format!("{v:.0}%"));
    let (ram, used) = metrics.ram_text();
    let (mic, event) = match bottom {
        Some((inputs, view)) => (
            cached(&mut cache.mic, inputs, |s| microphone(fonts, *s)).clone(),
            cached(&mut cache.meeting, view, |v| meeting(fonts, v)).clone(),
        ),
        None => (BLANK.clone(), BLANK.clone()),
    };
    [
        meter(fonts, "CPU", &cpu, &metrics.cpu, 22).into(),
        meter(fonts, &ram, &used, &metrics.ram, 17).into(),
        cached(&mut cache.claude, claude_bars(limits, now), |bars| {
            claude(fonts, bars)
        })
        .clone(),
        cache.codex.image(fonts, limits, now).clone(),
        mic,
        event,
        BLANK.clone(),
        BLANK.clone(),
    ]
}

pub fn clock(fonts: &Fonts, time: NaiveDateTime) -> RgbImage {
    let mut img = RgbImage::from_pixel(248, 58, Rgb(ORANGE));
    for (x, y, px) in img.enumerate_pixels_mut() {
        if !(3..245).contains(&x) || !(3..55).contains(&y) {
            *px = Rgb([0xdf, 0xc7, 0xb4]);
        }
    }
    label(
        &mut img,
        &fonts.heavy,
        &time.format("%H:%M").to_string(),
        [12, 11, 115, 36],
        BLACK,
        false,
    );
    label(
        &mut img,
        &fonts.condensed,
        &time.format("%A").to_string(),
        [137, 10, 99, 17],
        BLACK,
        false,
    );
    label(
        &mut img,
        &fonts.condensed,
        &time.format("%d/%m/%Y").to_string(),
        [137, 31, 99, 16],
        BLACK,
        false,
    );
    img
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use std::sync::LazyLock;
    static FONTS: LazyLock<Fonts> = LazyLock::new(|| Fonts::load().unwrap());

    #[test]
    fn fixed_scale_right_alignment_and_ring_capacity() {
        assert_eq!([graph_y(0.), graph_y(50.), graph_y(100.)], [90., 77., 64.]);
        let mut h = History::default();
        h.push(50.);
        let mut img = key(BLACK);
        graph(&mut img, &h);
        assert_eq!(img[(89, 77)], Rgb([0x3c, 0xd1, 0x5d]));
        assert_eq!(img[(6, 77)], Rgb(BLACK));
        for v in 1..=60 {
            h.push(v as f32);
        }
        assert_eq!(h.samples().len(), 60);
        assert_eq!(h.samples()[0], 1.);
        assert_eq!(h.samples()[59], 60.);
    }
    #[test]
    fn absent_zero_stale_and_reset_are_distinct() {
        let w = Window::new(0., 2000, 1_000_000);
        assert_eq!(Bar::at(w, 1899).percent, "0%");
        assert_eq!(Bar::at(w, 1900).percent, "~0%");
        assert_eq!(Bar::at(w, 1999).remaining, "<1m");
        assert_eq!(Bar::at(w, 2000).percent, "--");
        assert_eq!(Bar::at(None, 1000).remaining, "--");
    }
    #[test]
    fn cached_tiles_follow_visible_changes_only() {
        use crate::{audio::State, calendar::View};
        let mut cache = KeyCache::default();
        let mut data = Limits::default();
        data.claude.five_hour = Window::new(1., 2000, 1_000_000);
        let mut draw = |data, now, mic| {
            let pixels = keys(
                &FONTS,
                &Metrics::default(),
                data,
                now,
                &mut cache,
                Some((mic, View::Empty)),
            );
            (
                pixels,
                cache.claude.as_ref().unwrap().1.as_ptr(),
                cache.mic.as_ref().unwrap().1.as_ptr(),
            )
        };
        let (initial, bars, mic) = draw(data, 1000, State::Live);
        data.claude.five_hour.as_mut().unwrap().observed_ms += 1000;
        let (same, bars2, mic2) = draw(data, 1001, State::Live);
        assert_eq!((bars, mic), (bars2, mic2));
        assert_eq!(initial, same);
        for i in 2..8 {
            assert!(Arc::ptr_eq(&initial[i], &same[i]));
        }
        let (minute, _, _) = draw(data, 1041, State::Muted);
        assert_ne!(minute[2], initial[2]);
        assert_ne!(minute[4], initial[4]);
        for now in [1900, 1901, 2000] {
            let (pixels, _, _) = draw(data, now, State::Muted);
            assert_eq!(*pixels[2], claude(&FONTS, &claude_bars(data, now)));
        }
    }

    #[test]
    fn bar_edges_and_threshold() {
        let mut data = Limits::default();
        for (used, start, end) in [
            (0., [0x37, 0x2c, 0x29], [0x37, 0x2c, 0x29]),
            (50., [0xe6, 0x81, 0x5a], [0x37, 0x2c, 0x29]),
            (90., [0xf3, 0x57, 0x50], [0x37, 0x2c, 0x29]),
            (100., [0xf3, 0x57, 0x50], [0xf3, 0x57, 0x50]),
        ] {
            data.claude.five_hour = Window::new(used, 8000, 1_000_000);
            data.codex = data.claude.five_hour;
            let img = claude(&FONTS, &claude_bars(data, 1000));
            assert_eq!(img[(6, 33)], Rgb(start));
            assert_eq!(img[(89, 33)], Rgb(end));
            assert_eq!(img[(6, 76)], Rgb([0x37, 0x2c, 0x29]));
            let gray = weekly_only(&FONTS, data, 1000);
            assert!(gray.pixels().all(|p| p[0] == p[1] && p[1] == p[2]));
        }
    }
    #[test]
    fn wednesday_midnight_changes_both_blocks_and_fits() {
        let t = NaiveDate::from_ymd_opt(2026, 12, 30)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        assert_eq!(t.format("%A").to_string(), "Wednesday");
        let before = clock(&FONTS, t - chrono::Duration::seconds(1));
        let after = clock(&FONTS, t);
        assert_eq!(after.dimensions(), (248, 58));
        for (x, y, w, h) in [(12, 11, 115, 36), (137, 10, 99, 17), (137, 31, 99, 16)] {
            let crop = |img: &RgbImage| image::imageops::crop_imm(img, x, y, w, h).to_image();
            assert_ne!(crop(&before), crop(&after));
            assert!(crop(&after).pixels().any(|p| p.0 == BLACK));
        }
        assert!(after.enumerate_pixels().all(|(x, y, p)| p.0 != BLACK
            || ((12..127).contains(&x) || (137..236).contains(&x)) && (10..47).contains(&y)));
    }
}
