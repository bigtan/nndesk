/**
 * @file crates/media/src/capture/mac_sck_bridge.m
 * @brief macOS ScreenCaptureKit（SCStream + SCShareableContent）低延迟屏幕采集 C ABI 桥接层。
 *
 * 关键设计：
 * - `minimumFrameInterval = CMTimeMake(9, fps * 10)`（0.9 / fps）规避与 WindowServer 交付时钟拍频丢帧；
 * - `queueDepth = 8` 配合单槽最新帧覆写（latest-wins），立即释放未消费旧帧防止 WindowServer 停流；
 * - 不按 `SCFrameStatus` 过滤，任何携带有效 `CVImageBuffer` 的 `CMSampleBuffer` 均为真实画面更新；
 * - 唤醒或显示器热插拔时对 `SCShareableContent` 执行最多 3 次退避重试；
 * - 明确区分物理像素分辨率（`CGDisplayModeGetPixelWidth/Height`）与逻辑点坐标（`CGDisplayBounds`）；
 * - 兼容 ARC 与非 ARC 编译模式（`__has_feature(objc_arc)`）。
 *
 * @author kongweiguang
 */

#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>

#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>

#if __has_feature(objc_arc)
#define NNDESK_RETAIN(obj) (obj)
#define NNDESK_RELEASE(obj) ((void)(obj))
#define NNDESK_AUTORELEASE_POOL_BEGIN @autoreleasepool {
#define NNDESK_AUTORELEASE_POOL_END }
#define NNDESK_BRIDGE_RETAINED(obj) ((__bridge_retained void *)(obj))
#define NNDESK_BRIDGE_TRANSFER(type, ptr) ((__bridge_transfer type)(ptr))
#define NNDESK_BRIDGE(type, ptr) ((__bridge type)(ptr))
#else
#define NNDESK_RETAIN(obj) [(obj) retain]
#define NNDESK_RELEASE(obj) [(obj) release]
#define NNDESK_AUTORELEASE_POOL_BEGIN NSAutoreleasePool *_pool = [[NSAutoreleasePool alloc] init];
#define NNDESK_AUTORELEASE_POOL_END [_pool drain];
#define NNDESK_BRIDGE_RETAINED(obj) ((void *)[(obj) retain])
#define NNDESK_BRIDGE_TRANSFER(type, ptr) ((type)(ptr))
#define NNDESK_BRIDGE(type, ptr) ((type)(ptr))
#endif

#define NNDESK_MAX_DISPLAYS 32
#define NNDESK_DISPLAY_NAME_CAP 128
#define NNDESK_WAKE_RETRY_MAX 3

typedef struct NNDeskMacDisplayInfo {
  uint32_t cg_display_id;
  uint32_t pixel_width;
  uint32_t pixel_height;
  int32_t logical_x;
  int32_t logical_y;
  uint32_t logical_width;
  uint32_t logical_height;
  uint16_t refresh_hz;
  uint16_t scale_percent;
  uint8_t is_primary;
  uint8_t is_virtual;
  char name[NNDESK_DISPLAY_NAME_CAP];
} NNDeskMacDisplayInfo;

typedef struct NNDeskSckFrameResult {
  void *sample_buffer;
  uint32_t width;
  uint32_t height;
  uint32_t pixel_format;
  uint64_t capture_timestamp_us;
} NNDeskSckFrameResult;

/// 同步拉取最新 `SCShareableContent`（用于显示器查找与唤醒重刷），同时回传系统错误码以区分权限拒绝（-3801）与无屏。
static SCShareableContent *nndesk_copy_shareable_content(NSInteger *outErrorCode)
    API_AVAILABLE(macos(12.3)) {
  __block SCShareableContent *captured = nil;
  __block NSInteger errCode = 0;
  dispatch_semaphore_t sem = dispatch_semaphore_create(0);

  [SCShareableContent
      getShareableContentExcludingDesktopWindows:NO
                             onScreenWindowsOnly:YES
                               completionHandler:^(SCShareableContent *content, NSError *error) {
                                 if (error) {
                                   errCode = error.code;
                                 } else if (content) {
                                   captured = NNDESK_RETAIN(content);
                                 }
                                 dispatch_semaphore_signal(sem);
                               }];

  long waitRes = dispatch_semaphore_wait(
      sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC)));
#if !__has_feature(objc_arc)
  dispatch_release(sem);
