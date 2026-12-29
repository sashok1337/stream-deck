mod icons;

use super::{
    BLACK, Color, Fonts, WHITE, key, label,
    text::{Align, aligned},
};
use crate::calendar::{Provider, View};
use fontdue::Font;
use image::{Rgb, RgbImage};

const BG: Color = [0x17; 3];
const BLUE: Color = [0x5b, 0x9f, 0xff];
const YELLOW: Color = [0xf3, 0xc9, 0x69];
const ORANGE: Color = [0xff, 0x8a, 0x42];
const GREEN: Color = [0x34, 0xc7, 0x59];

fn caption(provider: Provider, title: &str) -> &str {
    match title.trim() {
        "" => match provider {
            Provider::Teams => "Teams",
            Provider::Zoom => "Zoom",
            Provider::Meet => "Google Meet",
            Provider::Other => "Calendar",
        },
        name => name,
    }
}

// Bound work on arbitrarily long invitation text, break at the last word
// that fits, and reserve space for an ellipsis on a clipped second line.
fn lines(font: &Font, title: &str, width: f32) -> [String; 2] {
    let advance = |c| font.metrics(c, 13.4).advance_width;
    let fits = |s: &str, mut room: f32| {
        for (i, c) in s.char_indices() {
            room -= advance(c);
            if room < 0. {
                return i;
            }
        }
        s.len()
    };
    let end = fits(title, width);
    if end == title.len() {
        return [title.to_string(), String::new()];
    }
    let split = if title[end..].starts_with(' ') {
        end
    } else {
        title[..end].rfind(' ').unwrap_or(end)
    };
    let rest = title[split..].trim_start();
    let second = if fits(rest, width) == rest.len() {
        rest.to_string()
    } else {
        let cut = fits(rest, width - advance('…'));
        format!("{}…", rest[..cut].trim_end())
    };
    [title[..split].trim_end().to_string(), second]
}

fn draw_title(img: &mut RgbImage, fonts: &Fonts, name: &str, [x, y, width]: [u32; 3]) {
    let [first, second] = lines(&fonts.bold, name, width as f32);
    // Keep x-height consistent when only one line has accented or descending letters.
    let mut draw = |line: &str, baseline: u32, em: f32| {
        let mut ascent = 0;
        let mut descent = 0;
        for c in line.chars() {
            let metrics = fonts.bold.metrics(c, 64.);
            ascent = ascent.max(metrics.height as i32 + metrics.ymin);
            descent = descent.max(-metrics.ymin);
        }
        let top = (ascent as f32 * em / 64.).round().clamp(1., 12.) as u32;
        let bottom = (descent as f32 * em / 64.).round().min(3.) as u32;
        label(
            img,
            &fonts.bold,
            line,
            [x, baseline - top, width, top + bottom],
            WHITE,
            false,
        );
    };
    if second.is_empty() {
        draw(&first, y + 18, 15.)
    } else {
        draw(&first, y + 10, 13.4);
        draw(&second, y + 25, 13.4);
    }
}

