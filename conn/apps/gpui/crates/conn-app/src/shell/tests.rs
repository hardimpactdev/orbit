use conn_theme::Rgba;

use super::*;

/// The card content of a right panel, as its layout measures it.
fn clip_of(content: Bounds<Pixels>) -> (CardClip, Corners<Pixels>) {
    let corners = card_content_corners(&ShellGeometry::default());
    let clip = CardClip::default();
    clip.set(content, corners);
    (clip, corners)
}

#[test]
fn cef_clips_each_touching_corner() {
    assert_eq!(
        card_content_corners(&ShellGeometry::default()),
        Corners::all(px(13.5)),
        "all four are parallel to the card's 14px"
    );
    // A dragged panel's width is a fraction of a point, and stays one after every resize.
    for width in [360.0, 433.3, 800.1] {
        let card = Bounds::new(point(px(296.7), px(44.5)), size(px(width), px(599.0)));
        let (clip, corners) = clip_of(card);
        let part = |top: f32, bottom: f32, side: f32| {
            Bounds::from_corners(
                card.origin + point(px(side), px(top)),
                card.bottom_right() - point(px(side), px(bottom)),
            )
        };
        let top_only = Corners {
            bottom_left: px(0.0),
            bottom_right: px(0.0),
            ..corners
        };
        let bottom_only = Corners {
            top_left: px(0.0),
            top_right: px(0.0),
            ..corners
        };
        assert_eq!(clip.frame_corners(card), corners, "a frame that fills it");
        assert_eq!(clip.frame_corners(part(44.0, 0.0, 0.0)), bottom_only);
        assert_eq!(clip.frame_corners(part(0.0, 32.0, 0.0)), top_only);
        assert_eq!(
            clip.frame_corners(part(44.0, 32.0, 0.0)),
            Corners::default(),
            "between a toolbar and a footer"
        );
        assert_eq!(
            clip.frame_corners(part(44.0, 8.0, 8.0)),
            Corners::default(),
            "an inset frame below a toolbar keeps its own corners"
        );
        // A page beside a list touches the card on one side only.
        let beside = Bounds::from_corners(
            card.origin + point(px(140.3), px(37.0)),
            card.bottom_right(),
        );
        assert_eq!(
            clip.frame_corners(beside),
            Corners {
                bottom_right: corners.bottom_right,
                ..Corners::default()
            }
        );
        // The same edges, reached by adding up other widths.
        let nudged = Bounds::new(
            card.origin + point(px(0.0001), px(-0.0001)),
            card.size + size(px(-0.0002), px(0.0002)),
        );
        assert_eq!(clip.frame_corners(nudged), corners);
    }
}

fn tokens_of(theme_id: &str) -> Tokens {
    Tokens::derive(&conn_theme::theme_by_id(theme_id).expect("a built-in theme"))
}

fn hex(color: Rgba) -> String {
    let byte = |channel: f32| (channel * 255.0).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        byte(color.r),
        byte(color.g),
        byte(color.b)
    )
}

fn contrast(a: Rgba, b: Rgba) -> f32 {
    let luminance = |color: Rgba| {
        let linear = |c: f32| {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The values of the design lab's Shell table. The shared tokens, which Conn for iPhone reads
/// too, keep theirs.
#[test]
fn the_light_outer_shell_is_the_labs_and_the_shared_tokens_stay() {
    let light = tokens_of("conn-light");
    let shell = outer_shell_fill(&light);
    assert_eq!((hex(shell).as_str(), shell.a), ("#eeeeee", 1.0));
    assert_eq!(hex(card_fill(&light)), "#fbfbfb");
    assert_eq!(hex(light.shell_card), "#fbfbfb");
    assert_eq!(
        (hex(light.shell_fill).as_str(), light.shell_fill.a),
        ("#fafafa", 0.60)
    );
    for muted in [light.muted_foreground, light.sidebar_muted_foreground] {
        let on_shell = muted_on_outer_shell(&light, muted);
        assert!(
            contrast(on_shell, shell) >= 4.5,
            "{} on the shell",
            hex(on_shell)
        );
    }

    let dark = tokens_of("dark-ocean");
    assert_eq!(outer_shell_fill(&dark), dark.shell_fill);
    assert_eq!(card_fill(&dark), dark.shell_inner_fill);
    assert_eq!(
        muted_on_outer_shell(&dark, dark.muted_foreground),
        dark.muted_foreground
    );
}