#endif
  if (outErrorCode) {
    *outErrorCode = (waitRes != 0) ? -3 : errCode;
  }
  return captured;
}

/// 校验回调 `CMSampleBuffer` 是否携带可用像素图像缓冲。
static BOOL nndesk_is_usable_image_sample_buffer(CMSampleBufferRef sample_buffer) {
  return sample_buffer != NULL && CMSampleBufferIsValid(sample_buffer) &&
         CMSampleBufferGetImageBuffer(sample_buffer) != NULL;
}

/// 通过纯线程安全 CoreGraphics API 生成可读显示器名称，完全避免在后台线程或无头 `nndesk-host` 中访问 AppKit `NSScreen`。
static NSString *nndesk_display_friendly_name(CGDirectDisplayID display_id, uint32_t display_index) {
  if (CGDisplayIsBuiltin(display_id)) {
    return @"Built-in Display";
  }
  return [NSString stringWithFormat:@"External Display %u", (unsigned int)(display_index + 1)];
}

API_AVAILABLE(macos(12.3))
@interface NNDeskSckCapturer : NSObject <SCStreamDelegate, SCStreamOutput>
@property(nonatomic, assign) CGDirectDisplayID displayID;
@property(nonatomic, assign) int32_t frameRate;
@property(nonatomic, assign) OSType pixelFormat;
@property(nonatomic, assign) uint32_t pixelWidth;
@property(nonatomic, assign) uint32_t pixelHeight;
@property(nonatomic, strong) SCShareableContent *shareableContent;
@property(nonatomic, strong) SCContentFilter *contentFilter;
@property(nonatomic, strong) SCStreamConfiguration *streamConfiguration;
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, assign) CMSampleBufferRef latestSampleBuffer;
@property(nonatomic, assign) BOOL stopping;
@property(nonatomic, assign) BOOL streamFailed;
@end

API_AVAILABLE(macos(12.3))
@implementation NNDeskSckCapturer {
  dispatch_semaphore_t _frameSignal;
  dispatch_queue_t _sampleQueue;
}

