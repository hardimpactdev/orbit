//! Color conversion helpers bridging [`conn_theme::Rgba`] and GPUI colors.
//!
//! Views in `panels` never embed hex literals; every color is derived from
//! [`conn_theme::Tokens`].

use conn_theme::Rgba;
use gpui_kit::Hsla;

/// 8-bit sRGB triple used by the terminal grid renderer.
pub type Rgb8 = (u8, u8, u8);

/// Converts a [`conn_theme::Rgba`] token into a GPUI [`Hsla`].
#[must_use]
pub fn to_hsla(c: Rgba) -> Hsla {
    Hsla::from(gpui_kit::Rgba {
        r: c.r,
        g: c.g,
        b: c.b,
        a: c.a,
    })
}

/// Converts a [`conn_theme::Rgba`] token into an 8-bit RGB triple (ignoring alpha).
#[must_use]
pub fn to_rgb8(c: Rgba) -> Rgb8 {
    (
        (c.r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (c.g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (c.b.clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

/// Converts an 8-bit RGB triple into an opaque GPUI [`Hsla`].
#[must_use]
pub fn rgb8_to_hsla((r, g, b): Rgb8) -> Hsla {
    Hsla::from(gpui_kit::Rgba {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: 1.0,
    })
}

/// WCAG contrast of `ink`, as it shows on `page`, with that opaque `page`, both in the 8-bit steps a
/// screen shows.
#[must_use]
pub fn contrast(ink: Rgba, page: Rgba) -> f32 {
    let ink = crate::chrome::composite_over(ink, page);
    contrast_unrounded(stepped(ink), stepped(page))
}

/// [`contrast`] of the colours as they are, before a screen rounds them.
#[must_use]
pub fn contrast_unrounded(ink: Rgba, page: Rgba) -> f32 {
    let ink = luminance(crate::chrome::composite_over(ink, page));
    let page = luminance(page);
    (ink.max(page) + 0.05) / (ink.min(page) + 0.05)
}

fn luminance(color: Rgba) -> f32 {
    let linear = |channel: f32| {
        let c = channel.clamp(0.0, 1.0);
        if c <= 0.040_45 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
}

/// The least contrast of text with what it stands on (WCAG AA).
pub const TEXT_CONTRAST: f32 = 4.5;

/// `color` in the 8-bit steps a screen shows and a page is sent.
#[must_use]
pub fn stepped(color: Rgba) -> Rgba {
    let (r, g, b) = to_rgb8(color);
    let channel = |byte: u8| f32::from(byte) / 255.0;
    Rgba::new(channel(r), channel(g), channel(b), color.a)
}

/// Linearly blends two 8-bit RGB colors in sRGB (`weight_a` in `0.0..=1.0`).
#[must_use]
pub fn mix_rgb8(a: Rgb8, weight_a: f32, b: Rgb8) -> Rgb8 {
    let w = weight_a.clamp(0.0, 1.0);
    let inv = 1.0 - w;
    let channel = |ca: u8, cb: u8| (f32::from(ca) * w + f32::from(cb) * inv).round() as u8;
    (channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grey(byte: u8) -> Rgba {
        let channel = f32::from(byte) / 255.0;
        Rgba::new(channel, channel, channel, 1.0)
    }

    #[test]
    fn contrast_is_that_of_the_eight_bit_colours_on_a_screen() {
        assert!((contrast(grey(255), grey(0)) - 21.0).abs() < 0.001);
        assert_eq!(contrast(grey(40), grey(40)), 1.0);
        // Translucent white over black is the grey it shows.
        let half = grey(255).with_alpha(0.5);
        assert_eq!(contrast(half, grey(0)), contrast(grey(128), grey(0)));
        let between = Rgba::new(0.101, 0.101, 0.101, 1.0);
        assert_eq!(
            contrast(between, grey(0)),
            contrast(stepped(between), grey(0))
        );
    }
}
