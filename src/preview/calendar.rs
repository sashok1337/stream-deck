use crate::{
    calendar::{
        Provider::{Meet, Other, Teams, Zoom},
        View,
    },
    device,
    render::{self, Fonts, Keys},
};
use anyhow::Result;
use chrono::{Duration, NaiveDateTime};
use image::{
    Rgb, RgbImage,
    imageops::{self, FilterType},
};
use std::path::Path;

fn cases(now: NaiveDateTime) -> [(&'static str, View); 20] {
    let event = |provider, minutes, name: &str| {
        let local_start = now + Duration::minutes(minutes);
        View::Meeting {
            provider,
            title: name.into(),
            local_start,
            days: (local_start.date() - now.date()).num_days(),
            seconds: minutes * 60,
            duration: 1800,
            progress: View::progress_px(-minutes * 60, 1800),
            call: false,
            upcoming: 900,
            imminent: 300,
        }
    };
    let mut thirty = event(Teams, 1, "Team Sync");
    if let View::Meeting { seconds, .. } = &mut thirty {
        *seconds = 30
    }
    let mut call = event(Teams, -12, "Planning");
    if let View::Meeting { call, .. } = &mut call {
        *call = true
    }
    let tomorrow = now
        .date()
        .succ_opt()
        .unwrap()
        .and_hms_opt(9, 30, 0)
        .unwrap();
    [
        ("01-teams-3h", event(Teams, 180, "Architecture Sync")),
        ("02-meet-45m", event(Meet, 45, "Daily Standup")),
        ("03-teams-8m", event(Teams, 8, "Sprint Planning")),
        ("04-meet-2m", event(Meet, 2, "Design Review")),
        ("05-starting", thirty),
        ("06-in-progress", event(Meet, -8, "Roadmap")),
        // These views show the winners of a handoff and a calendar-priority tie.
        ("07-back-to-back", event(Teams, 4, "Client Demo")),
        ("08-overlap", event(Meet, -4, "Project Review")),
        (
            "09-tomorrow",
            event(Teams, (tomorrow - now).num_minutes(), "Daily Standup"),
        ),
        ("10-empty", View::Empty),
        ("11-no-access", View::NoAccess),
        (
            "12-long-title",
            event(
                Meet,
                55,
                "Quarterly international product roadmap planning and customer feedback",
            ),
        ),
        ("13-unicode", event(Teams, 12, "Зустріч команди")),
        ("14-private", event(Meet, 23, "")),
        ("15-spanish", event(Meet, 35, "Reunión técnica")),
        ("16-teams-call", call),
        ("17-zoom", event(Zoom, 37, "Client Call")),
        ("18-zoom-join", event(Zoom, 3, "Design Sync")),
        ("19-zoom-private", event(Zoom, -7, "")),
        ("20-calendar", event(Other, 4, "Office Visit")),
    ]
}

fn enlarge(img: &RgbImage) -> RgbImage {
    imageops::resize(img, img.width() * 4, img.height() * 4, FilterType::Nearest)
}

pub(super) fn export(dir: &Path, fonts: &Fonts, now: NaiveDateTime, keys: &mut Keys) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut sheet = RgbImage::from_pixel(424, 528, Rgb([38; 3]));
    let mut jpeg = sheet.clone();
    let cases = cases(now);
    for (i, (name, view)) in cases.iter().enumerate() {
        let img = render::meeting(fonts, view);
        let proof = device::proof(&img, false)?;
        let (x, y) = (8 + (i % 4) as i64 * 104, 8 + (i / 4) as i64 * 104);
        imageops::replace(&mut sheet, &img, x, y);
        imageops::replace(&mut jpeg, &proof, x, y);
        img.save(dir.join(format!("{name}.png")))?;
        enlarge(&img).save(dir.join(format!("{name}-4x.png")))?;
        proof.save(dir.join(format!("{name}-jpeg.png")))?;
    }
    for (name, img) in [("sheet", &sheet), ("sheet-jpeg", &jpeg)] {
        img.save(dir.join(format!("{name}.png")))?;
        enlarge(img).save(dir.join(format!("{name}-4x.png")))?;
    }
    let mut reminder = cases[2].1.clone();
    if let View::Meeting { seconds, .. } = &mut reminder {
        *seconds = 300
    }
    let lcd = render::reminder(fonts, &reminder);
    lcd.save(dir.join("infobar.png"))?;
    enlarge(&lcd).save(dir.join("infobar-4x.png"))?;
    device::proof(&lcd, true)?.save(dir.join("infobar-jpeg.png"))?;
    keys[5] = render::meeting(fonts, &reminder).into();
    let dashboard = super::composite(keys, &lcd, [0xf3, 0xc9, 0x69]);
    dashboard.save(dir.join("dashboard.png"))?;
    enlarge(&dashboard).save(dir.join("dashboard-4x.png"))?;
    keys[5] = render::meeting(fonts, &cases[1].1).into();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_key_states_fit_at_native_size_and_survive_jpeg() {
        let fonts = Fonts::load().unwrap();
        let now = chrono::NaiveDate::from_ymd_opt(2026, 12, 29)
            .unwrap()
            .and_hms_opt(10, 22, 0)
            .unwrap();
        let mut keys = Vec::new();
        for (name, view) in cases(now) {
            let pixels = render::meeting(&fonts, &view);
            assert_eq!(pixels.dimensions(), (96, 96));
            assert!(
                pixels
                    .enumerate_pixels()
                    .all(|(x, y, p)| p.0 == [23; 3]
                        || ((4..92).contains(&x) && (4..92).contains(&y))),
                "{name}"
            );
            let proof = device::proof(&pixels, false).unwrap();
            assert!(proof.pixels().any(|p| p[0] > 130));
            if matches!(view, View::Meeting { .. }) {
                let lcd = render::reminder(&fonts, &view);
                assert_eq!(lcd.dimensions(), (248, 58));
                assert_eq!(device::proof(&lcd, true).unwrap().dimensions(), (248, 58));
            }
            assert!(!keys.contains(&pixels), "duplicate preview {name}");
            keys.push(pixels);
        }
        let updating = render::meeting(&fonts, &View::Refreshing);
        assert!(!keys.contains(&updating));
        assert!(updating.pixels().any(|p| p[0] > 130));
        assert!(
            render::meeting(&fonts, &View::Disabled)
                .as_raw()
                .iter()
                .all(|&b| b == 0)
        );
    }
}
