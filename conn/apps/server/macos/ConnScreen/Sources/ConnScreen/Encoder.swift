import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

/// One encoded access unit.
struct EncodedFrame {
    /// The frame, already framed for the socket: length prefix, tag (0x02 or 0x03), AVCC/HVCC bytes.
    let frame: Data
    let isKeyFrame: Bool
    /// The stream's format, which holds the parameter sets (SPS/PPS or VPS/SPS/PPS).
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
    let encoder = Unmanaged<VideoEncoder>.fromOpaque(refcon).takeUnretainedValue()
    encoder.deliver(status: status, flags: flags, sampleBuffer: sampleBuffer, encodeNanos: encodeNanos)
}

/// A VTCompressionSession (H.264 High or HEVC Main) for one stream size.
///
/// `output` runs on a VideoToolbox thread. Call `invalidate()` before dropping the encoder:
/// the session holds a reference to it until then.
final class VideoEncoder: @unchecked Sendable {
    enum Settings {
        case quality(refresh: Float, inter: Float)
        case baseline
        case realTimeControl

        // The real-time candidate passed the PSNR and bitrate checks but took
        // longer to encode on macOS 27. Keep the 20 Mbit/s baseline in production.
        static let shipping = Settings.baseline
        static let realTimeCandidate = Settings.quality(refresh: 0.98, inter: 0.80)
        static let refreshInterval = 8
    }

    // At 20 Mbit/s, real-time encoding alone loses detail on Retina text.
    static func useRealTime(qualityStatus: OSStatus) -> Bool {
        qualityStatus == noErr
    }

    enum Output {
        case frame(EncodedFrame)
        case dropped
        case failed(OSStatus)
    }

    /// Target average bit rate for screen content (20 Mbit/s); text and UI typically emit less.
    static let targetBitRate = 20_000_000

    let width: Int
    let height: Int
    let fps: Int
    let codec: VideoCodec
    private let preferHardware: Bool
    private let settings: Settings
    private let applyQuality: (VTCompressionSession, Float) -> OSStatus
    private var framesSinceRefresh = 0
    private var currentQuality: Float?
    private(set) var qualityStatus: OSStatus?
    private(set) var realTimeEnabled = false
    private(set) var usingHardwareAcceleration = false
    private let output: (Output) -> Void
    private var session: VTCompressionSession?
    private var retainedSelf: Unmanaged<VideoEncoder>?

    init(
        width: Int,
        height: Int,
        fps: Int,
        codec: VideoCodec = .h264,
        preferHardware: Bool = true,
        settings: Settings = .shipping,
        applyQuality: @escaping (VTCompressionSession, Float) -> OSStatus = { session, target in
            VTSessionSetProperty(session, key: kVTCompressionPropertyKey_Quality, value: NSNumber(value: target))
        },
        output: @escaping (Output) -> Void
    ) {
        self.width = width
        self.height = height
        self.fps = fps
        self.codec = codec
        self.preferHardware = preferHardware
        self.settings = settings
        self.applyQuality = applyQuality
        self.output = output
    }

    /// Creates and prepares the session.
    func open() -> OSStatus {
        open(settings: settings)
    }

    private func open(settings: Settings, requireHardware: Bool = false) -> OSStatus {
        let refcon = Unmanaged.passRetained(self)
        let spec: [String: Any] = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder as String: preferHardware,
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder as String: requireHardware,
        ]
        let codecType: CMVideoCodecType = codec == .hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264
        var created: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: kCFAllocatorDefault,
            width: Int32(width),
            height: Int32(height),
            codecType: codecType,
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

        let profileLevel: CFString = codec == .hevc
            ? kVTProfileLevel_HEVC_Main_AutoLevel
            : kVTProfileLevel_H264_High_AutoLevel
        let realTime: Bool
        switch settings {
        case .quality(let target, _):
            realTime = setQuality(created, target)
        case .baseline:
            realTime = false
        case .realTimeControl:
            realTime = true
        }
        let realTimeStatus = set(
            created, kVTCompressionPropertyKey_RealTime, realTime ? kCFBooleanTrue : kCFBooleanFalse
        )
        realTimeEnabled = realTime && realTimeStatus == noErr
        set(created, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse)
        set(created, kVTCompressionPropertyKey_ProfileLevel, profileLevel)
        // `0` lets Apple's AVE encoder pick its default GOP (~30 frames). Use `Int32.max`
        // with a 30 s duration backstop so normal keyframes come from start/reconfigure/recovery
        // while any lost request still recovers within 30 s.
        set(created, kVTCompressionPropertyKey_MaxKeyFrameInterval, NSNumber(value: Int32.max))
        set(created, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, NSNumber(value: 30.0))
        // Do not set `DataRateLimits`: even a loose 2×/1 s cap drops HEVC static-text PSNR
        // measurably on Apple's hardware encoder.
        set(created, kVTCompressionPropertyKey_AverageBitRate, NSNumber(value: Self.targetBitRate))
        set(created, kVTCompressionPropertyKey_ExpectedFrameRate, NSNumber(value: fps))
        if case .quality = settings, realTime {
            // Both encoders can predict from alternate frames at full output fps.
            // VideoToolbox advertises the H.264 property by name only.
            let layerKey = codec == .hevc
                ? kVTCompressionPropertyKey_BaseLayerFrameRate
                : "AverageNonDroppableFrameRate" as CFString
            guard realTimeEnabled,
                  set(created, layerKey, NSNumber(value: Double(fps) / 2)) == noErr,
                  codec != .hevc || set(
                    created, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanFalse
                  ) == noErr
            else {
                invalidate()
                return open(settings: .baseline)
            }
        }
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

