//! Zero-copy decoded frames: VideoToolbox's own `420f` `CVPixelBuffer`, `IOSurface` backed and
//! Metal compatible, handed to GPUI's `Window::paint_surface` as it is. Nothing is copied or
//! converted on the CPU: GPUI samples the luma and chroma planes as Metal textures and converts
//! them with the BT.601 full-range matrix in [`bt601_full_range_to_rgb`].
//!
//! [`SurfaceFrameSlot`] hands the newest frame from the decode thread to the UI, as
//! [`crate::DecodedFrameSlot`] does for BGRA frames.

use std::sync::Mutex;

/// `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` (`420f`): full-range 8-bit 4:2:0, a luma
/// plane and an interleaved Cb/Cr plane. The only format GPUI's surface renderer takes.
pub const PIXEL_FORMAT_420F: u32 = u32::from_be_bytes(*b"420f");

/// Full-range BT.601 Y′CbCr to 8-bit RGB, with the exact coefficients of GPUI's
/// `surface_fragment` shader: `R = Y + 1.402 (Cr − ½)`, `G = Y − 0.3441 (Cb − ½) − 0.7141
/// (Cr − ½)`, `B = Y + 1.772 (Cb − ½)`, all in `0.0..=1.0`.
#[must_use]
pub fn bt601_full_range_to_rgb(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let y = f32::from(y) / 255.0;
    let cb = f32::from(cb) / 255.0;
    let cr = f32::from(cr) / 255.0;
    let r = 1.402f32.mul_add(cr, y) - 0.7010;
    let g = (-0.7141f32).mul_add(cr, (-0.3441f32).mul_add(cb, y)) + 0.5291;
    let b = 1.772f32.mul_add(cb, y) - 0.8860;
    // In range after the clamp, so the cast cannot truncate.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to 0..=255 first"
    )]
    let channel = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [channel(r), channel(g), channel(b)]
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;
    use std::ptr::NonNull;

    use objc2_core_foundation::CFRetained;
    use objc2_core_video::CVPixelBuffer;

    type CVReturn = i32;
    type CVPixelBufferRef = *mut c_void;

    const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferGetWidth(pixel_buffer: CVPixelBufferRef) -> usize;
        fn CVPixelBufferGetHeight(pixel_buffer: CVPixelBufferRef) -> usize;
        fn CVPixelBufferGetPixelFormatType(pixel_buffer: CVPixelBufferRef) -> u32;
        fn CVPixelBufferGetIOSurface(pixel_buffer: CVPixelBufferRef) -> *mut c_void;
        fn CVPixelBufferGetPlaneCount(pixel_buffer: CVPixelBufferRef) -> usize;
        fn CVPixelBufferLockBaseAddress(pixel_buffer: CVPixelBufferRef, flags: u64) -> CVReturn;
        fn CVPixelBufferUnlockBaseAddress(pixel_buffer: CVPixelBufferRef, flags: u64) -> CVReturn;
        fn CVPixelBufferGetBaseAddressOfPlane(
            pixel_buffer: CVPixelBufferRef,
            plane: usize,
        ) -> *mut c_void;
        fn CVPixelBufferGetBytesPerRowOfPlane(
            pixel_buffer: CVPixelBufferRef,
            plane: usize,
        ) -> usize;
        fn CVPixelBufferGetWidthOfPlane(pixel_buffer: CVPixelBufferRef, plane: usize) -> usize;
        fn CVPixelBufferGetHeightOfPlane(pixel_buffer: CVPixelBufferRef, plane: usize) -> usize;
    }

    /// A decoded frame as VideoToolbox produced it: a retained `420f` `CVPixelBuffer`.
    pub struct SurfaceFrame {
        buffer: CFRetained<CVPixelBuffer>,
        width: u32,
        height: u32,
    }

    // SAFETY: A `CVPixelBuffer` is a CoreFoundation object: its retain count is atomic, so the
    // `CFRetained` may be dropped or cloned on any thread. VideoToolbox hands the buffer to the
    // output callback only once the frame is fully written, and its pool reuses a buffer only
    // after every retain is gone, so the pixels never change while this frame holds it. This
    // type only ever reads them (`ycbcr_at` locks read-only), and GPUI's renderer only samples
    // them. So moving a frame from the decode thread to the UI thread is sound. It is not
    // `Sync`: nothing needs to share one between threads at once.
    unsafe impl Send for SurfaceFrame {}

    impl std::fmt::Debug for SurfaceFrame {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("SurfaceFrame")
                .field("width", &self.width)
                .field("height", &self.height)
                .field(
                    "pixel_format",
                    &format_args!("{:#010x}", self.pixel_format()),
                )
                .finish()
        }
    }

    impl SurfaceFrame {
        /// Retains `image_buffer`, a `CVPixelBufferRef` VideoToolbox handed to its output
        /// callback. `None` for a null or empty buffer.
        ///
        /// # Safety
        /// `image_buffer` must be null or a valid `CVPixelBufferRef` for this call.
        pub(crate) unsafe fn retain(image_buffer: *mut c_void) -> Option<Self> {
            let raw = NonNull::new(image_buffer.cast::<CVPixelBuffer>())?;
            // SAFETY: The caller guarantees a valid pixel buffer; `retain` adds the +1 this
            // `CFRetained` releases on drop.
            let buffer = unsafe { CFRetained::retain(raw) };
            // SAFETY: `buffer` is a valid pixel buffer for as long as it is retained.
            let (width, height) = unsafe {
                (
                    CVPixelBufferGetWidth(image_buffer),
                    CVPixelBufferGetHeight(image_buffer),
                )
            };
            let width = u32::try_from(width).ok().filter(|w| *w > 0)?;
            let height = u32::try_from(height).ok().filter(|h| *h > 0)?;
            Some(Self {
                buffer,
                width,
                height,
            })
        }

        fn raw(&self) -> CVPixelBufferRef {
            CFRetained::as_ptr(&self.buffer).as_ptr().cast::<c_void>()
        }

        /// Width in pixels.
        #[must_use]
        pub const fn width(&self) -> u32 {
            self.width
        }

        /// Height in pixels.
        #[must_use]
        pub const fn height(&self) -> u32 {
            self.height
        }

        /// The buffer for `Window::paint_surface`: another retain of the same pixels, no copy.
        #[must_use]
        pub fn pixel_buffer(&self) -> CFRetained<CVPixelBuffer> {
            self.buffer.clone()
        }

        /// The buffer's `OSType` pixel format; [`super::PIXEL_FORMAT_420F`] for this decoder.
        #[must_use]
        pub fn pixel_format(&self) -> u32 {
            // SAFETY: `self.buffer` is a retained, valid pixel buffer.
            unsafe { CVPixelBufferGetPixelFormatType(self.raw()) }
        }

        /// Whether the pixels live in an `IOSurface`, which Metal reads without a copy.
        #[must_use]
        pub fn is_iosurface_backed(&self) -> bool {
            // SAFETY: `self.buffer` is a retained, valid pixel buffer; the surface is only
            // compared with null, never used.
            unsafe { !CVPixelBufferGetIOSurface(self.raw()).is_null() }
        }

        /// The `(Y, Cb, Cr)` bytes at pixel `(x, y)`, read from the planes on the CPU (for
        /// checks and tests; drawing never reads them). `None` outside the frame or for a
        /// buffer that is not two-plane 4:2:0.
        #[must_use]
        pub fn ycbcr_at(&self, x: u32, y: u32) -> Option<[u8; 3]> {
            if x >= self.width || y >= self.height {
                return None;
            }
            let buffer = self.raw();
            // SAFETY: `buffer` is retained and valid; plane queries need no lock.
            if unsafe { CVPixelBufferGetPlaneCount(buffer) } != 2 {
                return None;
            }
            // SAFETY: Locked read-only and unlocked with the same flags below.
            if unsafe { CVPixelBufferLockBaseAddress(buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) }
                != 0
            {
                return None;
            }
            let (x, y) = (x as usize, y as usize);
            let read = |plane: usize, column: usize, row: usize, bytes: usize| -> Option<Vec<u8>> {
                // SAFETY: The buffer is locked; these describe plane `plane`'s readable bytes.
                let (base, stride, width, height) = unsafe {
                    (
                        CVPixelBufferGetBaseAddressOfPlane(buffer, plane).cast::<u8>(),
                        CVPixelBufferGetBytesPerRowOfPlane(buffer, plane),
                        CVPixelBufferGetWidthOfPlane(buffer, plane),
                        CVPixelBufferGetHeightOfPlane(buffer, plane),
                    )
                };
                if base.is_null() || column >= width || row >= height {
                    return None;
                }
                let offset = row
                    .checked_mul(stride)?
                    .checked_add(column.checked_mul(bytes)?)?;
                if offset + bytes > stride.checked_mul(height)? {
                    return None;
                }
                // SAFETY: `offset + bytes` is inside the plane's `stride * height` bytes, which
                // stay mapped while the buffer is locked.
                Some(unsafe { std::slice::from_raw_parts(base.add(offset), bytes) }.to_vec())
            };
            let luma = read(0, x, y, 1);
            let chroma = read(1, x / 2, y / 2, 2);
            // SAFETY: Matches the successful read-only lock above.
            unsafe { CVPixelBufferUnlockBaseAddress(buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
            match (luma?.as_slice(), chroma?.as_slice()) {
                (&[y], &[cb, cr]) => Some([y, cb, cr]),
                _ => None,
            }
        }

        /// The RGB GPUI draws at pixel `(x, y)`: [`Self::ycbcr_at`] through
        /// [`super::bt601_full_range_to_rgb`].
        #[must_use]
        pub fn rgb_at(&self, x: u32, y: u32) -> Option<[u8; 3]> {
            self.ycbcr_at(x, y)
                .map(|[y, cb, cr]| super::bt601_full_range_to_rgb(y, cb, cr))
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod fallback {
    /// A decoded surface frame. Only macOS decodes them; elsewhere none is ever made.
    #[derive(Debug)]
    pub struct SurfaceFrame {
        width: u32,
        height: u32,
    }

    impl SurfaceFrame {
        #[must_use]
        pub const fn width(&self) -> u32 {
            self.width
        }

        #[must_use]
        pub const fn height(&self) -> u32 {
            self.height
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub use self::fallback::SurfaceFrame;
#[cfg(target_os = "macos")]
pub use self::macos::SurfaceFrame;

/// The newest decoded surface frame. Storing replaces a frame the UI has not taken, so a slow
/// UI drops stale frames (and their buffers go back to the decoder's pool) instead of queueing
/// them.
#[derive(Debug, Default)]
pub struct SurfaceFrameSlot {
    latest: Mutex<Option<SurfaceFrame>>,
}

impl SurfaceFrameSlot {
    /// Puts `frame` in the slot, dropping any frame still there.
    pub fn store(&self, frame: SurfaceFrame) {
        if let Ok(mut guard) = self.latest.lock() {
            *guard = Some(frame);
        }
    }

    /// Takes the newest frame, leaving the slot empty.
    pub fn take(&self) -> Option<SurfaceFrame> {
        self.latest.lock().ok().and_then(|mut guard| guard.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bt601_full_range_matches_the_gpui_shader() {
        // The shader centres chroma at exactly 0.5, while 8-bit neutral chroma is 128/255, so
        // neutral colours come out up to 1/255 warm, as GPUI draws them.
        let close = |got: [u8; 3], want: [u8; 3]| {
            got.iter()
                .zip(want)
                .all(|(g, w)| (i16::from(*g) - i16::from(w)).abs() <= 2)
        };
        let black = bt601_full_range_to_rgb(0, 128, 128);
        assert!(close(black, [0, 0, 0]), "black: {black:?}");
        let white = bt601_full_range_to_rgb(255, 128, 128);
        assert!(close(white, [255, 255, 255]), "white: {white:?}");
        let grey = bt601_full_range_to_rgb(128, 128, 128);
        assert!(
            close(grey, [128, 128, 128]),
            "mid grey stays neutral: {grey:?}"
        );
        // Pure sRGB red, green and blue, encoded with the BT.601 full-range matrix.
        let red = bt601_full_range_to_rgb(76, 85, 255);
        assert!(close(red, [255, 0, 0]), "red: {red:?}");
        let green = bt601_full_range_to_rgb(150, 44, 21);
        assert!(close(green, [0, 255, 0]), "green: {green:?}");
        let blue = bt601_full_range_to_rgb(29, 255, 107);
        assert!(close(blue, [0, 0, 255]), "blue: {blue:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn surface_frame_is_send_so_it_can_leave_the_decode_thread() {
        fn assert_send<T: Send>() {}
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send::<SurfaceFrame>();
        assert_send_sync::<SurfaceFrameSlot>();
    }
}
