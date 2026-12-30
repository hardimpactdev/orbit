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

/// The least contrast of text with what it stands on (WCAG AA).
pub const TEXT_CONTRAST: f32 = 4.5;

/// `color` in the 8-bit steps a screen shows and a page is sent.
#[must_use]
pub fn stepped(color: Rgba) -> Rgba {
    let (r, g, b) = to_rgb8(color);
    let channel = |byte: u8| f32::from(byte) / 255.0;
    Rgba::new(channel(r), channel(g), channel(b), color.a)
}

/// Something opaque that a colour stands on: what the theme chose the colour for, what is there
/// instead, and the least contrast it needs whatever it had.
#[derive(Clone, Copy, Debug)]
pub struct Ground {
    pub designed_for: Rgba,
    pub shown: Rgba,
    pub at_least: f32,
}

/// `ink`, moved away from the first of `grounds` just as far as it takes to have on each the
/// contrast it was designed to have there. Where even white or black has less, it is that.
#[must_use]
pub fn keep_contrast(ink: Rgba, grounds: &[Ground]) -> Rgba {
    let Some(first) = grounds.first() else {
        return ink;
    };
    let holds = |moved: Rgba| {
        grounds.iter().all(|ground| {
            let wanted = contrast(ink, ground.designed_for).max(ground.at_least);
            contrast(moved, ground.shown) >= wanted
        })
    };
    if holds(ink) {
        return ink;
    }
    let shown = crate::chrome::composite_over(ink, first.designed_for);
    let away = if luminance(shown) >= luminance(first.designed_for) {
        1.0
    } else {
        0.0
    };
    let end = Rgba::new(away, away, away, ink.a);
    (1..=u8::MAX)
        .map(|step| conn_theme::color_mix_oklab(end, f32::from(step) / 255.0, ink))
        .find(|moved| holds(stepped(*moved)))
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

    fn on(designed_for: Rgba, shown: Rgba, at_least: f32) -> Ground {
        Ground {
            designed_for,
            shown,
            at_least,
        }
    }

    #[test]
    fn a_colour_keeps_its_contrast_on_another_page() {
        // Darker than its page, or lighter: it moves away from it, and no further than it must.
        for (ink, designed_for, page) in [(150, 20, 28), (110, 250, 242)] {
            let (ink, designed_for, page) = (grey(ink), grey(designed_for), grey(page));
            let wanted = contrast(ink, designed_for);
            assert!(contrast(ink, page) < wanted);
            let kept = keep_contrast(ink, &[on(designed_for, page, 1.0)]);
            let kept = contrast(kept, page);
            assert!(
                kept >= wanted && kept < wanted * 1.02,
                "{kept} for {wanted}"
            );
        }
        // Nothing to make up for: untouched.
        for designed_for in [20, 28] {
            let page = on(grey(designed_for), grey(20), 1.0);
            assert_eq!(keep_contrast(grey(150), &[page]), grey(150));
        }
        // Out of reach: the end of the scale. A translucent line stays translucent.
        let page = on(grey(20), grey(28), 1.0);
        assert_eq!(keep_contrast(grey(252), &[page]), grey(255));
        let line = grey(255).with_alpha(0.08);
        assert_eq!(keep_contrast(line, &[page]).a, line.a);
        // Text that had too little, on a light page and on a dark one, gets what it needs.
        for (ink, page) in [(150, 250), (90, 20)] {
            let (ink, page) = (grey(ink), grey(page));
            assert!(contrast(ink, page) < TEXT_CONTRAST);
            let kept = keep_contrast(ink, &[on(page, page, TEXT_CONTRAST)]);
            let kept = contrast(kept, page);
            assert!(
                (TEXT_CONTRAST..TEXT_CONTRAST * 1.02).contains(&kept),
                "{kept}"
            );
        }
        // A second ground that lost more decides.
        let row = on(grey(30), grey(48), 1.0);
        let kept = keep_contrast(grey(150), &[page, row]);
        assert!(contrast(kept, row.shown) >= contrast(grey(150), row.designed_for));
        assert!(contrast(kept, page.shown) > contrast(grey(150), page.designed_for));
    }
}