/// 初始化指定显示器的物理分辨率、帧率与像素格式，并获取初始可共享内容快照。
- (instancetype)initWithDisplay:(CGDirectDisplayID)displayID
                      frameRate:(int32_t)frameRate
                    pixelFormat:(OSType)pixelFormat {
  self = [super init];
  if (!self) {
    return nil;
  }

  self.displayID = displayID;
  self.frameRate = frameRate > 0 ? frameRate : 60;
  self.pixelFormat = pixelFormat != 0 ? pixelFormat : kCVPixelFormatType_32BGRA;
  self.latestSampleBuffer = NULL;
  self.stopping = NO;
  self.streamFailed = NO;

  CGDisplayModeRef mode = CGDisplayCopyDisplayMode(displayID);
  CGRect bounds = CGDisplayBounds(displayID);
  uint32_t logicalW = (uint32_t)MAX(1.0, llround(bounds.size.width));
  uint32_t logicalH = (uint32_t)MAX(1.0, llround(bounds.size.height));
  uint32_t pixelW = 0;
  uint32_t pixelH = 0;
  if (mode) {
    pixelW = (uint32_t)CGDisplayModeGetPixelWidth(mode);
    pixelH = (uint32_t)CGDisplayModeGetPixelHeight(mode);
    CFRelease(mode);
  } else {
    pixelW = (uint32_t)CGDisplayPixelsWide(displayID);
    pixelH = (uint32_t)CGDisplayPixelsHigh(displayID);
  }
  if (pixelW == 0 || pixelH == 0) {
    pixelW = logicalW;
    pixelH = logicalH;
  }
  nndesk_align_pixel_dimensions(logicalW, logicalH, &pixelW, &pixelH);
  self.pixelWidth = pixelW;
  self.pixelHeight = pixelH;

  _frameSignal = dispatch_semaphore_create(0);
  dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(
      DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
  _sampleQueue = dispatch_queue_create("com.nndesk.sck.sample", attr);

  NSInteger initialContentErr = 0;
  SCShareableContent *content = nndesk_copy_shareable_content(&initialContentErr);
  if (content) {
    self.shareableContent = content;
    NNDESK_RELEASE(content);
  }

  return self;
}

- (void)dealloc {
  [self stopCapture];
#if !__has_feature(objc_arc)
  if (_frameSignal) {
    dispatch_release(_frameSignal);
    _frameSignal = NULL;
  }
  if (_sampleQueue) {
    dispatch_release(_sampleQueue);
    _sampleQueue = NULL;
  }
  self.shareableContent = nil;
  self.contentFilter = nil;
  self.streamConfiguration = nil;
  self.stream = nil;
  [super dealloc];
#endif
}

- (SCDisplay *)findDisplayWithID:(CGDirectDisplayID)displayID {
  for (SCDisplay *display in self.shareableContent.displays) {
    if (display.displayID == displayID) {
      return display;
    }
  }
  return nil;
}

/// 查找目标显示器；休眠唤醒瞬间 WindowServer 尚未刷新时最多执行 3 次退避重试（0.3s/0.6s/1.0s）；
/// 若系统明确返回 `SCStreamErrorUserDeclined (-3801)` 立即终止重试并回报权限拒绝（`-2`），避免误报「未找到目标显示器」。
- (SCDisplay *)findDisplayWithIDRetrying:(CGDirectDisplayID)displayID
                               outStatus:(int32_t *)outStatus {
  if (outStatus) {
    *outStatus = -1;
  }
  SCDisplay *display = [self findDisplayWithID:displayID];
  if (display) {
    if (outStatus) {
      *outStatus = 0;
    }
    return display;
  }

  static const double kBackoffSeconds[NNDESK_WAKE_RETRY_MAX] = {0.3, 0.6, 1.0};
  for (int attempt = 0; attempt < NNDESK_WAKE_RETRY_MAX; attempt++) {
    if (attempt > 0) {
      [NSThread sleepForTimeInterval:kBackoffSeconds[attempt - 1]];
    }
    NSInteger fetchErr = 0;
    SCShareableContent *refreshed = nndesk_copy_shareable_content(&fetchErr);
    if (fetchErr == -3801) {
      if (outStatus) {
        *outStatus = -2;
      }
      return nil;
    }
    if (!refreshed) {
      if (fetchErr == -3 && outStatus) {
        *outStatus = -3;
      }
      continue;
    }
    self.shareableContent = refreshed;
    NNDESK_RELEASE(refreshed);

    display = [self findDisplayWithID:displayID];
    if (display) {
      if (outStatus) {
        *outStatus = 0;
      }
      return display;
    }
  }
  return nil;
}

- (void)clearLatestSampleBufferLocked {
  if (self.latestSampleBuffer != NULL) {
    CFRelease(self.latestSampleBuffer);
    self.latestSampleBuffer = NULL;
  }
}

/// 单槽最新帧覆写：立即释放未被消费的旧帧，保持在途 Surface 数量远小于 `queueDepth = 8`。
- (void)storeSampleBuffer:(CMSampleBufferRef)sampleBuffer {
  @synchronized(self) {
    if (self.stopping) {
      return;
    }
    BOOL shouldSignal = (self.latestSampleBuffer == NULL);
    [self clearLatestSampleBufferLocked];
    self.latestSampleBuffer = (CMSampleBufferRef)CFRetain(sampleBuffer);
    if (shouldSignal && _frameSignal) {
      dispatch_semaphore_signal(_frameSignal);
    }
  }
}

/// 按逻辑点方向对齐物理像素宽高：处理 90°/270° 竖屏旋转时部分 macOS 版本 `CGDisplayMode` 返回未旋转面板尺寸的问题。
static void nndesk_align_pixel_dimensions(uint32_t logical_w,
                                          uint32_t logical_h,
                                          uint32_t *pixel_w,
                                          uint32_t *pixel_h) {
  if (!pixel_w || !pixel_h || logical_w == 0 || logical_h == 0 || *pixel_w == 0 || *pixel_h == 0) {
    return;
  }
  if (logical_w == logical_h || *pixel_w == *pixel_h) {
    return;
  }
  BOOL logical_portrait = logical_h > logical_w;
  BOOL pixel_portrait = (*pixel_h) > (*pixel_w);
  if (logical_portrait != pixel_portrait) {
    uint32_t tmp = *pixel_w;
    *pixel_w = *pixel_h;
    *pixel_h = tmp;
  }
}

/// 依据当前过滤器和配置启动 `SCStream`，同步等待启动回调完成。
/// 返回值：0=成功，-2=权限拒绝，-3=启动超时，-4=其他启动失败。
- (SCStream *)startConfiguredStreamWithStatus:(int32_t *)outStatus {
  if (outStatus) {
    *outStatus = -4;
  }
  SCStream *stream = [[SCStream alloc] initWithFilter:self.contentFilter
                                        configuration:self.streamConfiguration
                                             delegate:self];
  if (!stream) {
    return nil;
  }
  NSError *outputError = nil;
  BOOL added = [stream addStreamOutput:self
                                  type:SCStreamOutputTypeScreen
                    sampleHandlerQueue:_sampleQueue
                                 error:&outputError];
  if (!added || outputError) {
    NNDESK_RELEASE(stream);
    return nil;
  }

  __block NSError *startError = nil;
  dispatch_semaphore_t started = dispatch_semaphore_create(0);
  [stream startCaptureWithCompletionHandler:^(NSError *completionError) {
    if (completionError) {
      startError = NNDESK_RETAIN(completionError);
    }
    dispatch_semaphore_signal(started);
  }];
  long waitResult =
      dispatch_semaphore_wait(started, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC)));
