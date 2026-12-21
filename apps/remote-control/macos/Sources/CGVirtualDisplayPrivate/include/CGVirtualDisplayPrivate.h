// CoreGraphics' virtual display classes. They are private: macOS ships them in
// CoreGraphics.framework (its SDK stub exports the four classes) but declares them in no public
// header. Only the members Remote Control uses are declared here.
//
// A virtual display is a real display to the window server: it has a CGDirectDisplayID, a mode,
// a place in the arrangement, and ScreenCaptureKit lists it. It lives as long as its
// CGVirtualDisplay object.

#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>

NS_ASSUME_NONNULL_BEGIN

@class CGVirtualDisplay;

/// What a virtual display is, fixed when it is created.
@interface CGVirtualDisplayDescriptor : NSObject
/// The queue `terminationHandler` runs on.
@property (retain, nonatomic, nullable) dispatch_queue_t queue;
@property (retain, nonatomic, nullable) NSString *name;
/// The largest mode, in pixels. A HiDPI mode whose pixels exceed it falls back to 1x.
@property (nonatomic) unsigned int maxPixelsWide;
@property (nonatomic) unsigned int maxPixelsHigh;
@property (nonatomic) CGSize sizeInMillimeters;
/// macOS keeps a display's arrangement per vendor, product and serial number.
@property (nonatomic) unsigned int vendorID;
@property (nonatomic) unsigned int productID;
@property (nonatomic) unsigned int serialNum;
@property (copy, nonatomic, nullable) void (^terminationHandler)(id _Nullable sender, CGVirtualDisplay *_Nullable display);
@end

/// One mode, in points.
@interface CGVirtualDisplayMode : NSObject
@property (readonly, nonatomic) NSUInteger width;
@property (readonly, nonatomic) NSUInteger height;
@property (readonly, nonatomic) double refreshRate;
- (instancetype)initWithWidth:(NSUInteger)width height:(NSUInteger)height refreshRate:(double)refreshRate;
@end

/// The modes a virtual display offers, applied live.
@interface CGVirtualDisplaySettings : NSObject
@property (retain, nonatomic) NSArray<CGVirtualDisplayMode *> *modes;
/// 1 for 2x (HiDPI) modes, 0 for 1x.
@property (nonatomic) unsigned int hiDPI;
@end

@interface CGVirtualDisplay : NSObject
@property (readonly, nonatomic) CGDirectDisplayID displayID;
- (nullable instancetype)initWithDescriptor:(CGVirtualDisplayDescriptor *)descriptor;
/// Applies `settings`. On the main thread of an AppKit process this blocks for about 290 ms;
/// on another thread it returns in 20 to 35 ms.
- (BOOL)applySettings:(CGVirtualDisplaySettings *)settings;
@end

NS_ASSUME_NONNULL_END
