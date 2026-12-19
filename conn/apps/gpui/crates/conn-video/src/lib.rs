//! Video plumbing the Device panel's mobile streams and the Mac screen view share.
//!
//! - [`VideoToolboxDecoder`]: hardware H.264 decoding of 4-byte length-prefixed AVCC access
//!   units into BGRA [`DecodedFrame`]s, through macOS VideoToolbox. The only `unsafe` FFI of
//!   the Device surface lives here. Off macOS it is a stub that reports itself unsupported.
//! - [`DecodedFrameSlot`]: the newest decoded frame, handed from a decode thread to the UI;
//!   a newer frame replaces one the UI has not taken yet.
//! - [`fit`]: `object-fit: contain` geometry, and mapping a window point to normalized
//!   `0.0..=1.0` coordinates inside the fitted frame.
//!
//! GPUI-free, so the math and the slot are tested without a window server.

mod frame;
mod h264;

pub mod fit;

pub use self::frame::{DecodedFrame, DecodedFrameSlot};
pub use self::h264::{
    DecodeError, K_VT_INVALID_SESSION_ERR, K_VT_VIDEO_DECODER_BAD_DATA_ERR,
    K_VT_VIDEO_DECODER_MALFUNCTION_ERR, K_VT_VIDEO_DECODER_REFERENCE_MISSING_ERR,
    VideoToolboxDecoder, rotate_bgra,
};
