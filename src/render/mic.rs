use super::{BLACK, Fonts, WHITE, key, label};
use crate::{audio::State as Inputs, teams::State};
use image::{Rgb, RgbImage};

// A capsule, a U-shaped pickup and a stem. Draw at 4x sample density so
// the diagonal slash and the small padlock survive the Neo JPEG conversion.
fn microphone(x: f32, y: f32) -> bool {
    let capsule = x.hypot((y.abs() - 8.).max(0.)) <= 10.;
    let rim = x.hypot(y - 8.);
    let pickup = if y < 8. {
        y >= 1. && (15.5..=20.).contains(&x.abs())
    } else {
        (15.5..=20.).contains(&rim)
    };
    capsule
        || pickup
        || (x.abs() <= 2.25 && (26.0..35.).contains(&y))
        || (x.abs() <= 11. && (33.0..37.).contains(&y))
}

fn lock(x: f32, y: f32) -> bool {
    let arch = x.hypot(y.min(0.));
    let body = x.abs() <= 9. && (2.0..=16.).contains(&y);
    (y <= 3. && (4.0..=7.).contains(&arch)) || (body && x.hypot(y - 9.) > 2.)
}

pub fn icon(fonts: &Fonts, state: State, inputs: Inputs) -> RgbImage {
    let mut img = key(BLACK);
    const RED: [u8; 3] = [255, 76, 77];
    const GREEN: [u8; 3] = [60, 209, 93];
    const AMBER: [u8; 3] = [247, 174, 58];
    const DIM: [u8; 3] = [107, 110, 117];
    let (color, caption) = match (inputs, state) {
        (Inputs::Mixed, _)
        | (Inputs::Live, State::Muted)
        | (Inputs::Muted | Inputs::PartialMuted, State::Live) => (AMBER, "Mixed"),
        (Inputs::PartialMuted, _) => (AMBER, "Partial"),
        (Inputs::Muted, _) => (RED, "Muted"),
        (Inputs::Live, _) => (GREEN, "Live"),
        (Inputs::Unavailable, State::Muted) => (RED, "Teams"),
        (Inputs::Unavailable, State::Live) => (GREEN, "Teams"),
        (Inputs::Unavailable, _) => (DIM, "N/A"),
    };
    for (i, j, px) in img.enumerate_pixels_mut() {
        let mut count = 0u32;
        let mut padlock = 0u32;
        for dy in 0..4 {
            for dx in 0..4 {
                let x = i as f32 + (dx as f32 + 0.5) / 4. - 48.;
                let y = j as f32 + (dy as f32 + 0.5) / 4. - 28.;
                let slash = (y - x - 4.).abs();
                let ink = if color == RED && x.abs() < 23. && slash < 7. {
                    slash < 3.
                } else {
                    microphone(x, y)
                };
                count += ink as u32;
                if state == State::Unknown && lock((x - 32.) * 1.25, (y + 15.) * 1.25) {
                    padlock += 1;
                }
            }
        }
        *px = Rgb(color.map(|c| ((c as u32 * count + 185 * padlock) / 16) as u8));
    }
    label(
        &mut img,
        &fonts.bold,
        caption,
        [6, 73, 84, 15],
        WHITE,
        false,
    );
    let badge = match state {
        State::Idle => DIM,
        State::Muted => RED,
        State::Live => GREEN,
        _ => return img,
    };
    for (x, y, p) in img.enumerate_pixels_mut() {
        if (x as f32 - 80.).hypot(y as f32 - 15.) <= 10.5 {
            *p = Rgb(badge);
        }
    }
    label(&mut img, &fonts.heavy, "T", [74, 10, 13, 11], BLACK, false);
    img
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hardware_and_meeting_indicators_are_independent() {
        let fonts = Fonts::load().unwrap();
        let live = icon(&fonts, State::Closed, Inputs::Live);
        assert_eq!(live[(48, 28)], Rgb([60, 209, 93]));
        assert_eq!(live[(80, 7)], Rgb(BLACK));
        assert_ne!(live, icon(&fonts, State::Idle, Inputs::Live));
        assert_ne!(live, icon(&fonts, State::Unknown, Inputs::Live));
        let muted = icon(&fonts, State::Muted, Inputs::Muted);
        assert_eq!(muted[(48, 32)], Rgb([255, 76, 77]));
        for (team, inputs) in [
            (State::Muted, Inputs::Live),
            (State::Live, Inputs::Muted),
            (State::Idle, Inputs::PartialMuted),
            (State::Closed, Inputs::Mixed),
        ] {
            let icon = icon(&fonts, team, inputs);
            assert_eq!(icon[(48, 28)], Rgb([247, 174, 58]));
            assert_eq!(
                crate::device::proof(&icon, false).unwrap().dimensions(),
                (96, 96)
            );
        }
    }
}