fn mmss(seconds: i64) -> String {
    let seconds = seconds.max(0);
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

fn remaining(seconds: i64) -> String {
    let mins = (seconds.max(0) + 59) / 60;
    if mins > 60 {
        if mins % 60 == 0 {
            format!("{}h", mins / 60)
        } else {
            format!("{}h {}m", mins / 60, mins % 60)
        }
    } else {
        format!("{mins} min")
    }
}

fn progress(img: &mut RgbImage, fill: u32, color: Color) {
    for x in 0..View::PROGRESS_WIDTH {
        for y in 90..92 {
            img.put_pixel(6 + x, y, Rgb(if x < fill { color } else { [61; 3] }));
        }
    }
}

pub fn meeting(fonts: &Fonts, view: &View) -> RgbImage {
    let mut img = key(BG);
    let &View::Meeting {
        provider,
        ref title,
        local_start,
        days,
        seconds,
        duration,
        progress: fill,
        call,
        upcoming,
        imminent,
    } = view
    else {
        if matches!(view, View::Disabled) {
            return key(BLACK);
        }
        let denied = matches!(view, View::NoAccess);
        icons::empty(&mut img, denied);
        let text = match view {
            View::NoAccess => "No access",
            View::Refreshing => "Updating",
            _ => "No meetings",
        };
        label(
            &mut img,
            &fonts.bold,
            text,
            [6, 66, 84, 11],
            [166; 3],
            false,
        );
        return img;
    };
    icons::provider(&mut img, provider, 5, 4, 22);
    if call {
        icons::call(&mut img)
    }
    aligned(
        &mut img,
        &fonts.bold,
        &local_start.format("%H:%M").to_string(),
        [44, 8, 46, 13],
        [205; 3],
        false,
        Align::Right,
    );
    draw_title(&mut img, fonts, caption(provider, title), [5, 29, 86]);

    let join = if matches!(provider, Provider::Other) {
        "OPEN"
    } else {
        "JOIN"
    };
    let large = |img: &mut RgbImage, text: &str, color, height| {
        label(
            img,
            &fonts.bold,
            text,
            [5, 74 - height / 2, 86, height],
            color,
            false,
        )
    };
    if seconds <= 0 {
        let left = duration + seconds;
        label(&mut img, &fonts.bold, join, [5, 60, 86, 13], GREEN, false);
        let text = if left < 60 {
            "<1m left".into()
        } else {
            format!("{} left", remaining(left))
        };
        label(
            &mut img,
            &fonts.bold,
            &text,
            [5, 77, 86, 9],
            [193; 3],
            false,
        );
        progress(&mut img, fill, GREEN);
    } else if seconds < imminent {
        label(
            &mut img,
            &fonts.bold,
            &mmss(seconds),
            [5, 60, 86, 17],
            ORANGE,
            false,
        );
        label(&mut img, &fonts.bold, join, [5, 81, 86, 9], WHITE, false);
    } else if seconds <= upcoming {
        large(&mut img, &mmss(seconds), YELLOW, 20);
        progress(
            &mut img,
            View::progress_px(upcoming - seconds, upcoming),
            YELLOW,
        );
    } else if days > 0 && seconds > 3600 {
        let day = if days == 1 {
            "Tomorrow".into()
        } else {
            local_start.format("%A").to_string()
        };
        large(&mut img, &day, WHITE, 14);
    } else if seconds <= 3600 {
        large(&mut img, &remaining(seconds), BLUE, 17);
    } else {
        large(&mut img, &remaining(seconds), WHITE, 16);
    }
    img
}

pub fn reminder(fonts: &Fonts, view: &View) -> RgbImage {
    let mut img = RgbImage::from_pixel(248, 58, Rgb(BG));
    if let &View::Meeting {
        provider,
        ref title,
        seconds,
        ..
    } = view
    {
        icons::provider(&mut img, provider, 7, 13, 32);
        draw_title(&mut img, fonts, caption(provider, title), [44, 16, 111]);
        let color = if seconds <= 60 {
            GREEN
        } else if seconds < 300 {
            ORANGE
        } else {
            YELLOW
        };
        label(
            &mut img,
            &fonts.bold,
            &mmss(seconds),
            [161, 18, 80, 22],
            color,
            false,
        );
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn countdown_rounds_up_only_for_distant_minutes() {
        assert_eq!(remaining(3 * 3600), "3h");
        assert_eq!(remaining(2 * 3600 + 15 * 60), "2h 15m");
        assert_eq!(remaining(3599), "60 min");
        assert_eq!(remaining(31 * 60 + 1), "32 min");
        assert_eq!(mmss(15 * 60), "15:00");
        assert_eq!(mmss(504), "08:24");
        assert_eq!(mmss(154), "02:34");
        assert_eq!(mmss(1), "00:01");
        assert_eq!(mmss(0), "00:00");
    }

    #[test]
    fn unicode_titles_wrap_at_words_or_truncate_at_a_character_boundary() {
        let font = Fonts::load().unwrap().bold;
        for title in ["Зустріч команди", "Reunión técnica", "Daily Standup"] {
            let [a, b] = lines(&font, title, 86.);
            assert_eq!(format!("{a} {b}"), title);
            assert!(title.chars().all(|c| font.lookup_glyph_index(c) != 0));
        }
        let [a, b] = lines(&font, &"Україна".repeat(90), 86.);
        assert!(!a.is_empty() && b.ends_with('…'));
        assert_eq!(caption(Provider::Teams, ""), "Teams");
        assert_eq!(caption(Provider::Meet, ""), "Google Meet");
    }
}
