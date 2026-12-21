import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

/// One encoded access unit.
struct EncodedFrame {
    /// The frame, already framed for the socket: length prefix, tag (0x02 or 0x03), AVCC bytes.
    let frame: Data
    let isKeyFrame: Bool
    /// The stream's format, which holds the SPS and PPS.
    let format: CMFormatDescription?
    /// Wall-clock time from `VTCompressionSessionEncodeFrame` until the output callback ran.
    let encodeNanos: UInt64
}

/// The C callback VideoToolbox calls with each encoded frame. `refcon` is the encoder.
private let encoderOutputCallback: VTCompressionOutputCallback = { refcon, sourceFrameRefcon, status, flags, sampleBuffer in
    guard let refcon else { return }
    let finished = DispatchTime.now().uptimeNanoseconds
    let encodeNanos: UInt64
    if let sourceFrameRefcon {
        let started = UInt64(UInt(bitPattern: sourceFrameRefcon))
        encodeNanos = finished >= started ? finished &- started : 0
    } else {
        encodeNanos = 0
    }
    let encoder = Unmanaged<H264Encoder>.fromOpaque(refcon).takeUnretainedValue()
    encoder.deliver(status: status, flags: flags, sampleBuffer: sampleBuffer, encodeNanos: encodeNanos)
}

/// An H.264 VTCompressionSession for one stream size.
///
/// `output` runs on a VideoToolbox thread. Call `invalidate()` before dropping the encoder:
/// the session holds a reference to it until then.
final class H264Encoder: @unchecked Sendable {
    enum Output {
        case frame(EncodedFrame)
        case dropped
        case failed(OSStatus)
    }

    /// Target average bit rate for screen content (20 Mbit/s); text and UI typically emit 7–11 Mbit/s.
    static let targetBitRate = 20_000_000

    let width: Int
    let height: Int
    let fps: Int
    private let preferHardware: Bool
    private(set) var usingHardwareAcceleration = false
    private let output: (Output) -> Void
    private var session: VTCompressionSession?
    private var retainedSelf: Unmanaged<H264Encoder>?

    init(
        width: Int,
        height: Int,
        fps: Int,
        preferHardware: Bool = true,
        output: @escaping (Output) -> Void
    ) {
        self.width = width
        self.height = height
        self.fps = fps
        self.preferHardware = preferHardware
        self.output = output
    }

