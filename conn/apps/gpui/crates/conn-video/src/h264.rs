//! Hardware H.264 and HEVC decoding via macOS VideoToolbox (`VideoToolbox.framework`,
//! `CoreMedia.framework`, `CoreVideo.framework`, `CoreFoundation.framework`).
//!
//! Decodes 4-byte length-prefixed AVCC/HVCC access units in one of two ways, chosen when the
//! decoder is made:
//!
//! - [`VideoToolboxDecoder::new`] / [`VideoToolboxDecoder::new_hevc`]: into 32-bit BGRA
//!   [`DecodedFrame`] buffers, copied out for `gpui_kit::RenderImage` (the mobile streams, which
//!   rotate them with [`rotate_bgra`]).
//! - [`VideoToolboxDecoder::new_surface`] / [`VideoToolboxDecoder::new_hevc_surface`]: into
//!   VideoToolbox's own `420f` `CVPixelBuffer`s, `IOSurface` backed and Metal compatible, as
//!   [`SurfaceFrame`]s for GPUI's `Window::paint_surface`. No pixel is copied or converted on the
//!   CPU.
//!
//! On non-macOS targets, provides a safe unavailable stub so callers fall back to MJPEG
//! cleanly.
//!
//! A failed decode is a [`DecodeError`]. Most are not the end of the stream: after the host
//! sleeps and wakes, VideoToolbox answers `kVTInvalidSessionErr` for a session that was fine
//! before. [`DecodeError::is_recoverable`] says so; the caller then drops the decoder, makes a
//! new one from the last `avcC`/`hvcC`, skips deltas until the next keyframe and asks the sender
//! for one.

use crate::frame::DecodedFrame;

/// `kVTInvalidSessionErr`: the session was invalidated, typically by a sleep and wake.
pub const K_VT_INVALID_SESSION_ERR: i32 = -12903;
/// `kVTVideoDecoderBadDataErr`: the access unit could not be decoded.
pub const K_VT_VIDEO_DECODER_BAD_DATA_ERR: i32 = -12909;
/// `kVTVideoDecoderMalfunctionErr`: the hardware decoder failed.
pub const K_VT_VIDEO_DECODER_MALFUNCTION_ERR: i32 = -12911;
/// `kVTVideoDecoderReferenceMissingErr`: a delta frame refers to a frame the decoder lacks.
pub const K_VT_VIDEO_DECODER_REFERENCE_MISSING_ERR: i32 = -17694;

/// Why VideoToolbox could not create a session or decode an access unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodeError {
    /// The call that failed, such as `VTDecompressionSessionDecodeFrame`.
    pub stage: &'static str,
    /// Its `OSStatus`, when it returned one.
    pub status: Option<i32>,
}

impl DecodeError {
    pub(crate) const fn new(stage: &'static str, status: Option<i32>) -> Self {
        Self { stage, status }
    }

    /// Whether a fresh decoder, fed from the next IDR, is expected to work again. True for
    /// every decode-time failure (an invalidated session, bad data, a malfunction, a missing
    /// reference); false for parameter sets VideoToolbox refused and for an unsupported
    /// platform, where trying again with the same input fails the same way.
    #[must_use]
    pub fn is_recoverable(&self) -> bool {
        match self.stage {
            "VTDecompressionSessionDecodeFrame"
            | "VTDecompressionOutputCallback"
            | "CMBlockBufferCreateWithMemoryBlock"
            | "CMSampleBufferCreateReady" => true,
            "VTDecompressionSessionCreate" => matches!(
                self.status,
                Some(K_VT_INVALID_SESSION_ERR | K_VT_VIDEO_DECODER_MALFUNCTION_ERR)
            ),
            _ => false,
        }
    }

