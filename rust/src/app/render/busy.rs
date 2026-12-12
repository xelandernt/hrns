//! The animated status-bar label for states that are in progress.

use std::f32::consts::PI;

use ratatui::style::{Color, Style};
use ratatui::text::Span;

use crate::theme::Palette;

const ICON_FRAMES: [&str; 4] = ["◐", "◓", "◑", "◒"];
/// Animation ticks (100 ms each) per icon frame.
const ICON_TICKS: u128 = 3;
/// Animation ticks the wave's crest spends on each letter.
const WAVE_TICKS: usize = 4;
/// Letters on each side of the crest that still glow.
const GLOW_REACH: usize = 3;

pub(super) fn icon(animation_tick: u128) -> &'static str {
    let frame = animation_tick / ICON_TICKS % ICON_FRAMES.len() as u128;
    ICON_FRAMES[usize::try_from(frame).unwrap_or(0)]
}

/// Styles `word` as a wave travelling left to right: the crest letter is
/// capitalised and letters glow brighter the closer they are to it.
pub(super) fn wave(
    word: &str,
    base: Color,
    palette: &Palette,
    animation_tick: u128,
) -> Vec<Span<'static>> {
    let count = word.chars().count();
    if count == 0 {
        return Vec::new();
    }
    // Positions are measured in ticks so the glow drifts between letter steps.
    let period = count * WAVE_TICKS;
    let position = usize::try_from(animation_tick % period as u128).unwrap_or(0);
    let crest = (position + WAVE_TICKS / 2) / WAVE_TICKS % count;
    let dim = blend(base, palette.background, 0.3);
    let bright = blend(base, palette.foreground, 0.8);
    word.chars()
        .enumerate()
        .map(|(index, letter)| {
            let offset = (index * WAVE_TICKS).abs_diff(position);
            // The wave wraps, so it re-enters on the left as it leaves the right.
            let distance = offset.min(period - offset);
            let shown = if index == crest {
                single(letter.to_uppercase(), letter)
            } else {
                single(letter.to_lowercase(), letter)
            };
            Span::styled(
                shown.to_string(),
                Style::new().fg(blend(dim, bright, glow(distance))),
            )
        })
        .collect()
}

/// Brightness from 0 to 1 for a letter `distance` ticks away from the crest.
fn glow(distance: usize) -> f32 {
    let reach = GLOW_REACH * WAVE_TICKS;
    if distance >= reach {
        return 0.0;
    }
    0.5 * (1.0 + (PI * distance as f32 / reach as f32).cos())
}

/// Keeps a case mapping only when it stays one character, so the label's width is fixed.
fn single(mut mapped: impl Iterator<Item = char>, original: char) -> char {
    match (mapped.next(), mapped.next()) {
        (Some(letter), None) => letter,
        _ => original,
    }
}

fn blend(from: Color, to: Color, amount: f32) -> Color {
    let (Color::Rgb(red, green, blue), Color::Rgb(to_red, to_green, to_blue)) = (from, to) else {
        return from;
    };
    let mix = |start: u8, end: u8| {
        let value = f32::from(start) + (f32::from(end) - f32::from(start)) * amount;
        value.round().clamp(0.0, 255.0) as u8
    };
    Color::Rgb(mix(red, to_red), mix(green, to_green), mix(blue, to_blue))
}
