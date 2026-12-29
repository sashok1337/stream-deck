mod calendar;
use crate::{
    device,
    model::{Claude, Limits, Metrics, Window},
    render::{self, Fonts, IDLE_LED},
};
use anyhow::Result;
use chrono::NaiveDate;
use image::{
    Rgb, RgbImage,
    imageops::{self, FilterType},
};
use std::path::Path;

fn composite(keys: &render::Keys, lcd: &RgbImage, right: [u8; 3]) -> RgbImage {
    let mut img = RgbImage::from_pixel(434, 282, Rgb([38; 3]));
    for (i, key) in keys.iter().enumerate() {
        imageops::replace(
            &mut img,
            key.as_ref(),
            10 + 106 * (i % 4) as i64,
            10 + 106 * (i / 4) as i64,
        );
    }
    imageops::replace(&mut img, lcd, 93, 214);
    for (x, color) in [(20, IDLE_LED), (354, right)] {
        for j in 0..6 {
            for i in 0..60 {
                img.put_pixel(x + i, 240 + j, Rgb(color));
            }
        }
    }
    img
}

fn fixture() -> (Metrics, Limits, chrono::NaiveDateTime) {
    let time = NaiveDate::from_ymd_opt(2026, 12, 29)
        .unwrap()
        .and_hms_opt(10, 22, 0)
        .unwrap();
    let now = time.and_utc().timestamp();
    let window = |used, mins| Window::new(used, now + mins * 60i64, now * 1000);
    let limits = Limits {
        claude: Claude {
            five_hour: window(16., 213i64),
            seven_day: window(92., 963i64),
        },
        codex: window(38., 7560i64),
        forecast: crate::forecast::Reading::new(84, now * 1000, 600),
    };
    let mut metrics = Metrics::default();
    for value in [
        1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 2, 9, 7, 5, 3, 2, 2, 3, 5, 6, 6, 5, 6, 6, 7, 3,
        3, 4, 3, 3, 5, 9, 8, 7, 6, 5, 3, 3, 5, 3, 2, 1, 3, 6, 7, 9, 8, 6, 4, 5, 6, 6, 5, 4, 3, 2,
    ] {
        metrics.cpu.push(value as f32);
    }
    for i in 0..60 {
        let mb = match i {
            22..26 => 20700,
            26..32 => 20500,
            32..46 => 20250,
            46..56 => 20400,
            _ => 20200,
        };
        metrics.memory(mb * 1_000_000, 36_000_000_000);
    }
    (metrics, limits, time)
}

pub fn export() -> Result<()> {
    let output = Path::new("target/preview");
    std::fs::create_dir_all(output)?;
    let fonts = Fonts::load()?;
    let (metrics, mut limits, time) = fixture();
    let enabled = crate::forecast::Config::load()?.enabled;
    if !enabled {
        limits.forecast = crate::forecast::Reading::Disabled;
    }
    codex_scenarios(&output.join("codex"), &fonts, time.and_utc().timestamp())?;
    use crate::audio::State as Inputs;
    let mut keys = render::keys(
        &fonts,
        &metrics,
        limits,
        time.and_utc().timestamp(),
        &mut render::KeyCache::default(),
        None,
    );
    keys[4] = render::microphone(&fonts, Inputs::Muted).into();
    calendar::export(&output.join("calendar"), &fonts, time, &mut keys)?;
    let clock = render::clock(&fonts, time);
    for (i, key) in keys.iter().enumerate() {
        key.save(output.join(format!("key-{i}.png")))?;
    }
    clock.save(output.join("infobar.png"))?;
    let layout = composite(&keys, &clock, IDLE_LED);
    layout.save(output.join("composite.png"))?;
    imageops::resize(
        &layout,
        layout.width() * 4,
        layout.height() * 4,
        FilterType::Nearest,
    )
    .save(output.join("composite-4x.png"))?;
    for key in &mut keys {
        *key = device::proof(key, false)?.into();
    }
    composite(&keys, &device::proof(&clock, true)?, IDLE_LED)
        .save(output.join("jpeg-proof.png"))?;
    // Inspect the longest labels and distinguish a missing observation from 0%.
    let mut extremes = Metrics::default();
    extremes.cpu.push(100.);
    extremes.memory(512_000_000_000, 512_000_000_000);
    let midnight = time
        .date()
        .succ_opt()
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    let now = midnight.and_utc().timestamp();
    let extremes_limits = Limits {
        claude: Claude {
            five_hour: Window::new(100., now + 15, (now - 900) * 1000),
            seven_day: Window::new(0., now + 604800, now * 1000),
        },
        codex: None,
        forecast: if enabled {
            crate::forecast::Reading::Missing
        } else {
            crate::forecast::Reading::Disabled
        },
    };
    let mut keys = render::keys(
        &fonts,
        &extremes,
        extremes_limits,
        now,
        &mut render::KeyCache::default(),
        None,
    );
    keys[4] = render::microphone(&fonts, Inputs::Mixed).into();
    keys[5] = render::meeting(&fonts, &crate::calendar::View::NoAccess).into();
    composite(&keys, &render::clock(&fonts, midnight), IDLE_LED)
        .save(output.join("edge-cases.png"))?;
    let mut strip = RgbImage::from_pixel(520, 112, Rgb([38; 3]));
    for (i, (name, inputs)) in [
        ("live", Inputs::Live),
        ("muted", Inputs::Muted),
        ("mixed", Inputs::Mixed),
        ("partial", Inputs::PartialMuted),
        ("unavailable", Inputs::Unavailable),
    ]
    .into_iter()
    .enumerate()
    {
        let image = render::microphone(&fonts, inputs);
        image.save(output.join(format!("inputs-{name}.png")))?;
        imageops::replace(&mut strip, &image, 4 + 104 * i as i64, 8);
    }
    strip.save(output.join("microphone.png"))?;
    println!("Wrote {}", output.canonicalize()?.display());
    Ok(())
}