#if !__has_feature(objc_arc)
  dispatch_release(started);
#endif

  if (waitResult != 0) {
    // 5 秒内未完成回调（如系统弹出权限框阻塞或 WindowServer 忙）：禁止误判成功，尝试异步停止并回报超时。
    [stream stopCaptureWithCompletionHandler:^(NSError *stopErr) {
      (void)stopErr;
    }];
    NNDESK_RELEASE(stream);
    if (outStatus) {
      *outStatus = -3;
    }
    return nil;
  }

  if (startError) {
    // SCStreamErrorUserDeclined (-3801) 明确映射为权限拒绝，其余错误归类为常规采集启动失败。
    NSInteger errCode = startError.code;
    if (outStatus) {
      *outStatus = (errCode == -3801) ? -2 : -4;
    }
    NNDESK_RELEASE(startError);
    NNDESK_RELEASE(stream);
    return nil;
  }
  if (outStatus) {
    *outStatus = 0;
  }
  return stream;
}

/// 配置防拍频帧间隔、最大 `queueDepth = 8` 与物理分辨率后启动采集，10-bit 失败自动降级 8-bit。
- (int32_t)startCapture {
  @synchronized(self) {
    [self clearLatestSampleBufferLocked];
    self.stopping = NO;
    self.streamFailed = NO;
  }

  int32_t findStatus = -1;
  SCDisplay *display = [self findDisplayWithIDRetrying:self.displayID outStatus:&findStatus];
  if (!display) {
    return findStatus != 0 ? findStatus : -1;
  }

  SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
  SCStreamConfiguration *config = [[SCStreamConfiguration alloc] init];
  config.width = (size_t)self.pixelWidth;
  config.height = (size_t)self.pixelHeight;
  config.pixelFormat = self.pixelFormat;
  config.showsCursor = YES;
  if (@available(macOS 14.0, *)) {
    config.captureResolution = SCCaptureResolutionBest;
    config.preservesAspectRatio = YES;
  }
  // 0.9 / fps 避免与 WindowServer 刷新时钟拍频吞帧。
  int32_t fps = self.frameRate > 0 ? self.frameRate : 60;
  config.minimumFrameInterval = CMTimeMake(9, fps * 10);
  config.queueDepth = 8;

  @synchronized(self) {
    self.contentFilter = filter;
    self.streamConfiguration = config;
  }
  NNDESK_RELEASE(filter);
  NNDESK_RELEASE(config);

  int32_t startStatus = -4;
  SCStream *stream = [self startConfiguredStreamWithStatus:&startStatus];
  if (!stream && self.pixelFormat == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange) {
    @synchronized(self) {
      self.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
      self.streamConfiguration.pixelFormat = self.pixelFormat;
    }
    stream = [self startConfiguredStreamWithStatus:&startStatus];
  }
  if (!stream) {
    return startStatus != 0 ? startStatus : -4;
  }

  @synchronized(self) {
    self.stream = stream;
  }
  NNDESK_RELEASE(stream);
  return 0;
}