    private func setQuality(_ session: VTCompressionSession, _ target: Float) -> Bool {
        if currentQuality == target { return true }
        let status = applyQuality(session, target)
        qualityStatus = status
        guard Self.useRealTime(qualityStatus: status) else {
            connLog("encoder rejected Quality (OSStatus \(status)), using RealTime=false")
            return false
        }
        currentQuality = target
        return true
    }

    /// Queues one frame. The result arrives through `output`.
    func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, forceKeyFrame: Bool) -> OSStatus {
        // Refresh new text on every fourth base-layer frame, even during long
        // runs without a forced keyframe. The GOP and frame rate stay unchanged.
        if forceKeyFrame { framesSinceRefresh = 0 }
        if let session, realTimeEnabled, case let .quality(refresh, inter) = settings,
           !setQuality(session, framesSinceRefresh == 0 ? refresh : inter) {
            // A rejected change leaves the old target in force. Reopen without
            // Quality so the baseline rate controller owns this and later frames.
            let requireHardware = usingHardwareAcceleration
            invalidate()
            let status = open(settings: .baseline, requireHardware: requireHardware)
            guard status == noErr else { return status }
        }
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
        if status == noErr && realTimeEnabled {
            framesSinceRefresh = (framesSinceRefresh + 1) % Settings.refreshInterval
        }
        // With RealTime=false, the software encoder can buffer a frame until a later one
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
            currentQuality = nil
            framesSinceRefresh = 0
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
        let length = CMBlockBufferGetDataLength(blockBuffer)
        guard length > 0, length + 1 <= ScreenProtocol.maxFrameBytes else {
            output(.dropped)
            return
        }
        // Prefix and tag, then the AVCC/HVCC bytes VideoToolbox produced, copied once.
        var frame = Data(capacity: ScreenProtocol.lengthPrefixBytes + 1 + length)
        Framing.appendHeader(to: &frame, tag: .deltaFrame, len: length + 1)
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
        let isKeyFrame: Bool
        switch codec {
        case .h264:
            isKeyFrame = Self.isSync(sampleBuffer)
        case .hevc:
            isKeyFrame = frame.withUnsafeBytes { buffer in
                Self.containsHEVCKeyFrameNAL(UnsafeRawBufferPointer(rebasing: buffer[headerBytes...]))
            }
        }
        if isKeyFrame {
            frame[ScreenProtocol.lengthPrefixBytes] = FrameTag.keyFrame.rawValue
        }
        output(.frame(EncodedFrame(
            frame: frame,
            isKeyFrame: isKeyFrame,
            format: CMSampleBufferGetFormatDescription(sampleBuffer),
            encodeNanos: encodeNanos
        )))
    }

    /// Returns true when 4-byte length-prefixed HEVC NAL units contain an IRAP slice:
    /// BLA (16–18), IDR (19–20), or CRA (21). Works even when VideoToolbox marks CRA with
    /// `NotSync` (with reordering off, there are no leading pictures depending on prior frames).
    static func containsHEVCKeyFrameNAL(_ hvccPayload: UnsafeRawBufferPointer) -> Bool {
        var offset = 0
        let count = hvccPayload.count
        while offset + 4 <= count {
            let nalLen = (Int(hvccPayload[offset]) << 24)
                | (Int(hvccPayload[offset + 1]) << 16)
                | (Int(hvccPayload[offset + 2]) << 8)
                | Int(hvccPayload[offset + 3])
            offset += 4
            guard nalLen > 0, nalLen <= count - offset else {
                return false
            }
            let nalType = (hvccPayload[offset] >> 1) & 0x3F
            if (16...21).contains(nalType) {
                return true
            }
            offset += nalLen
        }
        return false
    }

    static func containsHEVCKeyFrameNAL(_ hvccPayload: Data) -> Bool {
        hvccPayload.withUnsafeBytes { Self.containsHEVCKeyFrameNAL($0) }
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

    @discardableResult
    private func set(_ session: VTCompressionSession, _ key: CFString, _ value: CFTypeRef) -> OSStatus {
        let status = VTSessionSetProperty(session, key: key, value: value)
        if status != noErr {
            connLog("encoder property \(key) not set (OSStatus \(status))")
        }
        return status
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

/// Extracts the `hvcC` decoder configuration record (ISO/IEC 14496-15) from an HEVC format
/// description, confirming 4-byte NAL length prefixes (`lengthSizeMinusOne = 3`) and VPS/SPS/PPS.
enum HevcConfig {
    static func record(from format: CMFormatDescription) -> Data? {
        var count = 0
        var nalHeaderLength: Int32 = 0
        let status = CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
            format,
            parameterSetIndex: 0,
            parameterSetPointerOut: nil,
            parameterSetSizeOut: nil,
            parameterSetCountOut: &count,
            nalUnitHeaderLengthOut: &nalHeaderLength
        )
        guard status == noErr, count >= 3 else { return nil }
        if nalHeaderLength != 4 {
            connLog("the HEVC encoder uses \(nalHeaderLength)-byte NAL lengths, not 4")
            return nil
        }
        guard let atoms = CMFormatDescriptionGetExtension(
            format,
            extensionKey: kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms
        ) as? [String: Any],
            let record = atoms["hvcC"] as? Data,
            record.count >= 23,
            record[record.startIndex] == 1,
            (record[record.startIndex + 21] & 0x03) == 3
        else {
            return nil
        }
        return record
    }
}

/// Builds the decoder configuration record (`avcC` or `hvcC`) for a negotiated codec.
enum DecoderConfig {
    static func record(for codec: VideoCodec, from format: CMFormatDescription) -> Data? {
        switch codec {
        case .h264: return AvcConfig.record(from: format)
        case .hevc: return HevcConfig.record(from: format)
        }
    }
}
