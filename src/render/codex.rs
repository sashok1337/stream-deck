use super::{
    Bar, Fonts, WHITE, key, label,
    text::{Align, aligned},
    weekly_only,
};
use crate::{forecast::Display, model::Limits};
use image::{Rgb, RgbImage};

const DIM: [u8; 3] = [0x66; 3];

// Only compare values that can affect pixels. In particular, observations of
// the same quota and the seconds within a countdown minute need no redraw.
#[derive(PartialEq)]
struct Visible {
    personal: Option<(f64, bool, i64)>,
    forecast: Display,
}
impl Visible {
    fn at(data: Limits, now: i64) -> Self {
        let personal = data.codex.filter(|w| w.current(now)).map(|w| {
            let seconds = w.reset.unwrap_or(now) - now;
            let tick = match seconds {
                ..=0 => -1,
                1..86400 => seconds / 60,
                _ => seconds / 3600 * 60,
            };
            (w.used, w.stale(now), tick)
        });
        Self {
            personal,
            forecast: data.forecast.visible(now.saturating_mul(1000)),
        }
    }
}

#[derive(Default)]
pub struct CodexKey(Option<(Visible, RgbImage)>);
impl CodexKey {
    pub fn image(&mut self, fonts: &Fonts, data: Limits, now: i64) -> &RgbImage {
        let visible = Visible::at(data, now);
        if self.0.as_ref().is_none_or(|(last, _)| *last != visible) {
            let pixels = if visible.forecast == Display::Disabled {
                weekly_only(fonts, data, now)
            } else {
                render(fonts, &Bar::at(data.codex, now), visible.forecast)
            };
            self.0 = Some((visible, pixels));
        }
        &self.0.as_ref().unwrap().1
    }
}

fn render(fonts: &Fonts, bar: &Bar, forecast: Display) -> RgbImage {
    let mut img = key([0x11; 3]);
    aligned(
        &mut img,
        &fonts.bold,
        "Codex",
        [6, 7, 38, 12],
        WHITE,
        false,
        Align::Left,
    );
    let color = if bar.percent == "--" { DIM } else { WHITE };
    aligned(
        &mut img,
        &fonts.bold,
        &bar.percent,
        [51, 6, 39, 13],
        color,
        false,
        Align::Right,
    );
    bar.draw(&mut img, fonts, 23, [0x28; 3], [0x7d; 3]);
    for x in 6..90 {
        img.put_pixel(x, 48, Rgb([0x33; 3]));
    }
    label(
        &mut img,
        &fonts.bold,
        "Reset in 24h",
        [5, 54, 86, 10],
        [0xa0; 3],
        false,
    );
    if let Display::Percent(value) = forecast {
        label(
            &mut img,
            &fonts.heavy,
            &format!("{value}%"),
            [5, 68, 86, 23],
            WHITE,
            false,
        );
    } else {
        label(&mut img, &fonts.bold, "—", [32, 78, 32, 3], DIM, false);
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{device, forecast::Reading, model::Window};
    use std::sync::LazyLock;
    static FONTS: LazyLock<Fonts> = LazyLock::new(|| Fonts::load().unwrap());
    const NOW: i64 = 1000;

    fn inputs(used: f64, prob: u8) -> Limits {
        Limits {
            codex: Window::new(used, NOW + 3601, NOW * 1000),
            forecast: Reading::new(prob, NOW * 1000, 600),
            ..Default::default()
        }
    }

    #[test]
    fn native_extremes_fit_and_remain_monochrome() {
        let mut key = CodexKey::default();
        for used in [0, 38, 92, 100] {
            let pixels = key.image(&FONTS, inputs(used.into(), used), NOW);
            assert_eq!(pixels.dimensions(), (96, 96));
            assert!(pixels.enumerate_pixels().all(|(x, y, p)| {
                p[0] == p[1]
                    && p[1] == p[2]
                    && (p[0] == 0x11 || ((5..91).contains(&x) && (6..91).contains(&y)))
            }));
            assert!((44..51).all(|x| (6..20).all(|y| pixels[(x, y)][0] == 0x11)));
            assert_eq!(pixels[(6, 33)][0], if used == 0 { 0x28 } else { 0x7d });
            assert_eq!(pixels[(89, 33)][0], if used == 100 { 0x7d } else { 0x28 });
            let proof = device::proof(pixels, false).unwrap();
            assert!(proof.pixels().all(|p| p[0] == p[1] && p[1] == p[2]));
        }
    }
    #[test]
    fn availability_and_expiration_are_independent() {
        let mut key = CodexKey::default();
        let data = inputs(38., 84);
        let top = |p: &RgbImage| image::imageops::crop_imm(p, 0, 0, 96, 48).to_image();
        let bottom = |p: &RgbImage| image::imageops::crop_imm(p, 0, 49, 96, 47).to_image();
        let both = key.image(&FONTS, data, NOW).clone();
        let missing = key
            .image(
                &FONTS,
                Limits {
                    forecast: Reading::Missing,
                    ..data
                },
                NOW,
            )
            .clone();
        let no_personal = key
            .image(
                &FONTS,
                Limits {
                    codex: None,
                    ..data
                },
                NOW,
            )
            .clone();
        let neither = key.image(&FONTS, Limits::default(), NOW);
        assert_eq!(top(&both), top(&missing));
        assert_eq!(bottom(&both), bottom(&no_personal));
        assert_eq!(bottom(neither), bottom(&missing));
        assert_eq!(top(neither), top(&no_personal));
        assert_ne!(top(neither), top(&both));
        assert_ne!(bottom(neither), bottom(&both));
        assert_eq!(bottom(key.image(&FONTS, data, NOW + 601)), bottom(&missing));
        assert_eq!(
            key.image(
                &FONTS,
                Limits {
                    forecast: Reading::Disabled,
                    ..data
                },
                NOW
            ),
            &weekly_only(&FONTS, data, NOW)
        );
    }
    #[test]
    fn reuses_unchanged_pixels_until_a_visible_countdown_step() {
        let mut key = CodexKey::default();
        let data = inputs(38., 84);
        let first = key.image(&FONTS, data, NOW).clone();
        let ptr = key.image(&FONTS, data, NOW).as_ptr();
        assert_eq!(ptr, key.image(&FONTS, data, NOW + 1).as_ptr());
        assert_ne!(key.image(&FONTS, data, NOW + 2), &first);
        let zero = inputs(0., 0);
        let zero = key.image(&FONTS, zero, NOW).clone();
        assert_ne!(key.image(&FONTS, Limits::default(), NOW), &zero);
    }
}