    /// Whether the session itself is gone (`kVTInvalidSessionErr`), as after a sleep and wake.
    #[must_use]
    pub const fn is_invalid_session(&self) -> bool {
        matches!(self.status, Some(K_VT_INVALID_SESSION_ERR))
    }
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(f, "{} failed ({status})", self.stage),
            None => write!(f, "{} failed", self.stage),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Rotates a tightly-packed 32-bit BGRA frame by `0`, `90` (CW), `-90`/`270` (CCW), or `180`
/// degrees, matching `DeviceStreamView`'s display orientation for portrait `serve-sim` buffers.
#[must_use]
pub fn rotate_bgra(frame: DecodedFrame, rotation_deg: i16) -> DecodedFrame {
    let w = frame.width as usize;
    let h = frame.height as usize;
    if w == 0 || h == 0 || frame.bgra.len() != w * h * 4 {
        return frame;
    }
    match rotation_deg {
        90 => {
            let mut out = vec![0u8; w * h * 4];
            let dst_w = h;
            for sy in 0..h {
                for sx in 0..w {
                    let dx = h - 1 - sy;
                    let dy = sx;
                    let src_idx = (sy * w + sx) * 4;
                    let dst_idx = (dy * dst_w + dx) * 4;
                    out[dst_idx..dst_idx + 4].copy_from_slice(&frame.bgra[src_idx..src_idx + 4]);
                }
            }
            DecodedFrame {
                width: frame.height,
                height: frame.width,
                bgra: out,
            }
        }
        -90 | 270 => {
            let mut out = vec![0u8; w * h * 4];
            let dst_w = h;
            for sy in 0..h {
                for sx in 0..w {
                    let dx = sy;
                    let dy = w - 1 - sx;
                    let src_idx = (sy * w + sx) * 4;
                    let dst_idx = (dy * dst_w + dx) * 4;
                    out[dst_idx..dst_idx + 4].copy_from_slice(&frame.bgra[src_idx..src_idx + 4]);
                }
            }
            DecodedFrame {
                width: frame.height,
                height: frame.width,
                bgra: out,
            }
        }
        180 | -180 => {
            let mut out = vec![0u8; w * h * 4];
            for sy in 0..h {
                for sx in 0..w {
                    let dx = w - 1 - sx;
                    let dy = h - 1 - sy;
                    let src_idx = (sy * w + sx) * 4;
                    let dst_idx = (dy * w + dx) * 4;
                    out[dst_idx..dst_idx + 4].copy_from_slice(&frame.bgra[src_idx..src_idx + 4]);
                }
            }
            DecodedFrame {
                width: frame.width,
                height: frame.height,
                bgra: out,
            }
        }
        _ => frame,
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;
    use std::ptr;

    use super::DecodeError;
    use crate::frame::DecodedFrame;
    use crate::surface::{PIXEL_FORMAT_420F, SurfaceFrame};

    type OSStatus = i32;
    type CVReturn = i32;
    type CFIndex = isize;
    type CFTypeRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CFStringRef = *const c_void;
    type CMFormatDescriptionRef = *const c_void;
    type CMBlockBufferRef = *mut c_void;
    type CMSampleBufferRef = *mut c_void;
    type VTDecompressionSessionRef = *mut c_void;
    type CVImageBufferRef = *mut c_void;

    const K_CF_NUMBER_SINT32_TYPE: CFIndex = 3;
    const K_CV_PIXEL_FORMAT_TYPE_32BGRA: i32 = u32::from_be_bytes(*b"BGRA") as i32;
    const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
    const K_VT_DECODE_INFO_FRAME_DROPPED: u32 = 1 << 1;
    /// Synchronous decode (bit 0 = EnableAsynchronousDecompression is cleared).
    const VT_DECODE_SYNCHRONOUS: u32 = 0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMTime {
        value: i64,
        timescale: i32,
        flags: u32,
        epoch: i64,
    }

    type VTDecompressionOutputCallback = unsafe extern "C" fn(
        decompression_output_ref_con: *mut c_void,
        source_frame_ref_con: *mut c_void,
        status: OSStatus,
        info_flags: u32,
        image_buffer: CVImageBufferRef,
        presentation_time_stamp: CMTime,
        presentation_duration: CMTime,
    );

    #[repr(C)]
    struct VTDecompressionOutputCallbackRecord {
        decompression_output_callback: Option<VTDecompressionOutputCallback>,
        decompression_output_ref_con: *mut c_void,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFAllocatorNull: CFAllocatorRef;
        static kCFBooleanTrue: CFTypeRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;

        fn CFRelease(cf: CFTypeRef);
        fn CFNumberCreate(
            allocator: CFAllocatorRef,
            the_type: CFIndex,
            value_ptr: *const c_void,
        ) -> CFNumberRef;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: CFIndex,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
    }

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
        static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
        static kCVPixelBufferMetalCompatibilityKey: CFStringRef;

        fn CVPixelBufferLockBaseAddress(
            pixel_buffer: CVImageBufferRef,
            lock_flags: u64,
        ) -> CVReturn;
        fn CVPixelBufferUnlockBaseAddress(
            pixel_buffer: CVImageBufferRef,
            unlock_flags: u64,
        ) -> CVReturn;
        fn CVPixelBufferGetWidth(pixel_buffer: CVImageBufferRef) -> usize;
        fn CVPixelBufferGetHeight(pixel_buffer: CVImageBufferRef) -> usize;
        fn CVPixelBufferGetBytesPerRow(pixel_buffer: CVImageBufferRef) -> usize;
        fn CVPixelBufferGetBaseAddress(pixel_buffer: CVImageBufferRef) -> *mut c_void;
    }

    #[link(name = "CoreMedia", kind = "framework")]
    unsafe extern "C" {
        fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
            allocator: CFAllocatorRef,
            parameter_set_count: usize,
            parameter_set_pointers: *const *const u8,
            parameter_set_sizes: *const usize,
            nal_unit_header_length: i32,
            format_description_out: *mut CMFormatDescriptionRef,
        ) -> OSStatus;

        fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            allocator: CFAllocatorRef,
            parameter_set_count: usize,
            parameter_set_pointers: *const *const u8,
            parameter_set_sizes: *const usize,
            nal_unit_header_length: i32,
            extensions: CFDictionaryRef,
            format_description_out: *mut CMFormatDescriptionRef,
        ) -> OSStatus;

        fn CMBlockBufferCreateWithMemoryBlock(
            structure_allocator: CFAllocatorRef,
            memory_block: *mut c_void,
            block_length: usize,
            block_allocator: CFAllocatorRef,
            custom_block_source: *const c_void,
            offset_to_data: usize,
            data_length: usize,
            flags: u32,
            block_buffer_out: *mut CMBlockBufferRef,
        ) -> OSStatus;

