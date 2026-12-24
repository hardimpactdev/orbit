//! Video plumbing the Device panel's mobile streams and the Mac screen view share.
//!
//! - [`VideoToolboxDecoder`]: hardware H.264 and HEVC decoding of 4-byte length-prefixed
//!   AVCC/HVCC access units into BGRA [`DecodedFrame`]s, through macOS VideoToolbox. The only
//!   `unsafe` FFI of the Device surface lives here. Off macOS it is a stub that reports itself
//!   unsupported. [`VideoToolboxDecoder::new_surface`] and
//!   [`VideoToolboxDecoder::new_hevc_surface`] decode into `420f` `IOSurface` [`SurfaceFrame`]s
//!   instead, which GPUI's `Window::paint_surface` draws with no copy (the Mac screen view).
//! - [`DecodedFrameSlot`] and [`SurfaceFrameSlot`]: the newest decoded frame, handed from a
//!   decode thread to the UI; a newer frame replaces one the UI has not taken yet.
//! - [`fit`]: `object-fit: contain` geometry, and mapping a window point to normalized
//!   `0.0..=1.0` coordinates inside the fitted frame.
//!
//! - [`distributed`]: macOS distributed notifications behind a safe API, for the Mac screen
//!   view's hand-off with the Annotator.
//! - [`event_tap`]: the Mac screen view's full keyboard and trackpad capture, an active
//!   `CGEventTap`, with its decisions in plain Rust.
//!
//! GPUI-free, so the math and the slot are tested without a window server.

mod frame;
mod h264;
mod surface;

pub mod distributed;
pub mod event_tap;
pub mod fit;

pub use self::frame::{DecodedFrame, DecodedFrameSlot};
pub use self::h264::{
    DecodeError, K_VT_INVALID_SESSION_ERR, K_VT_VIDEO_DECODER_BAD_DATA_ERR,
    K_VT_VIDEO_DECODER_MALFUNCTION_ERR, K_VT_VIDEO_DECODER_REFERENCE_MISSING_ERR,
    VideoToolboxDecoder, rotate_bgra,
};
pub use self::surface::{
    PIXEL_FORMAT_420F, SurfaceFrame, SurfaceFrameSlot, bt601_full_range_to_rgb,
};
/// The types `SurfaceFrame::pixel_buffer` returns, as GPUI's `Window::paint_surface` takes them.
#[cfg(target_os = "macos")]
pub use objc2_core_foundation::CFRetained;
#[cfg(target_os = "macos")]
pub use objc2_core_video::CVPixelBuffer;