fn codex_scenarios(dir: &Path, fonts: &Fonts, now: i64) -> Result<()> {
    use crate::forecast::Reading;
    std::fs::create_dir_all(dir)?;
    let quota = |used, mins: i64| Window::new(used, now + 60 * mins, now * 1000);
    let forecast = |value| Reading::new(value, now * 1000, 600);
    let normal = quota(38., 7560);
    let cases = [
        ("01-weekly", normal, forecast(84)),
        ("02-high-usage", quota(92., 963), forecast(12)),
        ("03-full", quota(100., 135), forecast(100)),
        ("04-zero", quota(0., 10080), forecast(0)),
        ("05-no-forecast", normal, Reading::Missing),
        ("06-no-account", None, forecast(84)),
        ("07-unavailable", None, Reading::Missing),
        (
            "08-stale",
            normal,
            Reading::new(84, (now - 601) * 1000, 600),
        ),
        ("09-disabled", normal, Reading::Disabled),
    ];
    let mut sheet = RgbImage::from_pixel(320, 320, Rgb([38; 3]));
    let mut jpeg = sheet.clone();
    let mut key = render::CodexKey::default();
    let enlarge = |img: &RgbImage| {
        imageops::resize(img, img.width() * 4, img.height() * 4, FilterType::Nearest)
    };
    for (index, (name, codex, forecast)) in cases.into_iter().enumerate() {
        let pixels = key.image(
            fonts,
            Limits {
                codex,
                forecast,
                ..Default::default()
            },
            now,
        );
        let proof = device::proof(pixels, false)?;
        let (x, y) = (8 + (index % 3) as i64 * 104, 8 + (index / 3) as i64 * 104);
        imageops::replace(&mut sheet, pixels.as_ref(), x, y);
        imageops::replace(&mut jpeg, &proof, x, y);
        pixels.save(dir.join(format!("{name}.png")))?;
        enlarge(pixels).save(dir.join(format!("{name}-4x.png")))?;
        proof.save(dir.join(format!("{name}-jpeg.png")))?;
    }
    sheet.save(dir.join("sheet.png"))?;
    enlarge(&sheet).save(dir.join("sheet-4x.png"))?;
    jpeg.save(dir.join("sheet-jpeg.png"))?;
    enlarge(&jpeg).save(dir.join("sheet-jpeg-4x.png"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_layout_and_jpeg_orientation() {
        let fonts = Fonts::load().unwrap();
        let (metrics, limits, time) = fixture();
        assert_eq!(metrics.cpu.samples().back(), Some(&2.));
        assert_eq!(metrics.ram_text(), ("RAM 56%".into(), "20.2 GB".into()));
        let keys = render::keys(
            &fonts,
            &metrics,
            limits,
            time.and_utc().timestamp(),
            &mut render::KeyCache::default(),
            None,
        );
        let lcd = render::clock(&fonts, time);
        assert!(keys.iter().all(|k| k.dimensions() == (96, 96)));
        assert!(
            keys[4..7]
                .iter()
                .all(|k| k.as_raw().iter().all(|v| *v == 0))
        );
        assert!(keys[7].as_raw().iter().any(|v| *v != 0));
        for img in keys.iter().map(AsRef::as_ref).chain([&lcd]) {
            let proof = device::proof(img, img.width() == 248).unwrap();
            assert_eq!(img.dimensions(), proof.dimensions());
            let diff: usize = img
                .as_raw()
                .iter()
                .zip(proof.as_raw())
                .map(|(a, b)| a.abs_diff(*b) as usize)
                .sum();
            assert!(diff < img.as_raw().len() * 6);
        }
    }
}