        fn CMSampleBufferCreateReady(
            allocator: CFAllocatorRef,
            data_buffer: CMBlockBufferRef,
            format_description: CMFormatDescriptionRef,
            num_samples: CFIndex,
            num_sample_timing_entries: CFIndex,
            sample_timing_array: *const c_void,
            num_sample_size_entries: CFIndex,
            sample_size_array: *const usize,
            sample_buffer_out: *mut CMSampleBufferRef,
        ) -> OSStatus;
    }

    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {
        fn VTDecompressionSessionCreate(
            allocator: CFAllocatorRef,
            video_format_description: CMFormatDescriptionRef,
            video_decoder_specification: CFDictionaryRef,
            destination_image_buffer_attributes: CFDictionaryRef,
            output_callback: *const VTDecompressionOutputCallbackRecord,
            decompression_session_out: *mut VTDecompressionSessionRef,
        ) -> OSStatus;

        fn VTDecompressionSessionDecodeFrame(
            session: VTDecompressionSessionRef,
            sample_buffer: CMSampleBufferRef,
            decode_flags: u32,
            source_frame_ref_con: *mut c_void,
            info_flags_out: *mut u32,
        ) -> OSStatus;

        fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
    }

    /// RAII guard for owned CoreFoundation/CoreMedia references.
    struct CfGuard(CFTypeRef);

    impl Drop for CfGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `CfGuard` exclusively owns a retained CF reference created with a
                // Create/Copy rule and releases it exactly once on drop.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    /// What a decoder hands back.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Output {
        /// BGRA bytes, copied out of the pixel buffer.
        Bgra,
        /// The `420f` pixel buffer itself, retained.
        Surface,
    }

    /// Output slot passed via `source_frame_ref_con` for a single synchronous decode call.
    struct DecodeOutputSlot {
        output: Output,
        frame: Option<DecodedFrame>,
        surface: Option<SurfaceFrame>,
        /// A non-zero status the callback reported for this frame.
        status: OSStatus,
    }

    unsafe extern "C" fn decode_output_callback(
        _decompression_output_ref_con: *mut c_void,
        source_frame_ref_con: *mut c_void,
        status: OSStatus,
        info_flags: u32,
        image_buffer: CVImageBufferRef,
        _presentation_time_stamp: CMTime,
        _presentation_duration: CMTime,
    ) {
        let _ = std::panic::catch_unwind(|| {
            if source_frame_ref_con.is_null() {
                return;
            }
            // SAFETY: `VTDecompressionSessionDecodeFrame` runs synchronously (`decode_flags = 0`)
            // and receives `&mut slot` as `source_frame_ref_con`, so `slot` is valid, properly
            // aligned, and exclusively borrowed for the duration of this callback.
            let slot = unsafe { &mut *source_frame_ref_con.cast::<DecodeOutputSlot>() };
            if status != 0 {
                slot.status = status;
                return;
            }
            if image_buffer.is_null() || (info_flags & K_VT_DECODE_INFO_FRAME_DROPPED) != 0 {
                return;
            }
            match slot.output {
                Output::Bgra => slot.frame = copy_bgra_pixel_buffer(image_buffer),
                // SAFETY: `image_buffer` is a non-null `CVPixelBufferRef` VideoToolbox passed to
                // this callback; `retain` takes its own reference before the callback returns.
                Output::Surface => slot.surface = unsafe { SurfaceFrame::retain(image_buffer) },
            }
        });
    }

    fn copy_bgra_pixel_buffer(pixel_buffer: CVImageBufferRef) -> Option<DecodedFrame> {
        // SAFETY: `pixel_buffer` is a non-null `CVPixelBufferRef` supplied by VideoToolbox for the
        // duration of the output callback; we lock it read-only and always unlock before return.
        let lock_res =
            unsafe { CVPixelBufferLockBaseAddress(pixel_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
        if lock_res != 0 {
            return None;
        }

        struct UnlockGuard(CVImageBufferRef);
        impl Drop for UnlockGuard {
            fn drop(&mut self) {
                // SAFETY: Matches the successful `CVPixelBufferLockBaseAddress` call above with
                // identical read-only flags.
                unsafe {
                    CVPixelBufferUnlockBaseAddress(self.0, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
                }
            }
        }
        let _unlock = UnlockGuard(pixel_buffer);

        // SAFETY: The pixel buffer is locked for reading; querying its dimensions, stride, and
        // base address is valid while locked.
        let (width, height, bytes_per_row, base) = unsafe {
            (
                CVPixelBufferGetWidth(pixel_buffer),
                CVPixelBufferGetHeight(pixel_buffer),
                CVPixelBufferGetBytesPerRow(pixel_buffer),
                CVPixelBufferGetBaseAddress(pixel_buffer).cast::<u8>(),
            )
        };

        let row_bytes = width.checked_mul(4)?;
        if width == 0 || height == 0 || base.is_null() || bytes_per_row < row_bytes {
            return None;
        }
        let total_bytes = row_bytes.checked_mul(height)?;
        let mut bgra = vec![0u8; total_bytes];

        for row in 0..height {
            let src_offset = row.checked_mul(bytes_per_row)?;
            let dst_offset = row * row_bytes;
            // SAFETY: `pixel_buffer` is locked with at least `height * bytes_per_row` readable
            // bytes starting at `base`, and `row_bytes <= bytes_per_row`.
            let src_row = unsafe { std::slice::from_raw_parts(base.add(src_offset), row_bytes) };
            bgra[dst_offset..dst_offset + row_bytes].copy_from_slice(src_row);
        }

        Some(DecodedFrame {
            width: u32::try_from(width).ok()?,
            height: u32::try_from(height).ok()?,
            bgra,
        })
    }

    /// Codec-specific parameter sets used to build a `CMFormatDescription`.
    enum FormatConfig<'a> {
        H264 {
            sps: &'a [Vec<u8>],
            pps: &'a [Vec<u8>],
        },
        Hevc {
            vps: &'a [Vec<u8>],
            sps: &'a [Vec<u8>],
            pps: &'a [Vec<u8>],
        },
    }

    /// Synchronous macOS VideoToolbox H.264/HEVC decoder producing 32-bit BGRA frames
    /// ([`Self::new`], [`Self::new_hevc`]) or `420f` surface frames
    /// ([`Self::new_surface`], [`Self::new_hevc_surface`]).
    pub struct VideoToolboxDecoder {
        format_desc: CMFormatDescriptionRef,
        session: VTDecompressionSessionRef,
        output: Output,
    }

    // SAFETY: `VideoToolboxDecoder` exclusively owns its `CMFormatDescriptionRef` and
    // `VTDecompressionSessionRef`, performs only synchronous decoding through `&mut self`, and
    // invalidates/releases them on `Drop`. Moving it across worker threads is sound.
    unsafe impl Send for VideoToolboxDecoder {}

    impl std::fmt::Debug for VideoToolboxDecoder {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("VideoToolboxDecoder")
                .finish_non_exhaustive()
        }
    }

    impl Drop for VideoToolboxDecoder {
        fn drop(&mut self) {
            if !self.session.is_null() {
                // SAFETY: All decode calls are synchronous, so no async callback can reference
                // this session when `Drop` runs. Invalidate before releasing per VideoToolbox docs.
                unsafe {
                    VTDecompressionSessionInvalidate(self.session);
                    CFRelease(self.session.cast::<c_void>());
                }
                self.session = ptr::null_mut();
            }
            if !self.format_desc.is_null() {
                // SAFETY: `self.format_desc` is a retained `CMFormatDescriptionRef` owned by self.
                unsafe { CFRelease(self.format_desc) };
                self.format_desc = ptr::null();
            }
        }
    }

    impl VideoToolboxDecoder {
        /// Returns `true` on macOS where VideoToolbox is linked.
        #[must_use]
        pub const fn is_supported() -> bool {
            true
        }

        /// Creates a VideoToolbox decompression session from H.264 SPS and PPS NAL units
        /// (without Annex-B start codes or length prefixes) configured for 4-byte AVCC samples,
        /// decoding into BGRA for [`Self::decode_avcc`].
        pub fn new(sps_list: &[Vec<u8>], pps_list: &[Vec<u8>]) -> Result<Self, DecodeError> {
            Self::create(
                FormatConfig::H264 {
                    sps: sps_list,
                    pps: pps_list,
                },
                Output::Bgra,
            )
        }

        /// Like [`Self::new`], but decoding into `420f` (full-range 4:2:0) pixel buffers that
        /// are `IOSurface` backed and Metal compatible, for [`Self::decode_avcc_surface`].
        pub fn new_surface(
            sps_list: &[Vec<u8>],
            pps_list: &[Vec<u8>],
        ) -> Result<Self, DecodeError> {
            Self::create(
                FormatConfig::H264 {
                    sps: sps_list,
                    pps: pps_list,
                },
                Output::Surface,
            )
        }

        /// Creates a VideoToolbox decompression session from HEVC VPS, SPS, and PPS NAL units
        /// (without Annex-B start codes or length prefixes) configured for 4-byte HVCC samples,
        /// decoding into BGRA for [`Self::decode_avcc`].
        pub fn new_hevc(
            vps_list: &[Vec<u8>],
            sps_list: &[Vec<u8>],
            pps_list: &[Vec<u8>],
        ) -> Result<Self, DecodeError> {
            Self::create(
                FormatConfig::Hevc {
                    vps: vps_list,
                    sps: sps_list,
                    pps: pps_list,
                },
                Output::Bgra,
            )
        }

        /// Like [`Self::new_hevc`], but decoding into `420f` (full-range 4:2:0) pixel buffers that
        /// are `IOSurface` backed and Metal compatible, for [`Self::decode_avcc_surface`].
        pub fn new_hevc_surface(
            vps_list: &[Vec<u8>],
            sps_list: &[Vec<u8>],
            pps_list: &[Vec<u8>],
        ) -> Result<Self, DecodeError> {
            Self::create(
                FormatConfig::Hevc {
                    vps: vps_list,
                    sps: sps_list,
                    pps: pps_list,
                },
                Output::Surface,
            )
        }

        fn create(format: FormatConfig<'_>, output: Output) -> Result<Self, DecodeError> {
            let format_desc = create_format_description(format)?;
            let fmt_guard = CfGuard(format_desc);

            let dest_attrs = destination_attributes(output)?;
            let _attrs_guard = CfGuard(dest_attrs);

            let callback = VTDecompressionOutputCallbackRecord {
                decompression_output_callback: Some(decode_output_callback),
                decompression_output_ref_con: ptr::null_mut(),
            };
            let mut session: VTDecompressionSessionRef = ptr::null_mut();
            // SAFETY: `format_desc` and `dest_attrs` are valid CF objects, `callback` points to
            // a valid stack record copied by VideoToolbox, and `session` receives an owned handle.
            let session_status = unsafe {
                VTDecompressionSessionCreate(
                    ptr::null(),
                    format_desc,
                    ptr::null(),
                    dest_attrs,
                    &callback,
                    &mut session,
                )
            };
            if session_status != 0 || session.is_null() {
                return Err(DecodeError::new(
                    "VTDecompressionSessionCreate",
                    Some(session_status),
                ));
            }

            // Transfer ownership of `format_desc` out of `fmt_guard` into `Self`.
            std::mem::forget(fmt_guard);
            Ok(Self {
                format_desc,
                session,
                output,
            })
        }

        /// Synchronously decodes a 4-byte length-prefixed AVCC H.264 access unit into BGRA.
        /// A decoder from [`Self::new_surface`] refuses it.
        pub fn decode_avcc(
            &mut self,
            avcc_sample: &[u8],
        ) -> Result<Option<DecodedFrame>, DecodeError> {
            if self.output != Output::Bgra {
                return Err(DecodeError::new("decode_avcc on a surface decoder", None));
            }
            Ok(self.decode(avcc_sample)?.frame)
        }

        /// Synchronously decodes a 4-byte length-prefixed AVCC H.264 access unit into a
        /// retained `420f` pixel buffer. A decoder from [`Self::new`] refuses it.
        pub fn decode_avcc_surface(
            &mut self,
            avcc_sample: &[u8],
        ) -> Result<Option<SurfaceFrame>, DecodeError> {
            if self.output != Output::Surface {
                return Err(DecodeError::new(
                    "decode_avcc_surface on a BGRA decoder",
                    None,
                ));
            }
            Ok(self.decode(avcc_sample)?.surface)
        }

        fn decode(&mut self, avcc_sample: &[u8]) -> Result<DecodeOutputSlot, DecodeError> {
            let mut slot = DecodeOutputSlot {
                output: self.output,
                frame: None,
                surface: None,
                status: 0,
            };
            if avcc_sample.is_empty() {
                return Ok(slot);
            }

            let mut block_buf: CMBlockBufferRef = ptr::null_mut();
            // SAFETY: `avcc_sample` lives through the synchronous decode call below; passing
            // `kCFAllocatorNull` as `block_allocator` ensures CoreMedia never frees our slice.
            let block_status = unsafe {
                CMBlockBufferCreateWithMemoryBlock(
                    ptr::null(),
                    avcc_sample.as_ptr().cast_mut().cast::<c_void>(),
                    avcc_sample.len(),
                    kCFAllocatorNull,
                    ptr::null(),
                    0,
                    avcc_sample.len(),
                    0,
                    &mut block_buf,
                )
            };
            if block_status != 0 || block_buf.is_null() {
                return Err(DecodeError::new(
                    "CMBlockBufferCreateWithMemoryBlock",
                    Some(block_status),
                ));
            }
            let _block_guard = CfGuard(block_buf.cast::<c_void>());

            let sample_size = avcc_sample.len();
            let mut sample_buf: CMSampleBufferRef = ptr::null_mut();
            // SAFETY: `block_buf` and `self.format_desc` are valid CoreMedia objects, and
            // `sample_size` matches `num_sample_size_entries = 1`.
            let sample_status = unsafe {
                CMSampleBufferCreateReady(
                    ptr::null(),
                    block_buf,
                    self.format_desc,
                    1,
                    0,
                    ptr::null(),
                    1,
                    &sample_size,
                    &mut sample_buf,
                )
            };
            if sample_status != 0 || sample_buf.is_null() {
                return Err(DecodeError::new(
                    "CMSampleBufferCreateReady",
                    Some(sample_status),
                ));
            }
            let _sample_guard = CfGuard(sample_buf.cast::<c_void>());

            let mut info_flags: u32 = 0;
            // SAFETY: `self.session` and `sample_buf` are valid, `decode_flags = 0` forces
            // synchronous completion before returning, so `&mut slot` remains valid for the
            // callback and `avcc_sample` outlives `sample_buf`.
            let decode_status = unsafe {
                VTDecompressionSessionDecodeFrame(
                    self.session,
                    sample_buf,
                    VT_DECODE_SYNCHRONOUS,
                    ptr::from_mut(&mut slot).cast::<c_void>(),
                    &mut info_flags,
                )
            };
            if decode_status != 0 {
                return Err(DecodeError::new(
                    "VTDecompressionSessionDecodeFrame",
                    Some(decode_status),
                ));
            }
            if slot.status != 0 {
                return Err(DecodeError::new(
                    "VTDecompressionOutputCallback",
                    Some(slot.status),
                ));
            }
            Ok(slot)
        }
    }

    /// Builds a retained `CMFormatDescription` from H.264 or HEVC parameter sets with 4-byte NAL
    /// length prefixes.
    fn create_format_description(
        format: FormatConfig<'_>,
    ) -> Result<CMFormatDescriptionRef, DecodeError> {
        let mut format_desc: CMFormatDescriptionRef = ptr::null();
        match format {
            FormatConfig::H264 { sps, pps } => {
                if sps.is_empty() || pps.is_empty() {
                    return Err(DecodeError::new("missing H.264 SPS or PPS", None));
                }
                let mut ptrs: Vec<*const u8> = Vec::with_capacity(sps.len() + pps.len());
                let mut sizes: Vec<usize> = Vec::with_capacity(sps.len() + pps.len());
                for nal in sps.iter().chain(pps.iter()) {
                    if !nal.is_empty() {
                        ptrs.push(nal.as_ptr());
                        sizes.push(nal.len());
                    }
                }
                if ptrs.len() < 2 {
                    return Err(DecodeError::new("insufficient H.264 parameter sets", None));
                }
                // SAFETY: `ptrs` and `sizes` have identical length >= 2 and point to valid slices
                // alive for the duration of this call; `format_desc` receives a retained reference.
                let fmt_status = unsafe {
                    CMVideoFormatDescriptionCreateFromH264ParameterSets(
                        ptr::null(),
                        ptrs.len(),
                        ptrs.as_ptr(),
                        sizes.as_ptr(),
                        4,
                        &mut format_desc,
                    )
                };
                if fmt_status != 0 || format_desc.is_null() {
                    return Err(DecodeError::new(
                        "CMVideoFormatDescriptionCreateFromH264ParameterSets",
                        Some(fmt_status),
                    ));
                }
            }
            FormatConfig::Hevc { vps, sps, pps } => {
                if vps.is_empty() || sps.is_empty() || pps.is_empty() {
                    return Err(DecodeError::new("missing HEVC VPS, SPS, or PPS", None));
                }
                let total = vps.len() + sps.len() + pps.len();
                let mut ptrs: Vec<*const u8> = Vec::with_capacity(total);
                let mut sizes: Vec<usize> = Vec::with_capacity(total);
                for nal in vps.iter().chain(sps.iter()).chain(pps.iter()) {
                    if !nal.is_empty() {
                        ptrs.push(nal.as_ptr());
                        sizes.push(nal.len());
                    }
                }
                if ptrs.len() < 3 {
                    return Err(DecodeError::new("insufficient HEVC parameter sets", None));
                }
                // SAFETY: `ptrs` and `sizes` have identical length >= 3 and point to valid slices
                // alive for the duration of this call; `extensions` is NULL; `format_desc`
                // receives a retained reference.
                let fmt_status = unsafe {
                    CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                        ptr::null(),
                        ptrs.len(),
                        ptrs.as_ptr(),
                        sizes.as_ptr(),
                        4,
                        ptr::null(),
                        &mut format_desc,
                    )
                };
                if fmt_status != 0 || format_desc.is_null() {
                    return Err(DecodeError::new(
                        "CMVideoFormatDescriptionCreateFromHEVCParameterSets",
                        Some(fmt_status),
                    ));
                }
            }
        }
        Ok(format_desc)
    }

    /// A retained `CFNumber` holding `value` (`kCFNumberSInt32Type`), owned by the guard.
    fn sint32(value: i32) -> Result<CfGuard, DecodeError> {
        // SAFETY: `&value` points to a valid `i32` matching `kCFNumberSInt32Type`.
        let number = unsafe {
            CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                ptr::from_ref(&value).cast::<c_void>(),
            )
        };
        if number.is_null() {
            return Err(DecodeError::new("CFNumberCreate", None));
        }
        Ok(CfGuard(number))
    }

    /// A retained `CFDictionary` of CF keys and values, with CFType callbacks.
    fn dictionary(
        keys: &[CFTypeRef],
        values: &[CFTypeRef],
    ) -> Result<CFDictionaryRef, DecodeError> {
        debug_assert_eq!(keys.len(), values.len(), "one value per key");
        let count = CFIndex::try_from(keys.len().min(values.len()))
            .map_err(|_| DecodeError::new("CFDictionaryCreate", None))?;
        // SAFETY: `keys` and `values` hold `count` valid CF objects each; the CFType callbacks
        // retain them into the dictionary.
        let dict = unsafe {
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                count,
                ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            )
        };
        if dict.is_null() {
            return Err(DecodeError::new("CFDictionaryCreate", None));
        }
        Ok(dict)
    }

    /// The decoder's destination pixel buffer attributes: BGRA, or `420f` in an `IOSurface`
    /// that Metal may read. Retained; the caller releases it.
    fn destination_attributes(output: Output) -> Result<CFDictionaryRef, DecodeError> {
        match output {
            Output::Bgra => {
                let format = sint32(K_CV_PIXEL_FORMAT_TYPE_32BGRA)?;
                // SAFETY: Reading an immutable CoreVideo constant.
                let key = unsafe { kCVPixelBufferPixelFormatTypeKey };
                dictionary(&[key], &[format.0])
            }
            Output::Surface => {
                // Four-character codes are positive, so the bits fit an i32 unchanged.
                let format = sint32(PIXEL_FORMAT_420F.cast_signed())?;
                // An empty dictionary asks for an IOSurface with default properties.
                let surface_props = CfGuard(dictionary(&[], &[])?);
                // SAFETY: Reading immutable CoreFoundation and CoreVideo constants.
                let (format_key, surface_key, metal_key, yes) = unsafe {
                    (
                        kCVPixelBufferPixelFormatTypeKey,
                        kCVPixelBufferIOSurfacePropertiesKey,
                        kCVPixelBufferMetalCompatibilityKey,
                        kCFBooleanTrue,
                    )
                };
                dictionary(
                    &[format_key, surface_key, metal_key],
                    &[format.0, surface_props.0, yes],
                )
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod fallback {
    use super::DecodeError;
    use crate::frame::DecodedFrame;
    use crate::surface::SurfaceFrame;

    const UNSUPPORTED: DecodeError = DecodeError::new("VideoToolbox (macOS only)", None);

    #[derive(Debug)]
    pub struct VideoToolboxDecoder;

    impl VideoToolboxDecoder {
        #[must_use]
        pub const fn is_supported() -> bool {
            false
        }

        pub fn new(_sps_list: &[Vec<u8>], _pps_list: &[Vec<u8>]) -> Result<Self, DecodeError> {
            Err(UNSUPPORTED)
        }

        pub fn new_surface(
            _sps_list: &[Vec<u8>],
            _pps_list: &[Vec<u8>],
        ) -> Result<Self, DecodeError> {
            Err(UNSUPPORTED)
        }

        pub fn new_hevc(
            _vps_list: &[Vec<u8>],
            _sps_list: &[Vec<u8>],
            _pps_list: &[Vec<u8>],
        ) -> Result<Self, DecodeError> {
            Err(UNSUPPORTED)
        }

        pub fn new_hevc_surface(
            _vps_list: &[Vec<u8>],
            _sps_list: &[Vec<u8>],
            _pps_list: &[Vec<u8>],
        ) -> Result<Self, DecodeError> {
            Err(UNSUPPORTED)
        }

        pub fn decode_avcc(
            &mut self,
            _avcc_sample: &[u8],
        ) -> Result<Option<DecodedFrame>, DecodeError> {
            Err(UNSUPPORTED)
        }

        pub fn decode_avcc_surface(
            &mut self,
            _avcc_sample: &[u8],
        ) -> Result<Option<SurfaceFrame>, DecodeError> {
            Err(UNSUPPORTED)
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub use self::fallback::VideoToolboxDecoder;
#[cfg(target_os = "macos")]
pub use self::macos::VideoToolboxDecoder;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_bgra_pixels_correctly_for_all_orientations() {
        // 2x1 image: left pixel = [1,2,3,255], right pixel = [4,5,6,255].
        let frame = DecodedFrame {
            width: 2,
            height: 1,
            bgra: vec![1, 2, 3, 255, 4, 5, 6, 255],
        };
        let cw = rotate_bgra(
            DecodedFrame {
                width: frame.width,
                height: frame.height,
                bgra: frame.bgra.clone(),
            },
            90,
        );
        assert_eq!(
            (cw.width, cw.height),
            (1, 2),
            "90deg CW transposes 2x1 -> 1x2"
        );
        assert_eq!(
            cw.bgra,
            vec![1, 2, 3, 255, 4, 5, 6, 255],
            "90deg CW puts left pixel at top (0,0) and right pixel at bottom (0,1)"
        );

        let ccw = rotate_bgra(
            DecodedFrame {
                width: frame.width,
                height: frame.height,
                bgra: frame.bgra.clone(),
            },
            -90,
        );
        assert_eq!(
            (ccw.width, ccw.height),
            (1, 2),
            "-90deg CCW transposes 2x1 -> 1x2"
        );
        assert_eq!(
            ccw.bgra,
            vec![4, 5, 6, 255, 1, 2, 3, 255],
            "-90deg CCW puts right pixel at top (0,0) and left pixel at bottom (0,1)"
        );

        let flip = rotate_bgra(frame, 180);
        assert_eq!((flip.width, flip.height), (2, 1), "180deg keeps 2x1");
        assert_eq!(
            flip.bgra,
            vec![4, 5, 6, 255, 1, 2, 3, 255],
            "180deg reverses pixel order"
        );
    }

    #[test]
    fn classifies_decode_errors_by_stage_and_status() {
        let sleep_wake = DecodeError::new(
            "VTDecompressionSessionDecodeFrame",
            Some(K_VT_INVALID_SESSION_ERR),
        );
        assert!(
            sleep_wake.is_recoverable() && sleep_wake.is_invalid_session(),
            "an invalidated session after sleep/wake is recoverable"
        );
        assert!(
            DecodeError::new(
                "VTDecompressionOutputCallback",
                Some(K_VT_VIDEO_DECODER_BAD_DATA_ERR)
            )
            .is_recoverable(),
            "bad data reported through the callback is recoverable"
        );
        assert!(
            !DecodeError::new(
                "CMVideoFormatDescriptionCreateFromH264ParameterSets",
                Some(-12710)
            )
            .is_recoverable(),
            "refused H.264 parameter sets fail the same way again"
        );
        assert!(
            !DecodeError::new(
                "CMVideoFormatDescriptionCreateFromHEVCParameterSets",
                Some(-12710)
            )
            .is_recoverable(),
            "refused HEVC parameter sets fail the same way again"
        );
        assert_eq!(
            sleep_wake.to_string(),
            "VTDecompressionSessionDecodeFrame failed (-12903)",
            "Display names the stage and status"
        );
    }

    /// Real 16x16 solid-blue H.264 Baseline Profile SPS, PPS and IDR (AVCC, 4-byte length).
    #[cfg(target_os = "macos")]
    fn blue_idr_fixture() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let sps = vec![
            0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x1e, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
            0x00, 0x03, 0x00, 0xc8, 0x3c, 0x48, 0x99, 0x20,
        ];
        let pps = vec![0x68, 0xcb, 0x83, 0xcb, 0x20];
        let idr = [
            0x65, 0x88, 0x84, 0x0a, 0xf1, 0x18, 0xa0, 0x00, 0x27, 0xa7, 0x1c, 0x00, 0x04, 0xbe,
            0x23, 0x80, 0x00, 0x82, 0xee,
        ];
        let mut avcc_sample = Vec::with_capacity(4 + idr.len());
        avcc_sample.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        avcc_sample.extend_from_slice(&idr);
        (sps, pps, avcc_sample)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn videotoolbox_decodes_real_h264_idr_frame_to_a_420f_iosurface() {
        let (sps, pps, avcc_sample) = blue_idr_fixture();
        let mut decoder = VideoToolboxDecoder::new_surface(&[sps], &[pps])
            .expect("VideoToolbox must create a surface session from valid H.264 SPS/PPS");
        let frame = decoder
            .decode_avcc_surface(&avcc_sample)
            .expect("VideoToolbox must decode a valid IDR keyframe")
            .expect("synchronous decode must produce a SurfaceFrame");
        assert_eq!(
            (frame.width(), frame.height()),
            (16, 16),
            "the surface keeps the stream's size"
        );
        assert_eq!(
            frame.pixel_format(),
            crate::PIXEL_FORMAT_420F,
            "the decoder outputs full-range 420f, the only format GPUI's surface renderer takes"
        );
        assert!(
            frame.is_iosurface_backed(),
            "the pixel buffer lives in an IOSurface, so Metal reads it without a copy"
        );
        let [r, g, b] = frame.rgb_at(8, 8).expect("the planes are readable");
        assert!(
            b > 200 && r < 40 && g < 40,
            "BT.601 full-range conversion gives the fixture's solid blue, got {:?}",
            [r, g, b]
        );
        assert!(
            frame.rgb_at(16, 0).is_none(),
            "a pixel outside the frame has no colour"
        );
        assert!(
            decoder.decode_avcc(&avcc_sample).is_err(),
            "a surface decoder does not copy BGRA"
        );

        // The frame outlives its decoder and moves to another thread, as it does to the UI.
        drop(decoder);
        let slot = std::sync::Arc::new(crate::SurfaceFrameSlot::default());
        let producer = std::sync::Arc::clone(&slot);
        std::thread::spawn(move || producer.store(frame))
            .join()
            .expect("thread");
        let moved = slot.take().expect("the slot holds the frame");
        let painted = moved.pixel_buffer();
        assert_eq!(
            objc2_core_video::CVPixelBufferGetWidth(&painted),
            16,
            "the buffer GPUI paints is the decoded one, still valid after the decoder is gone"
        );
        assert!(
            moved
                .rgb_at(0, 0)
                .is_some_and(|[r, g, b]| b > 200 && r < 40 && g < 40),
            "and its pixels are unchanged"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn videotoolbox_decodes_real_h264_idr_frame_to_bgra() {
        let (sps, pps, avcc_sample) = blue_idr_fixture();
        let mut decoder = VideoToolboxDecoder::new(&[sps], &[pps])
            .expect("VideoToolbox must create a decompression session from valid H.264 SPS/PPS");
        let decoded = decoder
            .decode_avcc(&avcc_sample)
            .expect("VideoToolbox must decode a valid IDR keyframe")
            .expect("synchronous decode must produce a DecodedFrame");

        assert_eq!(
            (decoded.width, decoded.height),
            (16, 16),
            "decoded H.264 frame dimensions must be 16x16"
        );
        assert_eq!(
            decoded.bgra.len(),
            16 * 16 * 4,
            "decoded BGRA buffer must hold 16x16x4 bytes"
        );
        // Solid blue pixel in 32-bit BGRA: B high, G low, R low, A=255.
        assert!(
            decoded.bgra[0] > 200
                && decoded.bgra[1] < 40
                && decoded.bgra[2] < 40
                && decoded.bgra[3] == 255,
            "expected solid blue BGRA pixel, got {:?}",
            &decoded.bgra[..4]
        );
    }

    /// Real 16x16 solid-blue HEVC Main `hvcC` record and 4-byte length-prefixed HVCC keyframe
    /// emitted by macOS VideoToolbox (the Remote Control helper's HEVC encoder settings).
    #[cfg(target_os = "macos")]
    fn blue_hevc_fixture() -> (Vec<u8>, Vec<u8>) {
        let hvcc = vec![
            0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0xb0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1e, 0xf0,
            0x00, 0xfc, 0xfd, 0xf8, 0xf8, 0x00, 0x00, 0x0b, 0x03, 0xa0, 0x00, 0x01, 0x00, 0x18,
            0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00,
            0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0x0b, 0xc0, 0x90, 0xa1, 0x00, 0x01, 0x00,
            0x2a, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00, 0x03,
            0x00, 0x00, 0x03, 0x00, 0x1e, 0xa0, 0x14, 0x20, 0x41, 0xc0, 0x93, 0x0c, 0xe2, 0x02,
            0xfb, 0x91, 0x64, 0x52, 0xff, 0xcb, 0x9f, 0xc4, 0xfe, 0xa6, 0xe0, 0x20, 0x20, 0xc0,
            0x10, 0xa2, 0x00, 0x01, 0x00, 0x07, 0x44, 0x01, 0xc0, 0x72, 0xf0, 0x53, 0x24,
        ];
        let hvcc_sample = vec![
            0x00, 0x00, 0x00, 0x3b, 0x4e, 0x01, 0x05, 0x32, 0x47, 0x56, 0x4a, 0xdc, 0x5c, 0x4c,
            0x43, 0x3f, 0x94, 0xef, 0xc5, 0x11, 0x3c, 0xd1, 0x43, 0xa8, 0x01, 0x00, 0x00, 0x03,
            0x00, 0x01, 0x03, 0x00, 0x00, 0x03, 0x00, 0x01, 0x02, 0x00, 0x00, 0x87, 0x00, 0x0b,
            0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x3b, 0x60, 0x0c, 0x03, 0x91, 0x3f,
            0x01, 0x0d, 0xff, 0xff, 0xff, 0xff, 0x80, 0x00, 0x00, 0x00, 0x3f, 0x28, 0x01, 0xaf,
            0x32, 0x34, 0x90, 0xf5, 0x7e, 0x89, 0xbf, 0xfe, 0xad, 0xc8, 0x7f, 0x65, 0xf0, 0xfd,
            0x41, 0xd0, 0x5d, 0x89, 0xd4, 0xcd, 0xe6, 0xfb, 0xf0, 0x3b, 0xfa, 0x96, 0x2d, 0x46,
            0xe0, 0xb1, 0x6e, 0x43, 0x1a, 0x63, 0xff, 0x40, 0x00, 0x00, 0x06, 0xdc, 0x90, 0x81,
            0xf5, 0x90, 0xed, 0xfa, 0x3f, 0xca, 0x9a, 0x03, 0xe7, 0xfa, 0x4e, 0x4a, 0xcd, 0xf2,
            0x45, 0x31, 0x75, 0x26,
        ];
        (hvcc, hvcc_sample)
    }

    /// Minimal ISO/IEC 14496-15 `hvcC` extractor for the crate's own HEVC decode tests.
    #[cfg(target_os = "macos")]
    fn extract_hvcc_parameter_sets(hvcc: &[u8]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<Vec<u8>>) {
        assert!(hvcc.len() >= 23 && hvcc[0] == 1, "valid hvcC header");
        let num_arrays = usize::from(hvcc[22]);
        let mut offset = 23;
        let (mut vps, mut sps, mut pps) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..num_arrays {
            let nal_type = hvcc[offset] & 0x3f;
            let count = usize::from(u16::from_be_bytes([hvcc[offset + 1], hvcc[offset + 2]]));
            offset += 3;
            for _ in 0..count {
                let len = usize::from(u16::from_be_bytes([hvcc[offset], hvcc[offset + 1]]));
                offset += 2;
                let nal = hvcc[offset..offset + len].to_vec();
                offset += len;
                match nal_type {
                    32 => vps.push(nal),
                    33 => sps.push(nal),
                    34 => pps.push(nal),
                    _ => {}
                }
            }
        }
        (vps, sps, pps)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn videotoolbox_decodes_real_hevc_keyframe_from_hvcc_to_420f_iosurface_and_bgra() {
        let (hvcc, hvcc_sample) = blue_hevc_fixture();
        let (vps, sps, pps) = extract_hvcc_parameter_sets(&hvcc);

        let mut surface_decoder = VideoToolboxDecoder::new_hevc_surface(&vps, &sps, &pps)
            .expect("VideoToolbox must create an HEVC surface session from a real hvcC");
        let frame = surface_decoder
            .decode_avcc_surface(&hvcc_sample)
            .expect("VideoToolbox must decode a real HEVC keyframe")
            .expect("synchronous HEVC decode must produce a SurfaceFrame");
        assert_eq!((frame.width(), frame.height()), (16, 16));
        assert_eq!(frame.pixel_format(), crate::PIXEL_FORMAT_420F);
        assert!(frame.is_iosurface_backed());
        let [r, g, b] = frame.rgb_at(8, 8).expect("the planes are readable");
        assert!(
            b > 200 && r < 40 && g < 40,
            "HEVC 420f decode must recover solid blue, got {:?}",
            [r, g, b]
        );

        let mut bgra_decoder = VideoToolboxDecoder::new_hevc(&vps, &sps, &pps)
            .expect("VideoToolbox must create an HEVC BGRA session from a real hvcC");
        let decoded = bgra_decoder
            .decode_avcc(&hvcc_sample)
            .expect("VideoToolbox must decode HEVC keyframe to BGRA")
            .expect("synchronous HEVC decode must produce a DecodedFrame");
        assert_eq!((decoded.width, decoded.height), (16, 16));
        assert!(
            decoded.bgra[0] > 200
                && decoded.bgra[1] < 40
                && decoded.bgra[2] < 40
                && decoded.bgra[3] == 255,
            "expected solid blue BGRA pixel from HEVC, got {:?}",
            &decoded.bgra[..4]
        );
    }
}