/// 阻塞等待并在超时内原子取走最新捕获的 `CMSampleBuffer`（调用方负责 `CFRelease`）。
- (int32_t)copyLatestFrameWithTimeoutMs:(uint32_t)timeoutMs
                              outResult:(NNDeskSckFrameResult *)outResult {
  CMSampleBufferRef sample = NULL;
  BOOL failed = NO;
  BOOL stopping = NO;

  @synchronized(self) {
    sample = self.latestSampleBuffer;
    self.latestSampleBuffer = NULL;
    failed = self.streamFailed;
    stopping = self.stopping;
  }

  if (sample == NULL && !failed && !stopping && timeoutMs > 0 && _frameSignal) {
    dispatch_time_t deadline =
        dispatch_time(DISPATCH_TIME_NOW, (int64_t)timeoutMs * (int64_t)NSEC_PER_MSEC);
    dispatch_semaphore_wait(_frameSignal, deadline);

    @synchronized(self) {
      sample = self.latestSampleBuffer;
      self.latestSampleBuffer = NULL;
      failed = self.streamFailed;
      stopping = self.stopping;
    }
  }

  if (sample != NULL) {
    CVImageBufferRef image = CMSampleBufferGetImageBuffer(sample);
    if (!image) {
      CFRelease(sample);
      return 0;
    }
    outResult->sample_buffer = (void *)sample;
    outResult->width = (uint32_t)CVPixelBufferGetWidth(image);
    outResult->height = (uint32_t)CVPixelBufferGetHeight(image);
    outResult->pixel_format = CVPixelBufferGetPixelFormatType(image);
    outResult->capture_timestamp_us =
        (uint64_t)((CFAbsoluteTimeGetCurrent() + kCFAbsoluteTimeIntervalSince1970) * 1000000.0);
    return 1;
  }

  if (failed) {
    return -1;
  }
  if (stopping) {
    return -2;
  }
  return 0;
}

- (void)stopCapture {
  SCStream *stream = nil;
  @synchronized(self) {
    self.stopping = YES;
    stream = NNDESK_RETAIN(self.stream);
    self.stream = nil;
    self.contentFilter = nil;
    self.streamConfiguration = nil;
    [self clearLatestSampleBufferLocked];
    if (_frameSignal) {
      dispatch_semaphore_signal(_frameSignal);
    }
  }

  if (stream) {
    dispatch_semaphore_t stopped = dispatch_semaphore_create(0);
    [stream stopCaptureWithCompletionHandler:^(NSError *stopError) {
      (void)stopError;
      dispatch_semaphore_signal(stopped);
    }];
    dispatch_semaphore_wait(stopped, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC)));
#if !__has_feature(objc_arc)
    dispatch_release(stopped);
#endif
    NNDESK_RELEASE(stream);
  }
}

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
  (void)stream;
  if (type != SCStreamOutputTypeScreen) {
    return;
  }
  if (!nndesk_is_usable_image_sample_buffer(sampleBuffer)) {
    return;
  }
  [self storeSampleBuffer:sampleBuffer];
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
  (void)stream;
  (void)error;
  @synchronized(self) {
    if (self.stopping) {
      return;
    }
    self.streamFailed = YES;
    if (_frameSignal) {
      dispatch_semaphore_signal(_frameSignal);
    }
  }
}

@end

// MARK: - C ABI 导出符号

bool nndesk_sck_is_available(void) {
  if (@available(macOS 12.3, *)) {
    return true;
  }
  return false;
}

