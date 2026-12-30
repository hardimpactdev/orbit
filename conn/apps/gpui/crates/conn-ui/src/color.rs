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
    let ink = luminance(crate::chrome::composite_over(ink, page));
    let page = luminance(page);
    (ink.max(page) + 0.05) / (ink.min(page) + 0.05)
}

fn luminance(color: Rgba) -> f32 {
    let (r, g, b) = to_rgb8(color);
    let linear = |channel: u8| {
        let c = f32::from(channel) / 255.0;
        if c <= 0.040_45 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
}

/// `ink`, moved away from the page just as far as it takes to keep on `page` the contrast it has
/// on `designed_for`. Where even white or black has less, it is that.
#[must_use]
pub fn keep_contrast(ink: Rgba, designed_for: Rgba, page: Rgba) -> Rgba {
    let wanted = contrast(ink, designed_for);
    if contrast(ink, page) >= wanted {
        return ink;
    }
    let shown = crate::chrome::composite_over(ink, designed_for);
    let away = if luminance(shown) >= luminance(designed_for) {
        1.0
    } else {
        0.0
    };
    let end = Rgba::new(away, away, away, ink.a);
    (1..=u8::MAX)
        .map(|step| conn_theme::color_mix_oklab(end, f32::from(step) / 255.0, ink))
        .find(|moved| contrast(*moved, page) >= wanted)
        .unwrap_or(end)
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
    fn a_colour_keeps_its_contrast_on_another_page() {
        // Darker than its page, or lighter: it moves away from it, and no further than it must.
        for (ink, designed_for, page) in [(150, 20, 28), (110, 250, 242)] {
            let (ink, designed_for, page) = (grey(ink), grey(designed_for), grey(page));
            let wanted = contrast(ink, designed_for);
            assert!(contrast(ink, page) < wanted);
            let kept = contrast(keep_contrast(ink, designed_for, page), page);
            assert!(
                kept >= wanted && kept < wanted * 1.02,
                "{kept} for {wanted}"
            );
        }
        // Nothing to make up for: untouched.
        assert_eq!(keep_contrast(grey(150), grey(20), grey(20)), grey(150));
        assert_eq!(keep_contrast(grey(150), grey(28), grey(20)), grey(150));
        // Out of reach: the end of the scale. A translucent line stays translucent.
        assert_eq!(keep_contrast(grey(252), grey(20), grey(28)), grey(255));
        let line = grey(255).with_alpha(0.08);
        assert_eq!(keep_contrast(line, grey(20), grey(28)).a, line.a);
    }
}
