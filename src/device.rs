use crate::{
    input::{App, Buttons},
    render::{Keys, ORANGE},
    teams::{Controller, Reading},
    teams_native,
};
use anyhow::{Context, Result};
use elgato_streamdeck::{
    StreamDeck, StreamDeckInput, images::convert_image_with_format, info::Kind, list_devices,
    new_hidapi,
};
use image::RgbImage;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};

fn encode(pixels: &RgbImage, lcd: bool) -> image::ImageResult<Vec<u8>> {
    let format = if lcd {
        Kind::Neo.lcd_image_format().expect("Neo InfoBar")
    } else {
        Kind::Neo.key_image_format()
    };
    convert_image_with_format(format, pixels.clone().into())
}

pub fn proof(pixels: &RgbImage, lcd: bool) -> image::ImageResult<RgbImage> {
    // Undo the wire orientation for upright inspection only.
    Ok(image::load_from_memory(&encode(pixels, lcd)?)?
        .rotate180()
        .into_rgb8())
}

pub struct Frame {
    pub keys: Keys,
    pub clock: RgbImage,
    pub teams: Reading,
}
pub type Latest = Arc<Mutex<Arc<Frame>>>;

fn discover(connect: bool) -> Result<Option<StreamDeck>> {
    let api = new_hidapi()?;
    let Some((kind, serial)) = list_devices(&api)
        .into_iter()
        .find(|(kind, _)| *kind == Kind::Neo)
    else {
        anyhow::bail!("Neo not detected")
    };
    if !connect {
        return Ok(None);
    }
    Ok(Some(StreamDeck::connect(&api, kind, &serial).context(
        "Neo unavailable. Quit Elgato Stream Deck and OpenDeck if busy",
    )?))
}

pub fn diagnose() {
    match discover(false) {
        Ok(_) => println!("Neo: detected (USB not opened)"),
        Err(e) => println!("Neo: {e}"),
    }
}

fn paint(deck: &StreamDeck, frame: &Frame, old: Option<&Frame>, brightness: u8) -> Result<()> {
    if old.is_none() {
        deck.set_brightness(brightness)?;
        let [r, g, b] = ORANGE;
        for i in 0..2 {
            deck.set_touchpoint_color(i, r, g, b)?;
        }
    }
    for (i, key) in frame.keys.iter().enumerate() {
        if old.is_none_or(|o| o.keys[i] != *key) {
            deck.write_image(i as u8, &encode(key, false)?)?;
        }
    }
    deck.flush()?;
    if old.is_none_or(|o| o.clock != frame.clock) {
        deck.write_lcd_fill(&encode(&frame.clock, true)?)?;
    }
    Ok(())
}

fn session(latest: &Latest, stop: &AtomicBool, brightness: u8, teams: &Controller) -> Result<()> {
    let deck = discover(true)?.expect("connection requested");
    let mut previous: Option<Arc<Frame>> = None;
    let mut buttons = Buttons::default();
    let mut last = SystemTime::now();
    while !stop.load(Ordering::Relaxed) {
        teams_native::pump();
        // Wall time advances over macOS sleep. Resend even unchanged pixels on wake.
        let now = SystemTime::now();
        if !now
            .duration_since(last)
            .is_ok_and(|gap| gap <= Duration::from_secs(2))
        {
            previous = None;
        }
        last = now;
        let frame = latest.lock().unwrap().clone();
        let shown = frame.teams;
        if previous.as_ref().is_none_or(|p| !Arc::ptr_eq(&frame, p)) {
            paint(&deck, &frame, previous.as_deref(), brightness)?;
            if previous.is_none() {
                eprintln!("Neo: main displayed at {brightness}% brightness");
            }
            previous = Some(frame);
        }
        if let StreamDeckInput::ButtonStateChange(report) =
            deck.read_input(Some(Duration::from_millis(40)))?
            && buttons.update(&report, App::open)
        {
            teams.press(shown);
        }
    }
    // A cached red icon would be misleading once monitoring has stopped.
    deck.write_image(4, &encode(&RgbImage::new(96, 96), false)?)?;
    deck.flush()?;
    Ok(())
}

pub fn run(latest: Latest, stop: &AtomicBool, brightness: u8, teams: &Controller) {
    let mut delay = 1;
    let mut previous = String::new();
    while !stop.load(Ordering::Relaxed) {
        let start = SystemTime::now();
        if let Err(err) = session(&latest, stop, brightness, teams) {
            let message = err.to_string();
            if message != previous || start.elapsed().is_ok_and(|t| t > Duration::from_secs(5)) {
                eprintln!("{message}. Retrying automatically.");
                previous = message;
                delay = 1;
            }
            for _ in 0..delay * 10 {
                teams_native::pump();
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
            delay = (2 * delay).min(8);
        }
    }
}
