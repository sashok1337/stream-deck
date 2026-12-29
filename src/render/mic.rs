use super::{BLACK, Fonts, WHITE, key, label};
use crate::audio::State as Inputs;
use image::{Rgb, RgbImage};

// A capsule, a U-shaped pickup and a stem. Draw at 4x sample density so
// the diagonal slash stays clear after the Neo JPEG conversion.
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

pub fn icon(fonts: &Fonts, inputs: Inputs) -> RgbImage {
    let mut img = key(BLACK);
    const RED: [u8; 3] = [255, 76, 77];
    const GREEN: [u8; 3] = [60, 209, 93];
    const AMBER: [u8; 3] = [247, 174, 58];
    const DIM: [u8; 3] = [107, 110, 117];
    let (color, caption) = match inputs {
        Inputs::Mixed => (AMBER, "Mixed"),
        Inputs::PartialMuted => (AMBER, "Partial"),
        Inputs::Muted => (RED, "Muted"),
        Inputs::Live => (GREEN, "Live"),
        Inputs::Unavailable => (DIM, "N/A"),
    };
    for (i, j, px) in img.enumerate_pixels_mut() {
        let mut count = 0u32;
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
            }
        }
        *px = Rgb(color.map(|c| (c as u32 * count / 16) as u8));
    }
    label(
        &mut img,
        &fonts.bold,
        caption,
        [6, 73, 84, 15],
        WHITE,
        false,
    );
    img
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn microphone_only_shows_input_status() {
        let fonts = Fonts::load().unwrap();
        for (inputs, color) in [
            (Inputs::Live, [60, 209, 93]),
            (Inputs::Muted, [255, 76, 77]),
            (Inputs::Mixed, [247, 174, 58]),
            (Inputs::PartialMuted, [247, 174, 58]),
            (Inputs::Unavailable, [107, 110, 117]),
        ] {
            let img = icon(&fonts, inputs);
            assert_eq!(img[(48, 32)], Rgb(color));
            assert!(
                img.enumerate_pixels()
                    .all(|(x, y, px)| x < 69 || y >= 28 || px.0 == BLACK)
            );
            assert_eq!(
                crate::device::proof(&img, false).unwrap().dimensions(),
                (96, 96)
            );
        }
    }
}
