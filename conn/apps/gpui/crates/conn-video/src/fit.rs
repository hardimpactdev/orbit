//! `object-fit: contain` geometry and pointer mapping, in plain `f32` window pixels.
//!
//! GPUI callers convert `Bounds<Pixels>` and `Point<Pixels>` with `f32::from(..)`.

/// A size in window pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameSize {
    pub width: f32,
    pub height: f32,
}

/// A rectangle in window pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// The largest `aspect` (`width / height`) frame that fits `width` by `height` once
/// `right_inset` is taken off the width (`fitDeviceFrame` in Conn's `deviceFrameLayout.ts`).
/// Zero when nothing fits.
#[must_use]
pub fn fit_frame(aspect: f32, width: f32, height: f32, right_inset: f32) -> FrameSize {
    let available_width = (width - right_inset).max(0.0);
    if available_width <= 0.0 || height <= 0.0 || aspect <= 0.0 || !aspect.is_finite() {
        return FrameSize {
            width: 0.0,
            height: 0.0,
        };
    }
    let by_height_width = height * aspect;
    if by_height_width <= available_width {
        FrameSize {
            width: by_height_width,
            height,
        }
    } else {
        FrameSize {
            width: available_width,
            height: available_width / aspect,
        }
    }
}

/// The frame `ObjectFit::Contain` draws for `aspect` inside `viewport`, centered.
#[must_use]
pub fn fitted_frame_rect(viewport: FrameRect, aspect: f32) -> FrameRect {
    let fitted = fit_frame(aspect, viewport.width, viewport.height, 0.0);
    FrameRect {
        x: viewport.x + (viewport.width - fitted.width) * 0.5,
        y: viewport.y + (viewport.height - fitted.height) * 0.5,
        width: fitted.width,
        height: fitted.height,
    }
}

/// Maps the window point `(x, y)` to normalized `0.0..=1.0` coordinates inside the frame
/// fitted into `viewport`. With `clamp_outside` false, a point in the letterbox or pillarbox
/// margins gives `None`; with it true, the point is clamped to the frame's edge (for drags and
/// releases that leave the frame).
#[must_use]
pub fn map_window_point_to_screen(
    x: f32,
    y: f32,
    viewport: FrameRect,
    aspect: f32,
    clamp_outside: bool,
) -> Option<(f64, f64)> {
    let frame = fitted_frame_rect(viewport, aspect);
    if frame.width <= 0.0 || frame.height <= 0.0 {
        return None;
    }
    let nx = f64::from((x - frame.x) / frame.width);
    let ny = f64::from((y - frame.y) / frame.height);
    if !clamp_outside && (!(0.0..=1.0).contains(&nx) || !(0.0..=1.0).contains(&ny)) {
        return None;
    }
    Some((nx.clamp(0.0, 1.0), ny.clamp(0.0, 1.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAIL_INSET: f32 = 56.0;

    #[test]
    fn fit_frame_preserves_aspect_with_rail_inset() {
        let fitted = fit_frame(0.5, 400.0 + RAIL_INSET, 600.0, RAIL_INSET);
        assert!(
            (fitted.width - 300.0).abs() < 0.01,
            "height-bound fit keeps 0.5 aspect: {fitted:?}"
        );
        assert!(
            (fitted.height - 600.0).abs() < 0.01,
            "height-bound fit uses full height: {fitted:?}"
        );

        let narrow = fit_frame(0.5, 200.0 + RAIL_INSET, 600.0, RAIL_INSET);
        assert!(
            (narrow.width - 200.0).abs() < 0.01,
            "width-bound fit uses available width: {narrow:?}"
        );
        assert!(
            (narrow.height - 400.0).abs() < 0.01,
            "width-bound fit keeps 0.5 aspect: {narrow:?}"
        );
        assert_eq!(
            fit_frame(f32::NAN, 100.0, 100.0, 0.0),
            FrameSize {
                width: 0.0,
                height: 0.0
            },
            "a NaN aspect fits nothing"
        );
    }

    #[test]
    fn maps_points_inside_and_outside_the_fitted_frame() {
        let viewport = FrameRect {
            x: 100.0,
            y: 50.0,
            width: 400.0,
            height: 400.0,
        };
        assert!(
            map_window_point_to_screen(150.0, 250.0, viewport, 0.5, false).is_none(),
            "click in left pillarbox margin must be ignored when not clamping"
        );
        let center = map_window_point_to_screen(300.0, 250.0, viewport, 0.5, false)
            .expect("center click inside fitted frame");
        assert!(
            (center.0 - 0.5).abs() < 1e-6 && (center.1 - 0.5).abs() < 1e-6,
            "center of fitted frame must map to (0.5, 0.5), got {center:?}"
        );
        let clamped = map_window_point_to_screen(120.0, 500.0, viewport, 0.5, true)
            .expect("clamped drag outside frame");
        assert_eq!(
            clamped,
            (0.0, 1.0),
            "drag outside frame must clamp to [0, 1]"
        );

        // A 16:10 Mac desktop in a wide viewport is pillarboxed left and right.
        let wide = FrameRect {
            x: 0.0,
            y: 0.0,
            width: 1000.0,
            height: 500.0,
        };
        let frame = fitted_frame_rect(wide, 1440.0 / 900.0);
        assert!(
            (frame.width - 800.0).abs() < 0.01 && (frame.x - 100.0).abs() < 0.01,
            "16:10 in 2:1 is 800 wide, centered: {frame:?}"
        );
        let top_right = map_window_point_to_screen(900.0, 0.0, wide, 1440.0 / 900.0, false)
            .expect("top-right corner is inside");
        assert!(
            (top_right.0 - 1.0).abs() < 1e-6 && top_right.1.abs() < 1e-6,
            "frame corner maps to (1, 0), got {top_right:?}"
        );
    }
}
