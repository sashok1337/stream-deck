use super::{BG, Color, Provider, WHITE};
use image::{Rgb, RgbImage};

// Four-by-four subpixel coverage keeps the small curved edges crisp on the LCD.
fn paint(
    img: &mut RgbImage,
    x: u32,
    y: u32,
    size: u32,
    sample: impl Fn(f32, f32) -> Option<Color>,
) {
    for j in 0..size {
        for i in 0..size {
            let px = img.get_pixel_mut(x + i, y + j);
            let mut sum = [0_u16; 3];
            for dy in 0..4 {
                for dx in 0..4 {
                    let unit = 24. / size as f32;
                    let a = (i as f32 + (dx as f32 + 0.5) / 4.) * unit;
                    let b = (j as f32 + (dy as f32 + 0.5) / 4.) * unit;
                    let color = sample(a, b).unwrap_or(px.0);
                    for (s, c) in sum.iter_mut().zip(color) {
                        *s += u16::from(c);
                    }
                }
            }
            *px = Rgb(sum.map(|s| ((s + 8) / 16) as u8));
        }
    }
}

fn rounded(x: f32, y: f32, [left, top, right, bottom]: [f32; 4], r: f32) -> bool {
    (x - x.clamp(left + r, right - r)).hypot(y - y.clamp(top + r, bottom - r)) <= r
}

fn teams(x: f32, y: f32) -> Option<Color> {
    // White T on the foreground tile and two members behind it.
    if rounded(x, y, [0., 6., 14., 20.], 1.6) {
        return Some(
            if ((2.5..11.5).contains(&x) && (8.5..11.).contains(&y))
                || ((5.7..8.3).contains(&x) && (10.5..17.8).contains(&y))
            {
                WHITE
            } else {
                [85, 88, 184]
            },
        );
    }
    if (x - 12.5).hypot(y - 4.1) < 3.8
        || rounded(x, y, [7., 9., 18., 22.8], 5.5)
        || rounded(x, y, [7., 9., 18., 16.], 1.5)
    {
        return Some([148, 151, 248]);
    }
    if (x - 20.2).hypot(y - 5.8) < 2.8
        || rounded(x, y, [16., 10., 24., 20.], 4.)
        || rounded(x, y, [16., 10., 24., 15.], 1.5)
    {
        return Some([98, 100, 167]);
    }
    None
}

fn meet(x: f32, y: f32) -> Option<Color> {
    let green = [52, 168, 83];
    if x >= 17.5 && (y - 12.).abs() < x - 14.5 && (4.0..20.).contains(&y) {
        return Some(green);
    }
    if !rounded(x, y, [0., 3., 18., 21.], 2.)
        || x + y < 8.
        || ((4.7..13.4).contains(&x) && (7.7..16.3).contains(&y))
    {
        return None;
    }
    Some(if x < 4.7 && y < 7.7 {
        [251, 188, 4]
    } else if y < 7.7 {
        [234, 67, 53]
    } else if x >= 13.4 && (y - 12.).abs() < x - 13.4 {
        [24, 128, 56]
    } else if x >= 13.4 || (y >= 16.3 && x > 4.7) {
        green
    } else {
        [66, 133, 244]
    })
}

fn zoom(x: f32, y: f32) -> Option<Color> {
    if (x - 12.).hypot(y - 12.) > 11.8 {
        return None;
    }
    let body = rounded(x, y, [3.8, 7.3, 14.4, 16.7], 2.2)
        || ((3.8..14.4).contains(&x) && (x - 9.) * (y - 12.) >= 0. && (7.3..16.7).contains(&y));
    let lens = (15.6..20.2).contains(&x) && (y - 12.).abs() < 1.65 + (x - 15.6) * 0.63;
    Some(if body || lens { WHITE } else { [45, 129, 247] })
}

fn calendar(x: f32, y: f32) -> Option<Color> {
    let spine = (x - 7.).abs() < 1.2 || (x - 17.).abs() < 1.2;
    let ink = rounded(x, y, [1., 4., 23., 23.], 3.) && !rounded(x, y, [3.2, 10., 20.8, 20.8], 1.);
    let dots = (7.0..10.).contains(&x) && (13.0..16.).contains(&y);
    (ink || dots || (spine && (1.0..6.).contains(&y))).then_some([123, 127, 134])
}

pub fn provider(img: &mut RgbImage, provider: Provider, x: u32, y: u32, size: u32) {
    let sample = match provider {
        Provider::Meet => meet,
        Provider::Teams => teams,
        Provider::Zoom => zoom,
        Provider::Other => calendar,
    };
    paint(img, x, y, size, sample);
}

pub fn empty(img: &mut RgbImage, locked: bool) {
    paint(img, 27, 15, 42, calendar);
    if locked {
        paint(img, 49, 32, 28, |x, y| {
            let arch = (x - 12.).hypot((y - 9.).min(0.));
            if rounded(x, y, [3., 9., 21., 23.], 2.) || (y <= 10. && (3.8..6.6).contains(&arch)) {
                Some(if (x - 12.).hypot(y - 16.) < 2. {
                    BG
                } else {
                    [182; 3]
                })
            } else if rounded(x, y, [1., 7., 23., 24.], 3.) || arch < 8.4 {
                Some(BG)
            } else {
                None
            }
        });
    }
}

pub fn call(img: &mut RgbImage) {
    paint(img, 30, 9, 12, |x, y| {
        let ring = (x - 20.).hypot(y - 4.);
        let tips = rounded(x, y, [1., 1., 8., 9.], 2.) || rounded(x, y, [15., 16., 23., 23.], 2.);
        (tips || ((13.0..19.).contains(&ring) && x <= 20. && y >= 4.)).then_some(super::GREEN)
    });
}