    /// Creates and prepares the session.
    func open() -> OSStatus {
        let refcon = Unmanaged.passRetained(self)
        let spec: [String: Any] = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder as String: preferHardware,
        ]
        var created: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            width: Int32(width),
            height: Int32(height),
            codecType: kCMVideoCodecType_H264,
            encoderSpecification: spec as CFDictionary,
            imageBufferAttributes: nil,
            compressedDataAllocator: nil,
            outputCallback: encoderOutputCallback,
            refcon: refcon.toOpaque(),
            compressionSessionOut: &created
        )
        guard status == noErr, let created else {
            refcon.release()
            return status == noErr ? OSStatus(kVTParameterErr) : status
        }
        session = created
        retainedSelf = refcon

        set(created, kVTCompressionPropertyKey_RealTime, kCFBooleanFalse)
        set(created, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse)
        set(created, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel)
        // `0` lets Apple's AVE H.264 encoder pick its default GOP (~30 frames). Use `Int32.max`
        // with a 30 s duration backstop so normal keyframes come from start/reconfigure/recovery
        // while any lost request still recovers within 30 s.
        set(created, kVTCompressionPropertyKey_MaxKeyFrameInterval, NSNumber(value: Int32.max))
        set(created, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, NSNumber(value: 30.0))
        set(created, kVTCompressionPropertyKey_AverageBitRate, NSNumber(value: Self.targetBitRate))
        set(created, kVTCompressionPropertyKey_ExpectedFrameRate, NSNumber(value: fps))
        set(created, kVTCompressionPropertyKey_MaxFrameDelayCount, NSNumber(value: 0))
        // The stream's colour, as capture produces it: BT.601 coefficients over sRGB (BT.709)
        // primaries and transfer. Full range follows the `420f` input.
        set(created, kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4)
        set(created, kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2)
        set(created, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2)
        let prepared = VTCompressionSessionPrepareToEncodeFrames(created)
        if prepared != noErr {
            invalidate()
            return prepared
        }
        var hwRaw: Unmanaged<AnyObject>?
        let hwStatus = withUnsafeMutablePointer(to: &hwRaw) { ptr in
            VTSessionCopyProperty(
                created,
                key: kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
                allocator: kCFAllocatorDefault,
                valueOut: UnsafeMutableRawPointer(ptr)
            )
        }
        if hwStatus == noErr, let flag = hwRaw?.takeRetainedValue() as? Bool {
            usingHardwareAcceleration = flag
        } else {
            usingHardwareAcceleration = false
            connLog("could not read UsingHardwareAcceleratedVideoEncoder (OSStatus \(hwStatus))")
        }
        return noErr
    }

    /// Queues one frame. The result arrives through `output`.
    func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, forceKeyFrame: Bool) -> OSStatus {
        guard let session else { return OSStatus(kVTInvalidSessionErr) }
        let properties: CFDictionary? = forceKeyFrame
            ? [kVTEncodeFrameOptionKey_ForceKeyFrame as String: true] as CFDictionary
            : nil
        let started = DispatchTime.now().uptimeNanoseconds
        let frameRefcon = UnsafeMutableRawPointer(bitPattern: UInt(truncatingIfNeeded: started | 1))
        let status = VTCompressionSessionEncodeFrame(
            session,
            imageBuffer: pixelBuffer,
            presentationTimeStamp: pts,
            duration: .invalid,
            frameProperties: properties,
            sourceFrameRefcon: frameRefcon,
            infoFlagsOut: nil
        )
        // With RealTime=false, the software H.264 encoder can buffer a frame until a later one
        // arrives, stalling a single-in-flight pipeline on the first frame. Flush up to `pts`.
        if status == noErr && !usingHardwareAcceleration {
            _ = VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: pts)
        }
        return status
    }

    /// Blocks until every frame queued so far has been delivered through `output`.
    func completeFrames() {
        guard let session else { return }
        _ = VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
    }

    /// Flushes pending frames, ends the session and drops its reference to the encoder.
    func invalidate() {
        if let session {
            _ = VTCompressionSessionCompleteFrames(session, untilPresentationTimeStamp: .invalid)
            VTCompressionSessionInvalidate(session)
            self.session = nil
        }
        retainedSelf?.release()
        retainedSelf = nil
    }

    fileprivate func deliver(
        status: OSStatus,
        flags: VTEncodeInfoFlags,
        sampleBuffer: CMSampleBuffer?,
        encodeNanos: UInt64
    ) {
        guard status == noErr else {
            output(.failed(status))
            return
        }
        guard !flags.contains(.frameDropped), let sampleBuffer,
              let blockBuffer = CMSampleBufferGetDataBuffer(sampleBuffer)
        else {
            output(.dropped)
            return
        }
        let isKeyFrame = Self.isSync(sampleBuffer)
        let length = CMBlockBufferGetDataLength(blockBuffer)
        guard length > 0, length + 1 <= ScreenProtocol.maxFrameBytes else {
            output(.dropped)
            return
        }
        // Prefix and tag, then the AVCC bytes VideoToolbox produced, copied once.
        var frame = Data(capacity: ScreenProtocol.lengthPrefixBytes + 1 + length)
        Framing.appendHeader(to: &frame, tag: isKeyFrame ? .keyFrame : .deltaFrame, len: length + 1)
        let headerBytes = frame.count
        frame.count = headerBytes + length
        let copied = frame.withUnsafeMutableBytes { (buffer: UnsafeMutableRawBufferPointer) -> OSStatus in
            guard let base = buffer.baseAddress else { return OSStatus(kVTParameterErr) }
            return CMBlockBufferCopyDataBytes(
                blockBuffer,
                atOffset: 0,
                dataLength: length,
                destination: base + headerBytes
            )
        }
        guard copied == noErr else {
            output(.failed(copied))
            return
        }
        output(.frame(EncodedFrame(
            frame: frame,
            isKeyFrame: isKeyFrame,
            format: CMSampleBufferGetFormatDescription(sampleBuffer),
            encodeNanos: encodeNanos
        )))
    }

    /// A frame is an IDR unless its attachments say `NotSync`.
    private static func isSync(_ sampleBuffer: CMSampleBuffer) -> Bool {
        guard let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false)
            as? [[String: Any]],
            let first = attachments.first
        else {
            return true
        }
        let notSync = (first[kCMSampleAttachmentKey_NotSync as String] as? Bool) ?? false
        return !notSync
    }

    private func set(_ session: VTCompressionSession, _ key: CFString, _ value: CFTypeRef) {
        let status = VTSessionSetProperty(session, key: key, value: value)
        if status != noErr {
            connLog("encoder property \(key) not set (OSStatus \(status))")
        }
    }
}