uint32_t nndesk_sck_enumerate_displays(NNDeskMacDisplayInfo *out_displays, uint32_t max_count) {
  if (!out_displays || max_count == 0) {
    return 0;
  }
  uint32_t result_count = 0;
  NNDESK_AUTORELEASE_POOL_BEGIN
  CGDirectDisplayID ids[NNDESK_MAX_DISPLAYS];
  uint32_t count = 0;
  uint32_t limit = max_count < NNDESK_MAX_DISPLAYS ? max_count : NNDESK_MAX_DISPLAYS;
  if (CGGetActiveDisplayList(limit, ids, &count) == kCGErrorSuccess) {
    for (uint32_t i = 0; i < count; i++) {
      CGDirectDisplayID did = ids[i];
      NNDeskMacDisplayInfo *info = &out_displays[i];
      memset(info, 0, sizeof(*info));

      CGRect bounds = CGDisplayBounds(did);
      info->cg_display_id = did;
      info->logical_x = (int32_t)llround(bounds.origin.x);
      info->logical_y = (int32_t)llround(bounds.origin.y);
      info->logical_width = (uint32_t)MAX(1.0, llround(bounds.size.width));
      info->logical_height = (uint32_t)MAX(1.0, llround(bounds.size.height));
      info->is_primary = CGDisplayIsMain(did) ? 1 : 0;
      info->is_virtual = 0;

      CGDisplayModeRef mode = CGDisplayCopyDisplayMode(did);
      if (mode) {
        info->pixel_width = (uint32_t)CGDisplayModeGetPixelWidth(mode);
        info->pixel_height = (uint32_t)CGDisplayModeGetPixelHeight(mode);
        double hz = CGDisplayModeGetRefreshRate(mode);
        info->refresh_hz = hz > 1.0 ? (uint16_t)llround(hz) : 60;
        CFRelease(mode);
      } else {
        info->pixel_width = (uint32_t)CGDisplayPixelsWide(did);
        info->pixel_height = (uint32_t)CGDisplayPixelsHigh(did);
        info->refresh_hz = 60;
      }
      if (info->pixel_width == 0) {
        info->pixel_width = info->logical_width;
      }
      if (info->pixel_height == 0) {
        info->pixel_height = info->logical_height;
      }
      nndesk_align_pixel_dimensions(
          info->logical_width, info->logical_height, &info->pixel_width, &info->pixel_height);

      double scale = (double)info->pixel_width * 100.0 / (double)MAX(info->logical_width, 1u);
      uint16_t scale_pct = (uint16_t)MAX(100.0, llround(scale));
      info->scale_percent = scale_pct;

      NSString *localized = nndesk_display_friendly_name(did, i);
      const char *utf8 = localized.UTF8String;
      if (utf8) {
        strncpy(info->name, utf8, NNDESK_DISPLAY_NAME_CAP - 1);
        info->name[NNDESK_DISPLAY_NAME_CAP - 1] = '\0';
      }
    }
    result_count = count;
  }
  NNDESK_AUTORELEASE_POOL_END
  return result_count;
}

void *nndesk_sck_create(uint32_t cg_display_id, int32_t fps, uint32_t pixel_format_fourcc) {
  void *handle = NULL;
  if (@available(macOS 12.3, *)) {
    NNDESK_AUTORELEASE_POOL_BEGIN
    NNDeskSckCapturer *capturer = [[NNDeskSckCapturer alloc] initWithDisplay:cg_display_id
                                                                   frameRate:fps
                                                                 pixelFormat:pixel_format_fourcc];
    if (capturer) {
      handle = NNDESK_BRIDGE_RETAINED(capturer);
      NNDESK_RELEASE(capturer);
    }
    NNDESK_AUTORELEASE_POOL_END
  }
  return handle;
}

int32_t nndesk_sck_start(void *handle) {
  if (!handle) {
    return -1;
  }
  int32_t rc = -1;
  if (@available(macOS 12.3, *)) {
    NNDESK_AUTORELEASE_POOL_BEGIN
    NNDeskSckCapturer *capturer = NNDESK_BRIDGE(NNDeskSckCapturer *, handle);
    rc = [capturer startCapture];
    NNDESK_AUTORELEASE_POOL_END
  }
  return rc;
}

int32_t nndesk_sck_copy_latest_frame(void *handle,
                                     uint32_t timeout_ms,
                                     NNDeskSckFrameResult *out_result) {
  if (!handle || !out_result) {
    return -2;
  }
  int32_t rc = -2;
  if (@available(macOS 12.3, *)) {
    NNDESK_AUTORELEASE_POOL_BEGIN
    NNDeskSckCapturer *capturer = NNDESK_BRIDGE(NNDeskSckCapturer *, handle);
    rc = [capturer copyLatestFrameWithTimeoutMs:timeout_ms outResult:out_result];
    NNDESK_AUTORELEASE_POOL_END
  }
  return rc;
}

void nndesk_sck_release_sample_buffer(void *sample_buffer) {
  if (sample_buffer) {
    CFRelease((CMSampleBufferRef)sample_buffer);
  }
}

void nndesk_sck_destroy(void *handle) {
  if (!handle) {
    return;
  }
  if (@available(macOS 12.3, *)) {
    NNDESK_AUTORELEASE_POOL_BEGIN
    NNDeskSckCapturer *capturer = NNDESK_BRIDGE_TRANSFER(NNDeskSckCapturer *, handle);
    [capturer stopCapture];
    NNDESK_RELEASE(capturer);
    NNDESK_AUTORELEASE_POOL_END
  }
}