/// Builds the `avcC` decoder configuration record (ISO/IEC 14496-15) from a format's SPS and
/// PPS, with `lengthSizeMinusOne = 3`.
enum AvcConfig {
    static func record(from format: CMFormatDescription) -> Data? {
        var count = 0
        var nalHeaderLength: Int32 = 0
        let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            format,
            parameterSetIndex: 0,
            parameterSetPointerOut: nil,
            parameterSetSizeOut: nil,
            parameterSetCountOut: &count,
            nalUnitHeaderLengthOut: &nalHeaderLength
        )
        guard status == noErr, count >= 2 else { return nil }
        if nalHeaderLength != 4 {
            connLog("the encoder uses \(nalHeaderLength)-byte NAL lengths, not 4")
            return nil
        }
        var sps: [Data] = []
        var pps: [Data] = []
        for index in 0..<count {
            var pointer: UnsafePointer<UInt8>?
            var size = 0
            let rc = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format,
                parameterSetIndex: index,
                parameterSetPointerOut: &pointer,
                parameterSetSizeOut: &size,
                parameterSetCountOut: nil,
                nalUnitHeaderLengthOut: nil
            )
            guard rc == noErr, let pointer, size > 0, size <= 0xFFFF else { return nil }
            let set = Data(bytes: pointer, count: size)
            switch set[set.startIndex] & 0x1F {
            case 7: sps.append(set)
            case 8: pps.append(set)
            default: break
            }
        }
        guard let firstSPS = sps.first, firstSPS.count >= 4, !pps.isEmpty,
              sps.count <= 31, pps.count <= 255
        else {
            return nil
        }
        var record = Data()
        record.append(1) // configurationVersion
        let s = firstSPS.startIndex
        record.append(firstSPS[s + 1]) // AVCProfileIndication
        record.append(firstSPS[s + 2]) // profile_compatibility
        record.append(firstSPS[s + 3]) // AVCLevelIndication
        record.append(0xFF) // reserved (6 bits) + lengthSizeMinusOne = 3
        record.append(0xE0 | UInt8(sps.count)) // reserved (3 bits) + numOfSequenceParameterSets
        for set in sps {
            record.append(UInt8(set.count >> 8))
            record.append(UInt8(set.count & 0xFF))
            record.append(set)
        }
        record.append(UInt8(pps.count)) // numOfPictureParameterSets
        for set in pps {
            record.append(UInt8(set.count >> 8))
            record.append(UInt8(set.count & 0xFF))
            record.append(set)
        }
        return record
    }
}
