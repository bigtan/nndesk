/**
 * @file crates/media/src/capture/mac_sck_bridge.m
 * @brief macOS ScreenCaptureKit（SCStream）零拷贝采集流控制器、源尺寸自动热更新与防窥代数排除实现。
 *
 * @author kongweiguang
 */

#import "mac_sck_bridge_common.h"

#import <CoreVideo/CoreVideo.h>

#include <string.h>

API_AVAILABLE(macos(12.3))
@interface NNDeskSckCapturer : NSObject <SCStreamDelegate, SCStreamOutput, NNDeskSckFilterTarget>
@property(nonatomic, assign) CGDirectDisplayID displayID;
@property(nonatomic, assign) uint64_t activeFilterEpoch;
@end

API_AVAILABLE(macos(12.3))
@implementation NNDeskSckCapturer {
  int32_t _frameRate;
  OSType _pixelFormat;
  uint32_t _sourceWidth, _sourceHeight, _targetWidth, _targetHeight, _geometryPollCounter;
  uint16_t _displayHz;
  BOOL _reconfigInFlight, _stopping, _streamFailed;
  NSArray<NSNumber *> *_excludedWindows;
  SCShareableContent *_shareableContent;
  SCContentFilter *_contentFilter;
  SCStreamConfiguration *_streamConfig;
  SCStream *_stream;
  CMSampleBufferRef _latestSampleBuffer;
  uint64_t _latestSampleEpoch;
  dispatch_semaphore_t _frameSignal;
  dispatch_queue_t _sampleQueue, _configQueue;
}

/// 初始化采集器，自动继承当前全局排除窗口列表以确保新建/恢复流零泄密。
- (instancetype)initWithDisplay:(CGDirectDisplayID)displayID
                    targetWidth:(uint32_t)targetWidth
                   targetHeight:(uint32_t)targetHeight
                      frameRate:(int32_t)frameRate
                    pixelFormat:(OSType)pixelFormat {
  self = [super init];
  if (!self) return nil;

  _displayID = displayID;
  _frameRate = frameRate > 0 ? frameRate : 60;
  _pixelFormat = pixelFormat != 0 ? pixelFormat : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
  _targetWidth = (targetWidth & ~1u);
  _targetHeight = (targetHeight & ~1u);
  nndesk_query_display_metrics(displayID, NULL, &_sourceWidth, &_sourceHeight, &_displayHz);

  uint64_t inheritedEpoch = 0;
  _excludedWindows = nndesk_register_capturer_and_copy_excluded(self, &inheritedEpoch);
  _activeFilterEpoch = inheritedEpoch;

  _frameSignal = dispatch_semaphore_create(0);
  _sampleQueue = dispatch_queue_create(
      "com.nndesk.sck.sample",
      dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
  _configQueue = dispatch_queue_create(
      "com.nndesk.sck.config",
      dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0));

  NSInteger err = 0;
  _shareableContent = nndesk_copy_shareable_content(&err);
  return self;
}

/// 析构时同步停止采集流并释放底层引用计数缓冲。
- (void)dealloc {
  [self stopCapture];
}

/// 在已持有 `@synchronized(self)` 的前提下释放单槽缓存的最新 `CMSampleBufferRef`。
- (void)clearLatestSampleLocked {
  if (_latestSampleBuffer != NULL) {
    CFRelease(_latestSampleBuffer);
    _latestSampleBuffer = NULL;
  }
}

/// 带唤醒 3 次退避重试查找目标 `SCDisplay`；命中 `-3801` 权限拒绝立即返回 `-2`。
- (SCDisplay *)findDisplayRetryingWithStatus:(int32_t *)outStatus {
  if (outStatus) *outStatus = -1;
  for (int attempt = 0; attempt <= NNDESK_WAKE_RETRY_MAX; attempt++) {
    if (attempt > 0) {
      static const double kBackoff[NNDESK_WAKE_RETRY_MAX] = {0.3, 0.6, 1.0};
      [NSThread sleepForTimeInterval:kBackoff[attempt - 1]];
      NSInteger fetchErr = 0;
      SCShareableContent *fresh = nndesk_copy_shareable_content(&fetchErr);
      if (fetchErr == -3801) {
        if (outStatus) *outStatus = -2;
        return nil;
      }
      if (!fresh) {
        if (fetchErr == -3 && outStatus) *outStatus = -3;
        continue;
      }
      _shareableContent = fresh;
    }
    for (SCDisplay *disp in _shareableContent.displays) {
      if (disp.displayID == _displayID) {
        if (outStatus) *outStatus = 0;
        return disp;
      }
    }
  }
  return nil;
}

/// 按当前像素格式、分辨率与帧率生成 `SCStreamConfiguration`。
- (SCStreamConfiguration *)makeStreamConfigWithFormat:(OSType)fmt {
  SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
  cfg.width = (size_t)((_targetWidth >= 2) ? _targetWidth : _sourceWidth);
  cfg.height = (size_t)((_targetHeight >= 2) ? _targetHeight : _sourceHeight);
  cfg.pixelFormat = fmt;
  if (fmt != kCVPixelFormatType_32BGRA) {
    cfg.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
  }
  cfg.colorSpaceName = kCGColorSpaceSRGB;
  cfg.showsCursor = YES;
  if (@available(macOS 14.0, *)) {
    cfg.captureResolution = SCCaptureResolutionBest;
    cfg.preservesAspectRatio = YES;
  }
  cfg.minimumFrameInterval = nndesk_compute_min_frame_interval(_frameRate, _displayHz);
  cfg.queueDepth = 8;
  return cfg;
}

/// 启动单个指定格式配置流，返回 `0=成功, -2=权限拒绝, -3=超时, -4=其他错误`。
- (SCStream *)launchStreamWithFilter:(SCContentFilter *)filter
                              config:(SCStreamConfiguration *)cfg
                           outStatus:(int32_t *)outStatus {
  if (outStatus) *outStatus = -4;
  SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:self];
  if (!stream) return nil;
  NSError *addErr = nil;
  if (![stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:_sampleQueue error:&addErr] || addErr) {
    return nil;
  }
  __block NSError *startErr = nil;
  dispatch_semaphore_t sem = dispatch_semaphore_create(0);
  [stream startCaptureWithCompletionHandler:^(NSError *err) { startErr = err; dispatch_semaphore_signal(sem); }];
  if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC))) != 0) {
    [stream stopCaptureWithCompletionHandler:^(NSError *e) { (void)e; }];
    if (outStatus) *outStatus = -3;
    return nil;
  }
  if (startErr) {
    if (outStatus) *outStatus = (startErr.code == -3801) ? -2 : -4;
    return nil;
  }
  if (outStatus) *outStatus = 0;
  return stream;
}

/// 启动采集流：支持 `420v` 原生采集及 `x420 -> 420v`、`444v -> 32BGRA` 硬件格式优雅回退。
- (int32_t)startCapture {
  @synchronized(self) {
    [self clearLatestSampleLocked];
    _stopping = NO;
    _streamFailed = NO;
  }
  nndesk_query_display_metrics(_displayID, NULL, &_sourceWidth, &_sourceHeight, &_displayHz);
  if (_excludedWindows.count > 0) {
    NSInteger err = 0;
    SCShareableContent *fresh = nndesk_copy_shareable_content(&err);
    if (fresh) _shareableContent = fresh;
  }
  int32_t findStatus = -1;
  SCDisplay *display = [self findDisplayRetryingWithStatus:&findStatus];
  if (!display) return findStatus != 0 ? findStatus : -1;

  SCContentFilter *filter = nndesk_build_content_filter_excluding(
      display, _shareableContent, _excludedWindows, NULL);
  SCStreamConfiguration *cfg = [self makeStreamConfigWithFormat:_pixelFormat];
  int32_t status = -4;
  SCStream *stream = [self launchStreamWithFilter:filter config:cfg outStatus:&status];
  if (!stream && status != -2) {
    OSType fallback = 0;
    if (_pixelFormat == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange) {
      fallback = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    } else if (_pixelFormat == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange) {
      fallback = kCVPixelFormatType_32BGRA;
    }
    if (fallback != 0) {
      _pixelFormat = fallback;
      cfg = [self makeStreamConfigWithFormat:fallback];
      stream = [self launchStreamWithFilter:filter config:cfg outStatus:&status];
    }
  }
  if (!stream) return status != 0 ? status : -4;

  @synchronized(self) {
    _contentFilter = filter;
    _streamConfig = cfg;
    _stream = stream;
  }
  return 0;
}

/// 动态热重配目标宽高（`0` 表示原生源物理宽高）与目标帧率。
- (int32_t)updateTargetWidth:(uint32_t)width height:(uint32_t)height frameRate:(int32_t)fps {
  SCStream *stream = nil;
  SCStreamConfiguration *cfg = nil;
  @synchronized(self) {
    _targetWidth = (width & ~1u);
    _targetHeight = (height & ~1u);
    if (fps > 0) _frameRate = fps;
    nndesk_query_display_metrics(_displayID, NULL, &_sourceWidth, &_sourceHeight, &_displayHz);
    stream = _stream;
    if (_stream) {
      cfg = [self makeStreamConfigWithFormat:_pixelFormat];
      _streamConfig = cfg;
    }
  }
  if (stream && cfg) {
    dispatch_async(_configQueue, ^{
      [stream updateConfiguration:cfg completionHandler:^(NSError *err) { (void)err; }];
    });
  }
  return 0;
}

/// 更新防窥排除窗口并在 `updateContentFilter:` 完成且清空旧帧后递增返回单调生效 `filter_epoch`。
- (uint64_t)applyExcludedWindowNumbers:(NSArray<NSNumber *> *)windowNumbers {
  NSArray<NSNumber *> *copied = [windowNumbers copy] ?: @[];
  uint64_t nextEpoch = nndesk_next_filter_epoch();
  SCStream *stream = nil;
  @synchronized(self) {
    _excludedWindows = copied;
    stream = _stream;
    if (!stream) {
      [self clearLatestSampleLocked];
      _activeFilterEpoch = nextEpoch;
      return nextEpoch;
    }
  }

  SCContentFilter *newFilter = nil;
  for (int attempt = 0; attempt < 10; attempt++) {
    NSInteger err = 0;
    SCShareableContent *content = nndesk_copy_shareable_content(&err);
    if (content) {
      _shareableContent = content;
      for (SCDisplay *d in content.displays) {
        if (d.displayID == _displayID) {
          NSUInteger matched = 0;
          newFilter = nndesk_build_content_filter_excluding(d, content, copied, &matched);
          if (matched >= copied.count || attempt == 9) attempt = 10;
          break;
        }
      }
    }
    if (attempt < 9) [NSThread sleepForTimeInterval:0.04];
  }
  if (!newFilter) return 0;

  __block BOOL updateOk = NO;
  dispatch_semaphore_t sem = dispatch_semaphore_create(0);
  [stream updateContentFilter:newFilter completionHandler:^(NSError *err) {
    updateOk = (err == nil);
    dispatch_semaphore_signal(sem);
  }];
  long waited = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC)));
  if (waited != 0 || !updateOk) return 0;

  @synchronized(self) {
    _contentFilter = newFilter;
    [self clearLatestSampleLocked];
    _activeFilterEpoch = nextEpoch;
  }
  return nextEpoch;
}

/// 原子取出最新 `CVPixelBufferRef`（`+1` `CFRetain` 移交调用方，立即释放外层 `CMSampleBuffer`）。
- (int32_t)copyLatestFrameWithTimeoutMs:(uint32_t)timeoutMs
                              outResult:(NNDeskSckFrameResult *)outResult {
  CMSampleBufferRef sample = NULL;
  uint64_t sampleEpoch = 0;
  BOOL failed = NO, stopping = NO;
  @synchronized(self) {
    sample = _latestSampleBuffer;
    _latestSampleBuffer = NULL;
    sampleEpoch = _latestSampleEpoch;
    failed = _streamFailed;
    stopping = _stopping;
  }
  if (sample == NULL && !failed && !stopping && timeoutMs > 0 && _frameSignal) {
    dispatch_semaphore_wait(
        _frameSignal, dispatch_time(DISPATCH_TIME_NOW, (int64_t)timeoutMs * (int64_t)NSEC_PER_MSEC));
    @synchronized(self) {
      sample = _latestSampleBuffer;
      _latestSampleBuffer = NULL;
      sampleEpoch = _latestSampleEpoch;
      failed = _streamFailed;
      stopping = _stopping;
    }
  }
  if (sample != NULL) {
    CVImageBufferRef image = CMSampleBufferGetImageBuffer(sample);
    if (!image) {
      CFRelease(sample);
      return 0;
    }
    CFRetain(image);
    CFRelease(sample);

    memset(outResult, 0, sizeof(*outResult));
    outResult->pixel_buffer = (void *)image;
    outResult->width = (uint32_t)CVPixelBufferGetWidth(image);
    outResult->height = (uint32_t)CVPixelBufferGetHeight(image);
    outResult->pixel_format = (uint32_t)CVPixelBufferGetPixelFormatType(image);
    outResult->filter_epoch = sampleEpoch;
    outResult->capture_timestamp_us =
        (uint64_t)((CFAbsoluteTimeGetCurrent() + kCFAbsoluteTimeIntervalSince1970) * 1000000.0);
    nndesk_fill_frame_cursor_metrics(_displayID, outResult);
    return 1;
  }
  return failed ? -1 : (stopping ? -2 : 0);
}

/// 同步停止 `SCStream` 采集并清空单槽残余帧缓冲，唤醒任何等待中的拉帧调用。
- (void)stopCapture {
  SCStream *stream = nil;
  @synchronized(self) {
    _stopping = YES;
    stream = _stream;
    _stream = nil;
    _contentFilter = nil;
    _streamConfig = nil;
    [self clearLatestSampleLocked];
    if (_frameSignal) dispatch_semaphore_signal(_frameSignal);
  }
  if (stream) {
    dispatch_semaphore_t stopped = dispatch_semaphore_create(0);
    [stream stopCaptureWithCompletionHandler:^(NSError *err) {
      (void)err;
      dispatch_semaphore_signal(stopped);
    }];
    dispatch_semaphore_wait(stopped, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC)));
  }
}

/// SCK 样本输出回调：单槽覆写立即释放旧帧，并在源物理尺寸或刷新率变化时自动触发 `updateConfiguration:`。
- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
  (void)stream;
  if (type != SCStreamOutputTypeScreen || !sampleBuffer || !CMSampleBufferIsValid(sampleBuffer) ||
      CMSampleBufferGetImageBuffer(sampleBuffer) == NULL) {
    return;
  }
  BOOL checkGeometry = NO;
  @synchronized(self) {
    if (_stopping) return;
    BOOL shouldSignal = (_latestSampleBuffer == NULL);
    [self clearLatestSampleLocked];
    _latestSampleBuffer = (CMSampleBufferRef)CFRetain(sampleBuffer);
    _latestSampleEpoch = _activeFilterEpoch;
    _geometryPollCounter += 1;
    if ((_geometryPollCounter & 31u) == 0 && !_reconfigInFlight) checkGeometry = YES;
    if (shouldSignal && _frameSignal) dispatch_semaphore_signal(_frameSignal);
  }
  if (!checkGeometry) return;

  uint32_t curW = 0, curH = 0;
  uint16_t curHz = 60;
  nndesk_query_display_metrics(_displayID, NULL, &curW, &curH, &curHz);
  SCStream *activeStream = nil;
  SCStreamConfiguration *cfg = nil;
  @synchronized(self) {
    if (!_stopping && _stream &&
        (curW != _sourceWidth || curH != _sourceHeight || curHz != _displayHz)) {
      _sourceWidth = curW;
      _sourceHeight = curH;
      _displayHz = curHz;
      cfg = [self makeStreamConfigWithFormat:_pixelFormat];
      _streamConfig = cfg;
      _reconfigInFlight = YES;
      activeStream = _stream;
    }
  }
  if (activeStream && cfg) {
    __weak NNDeskSckCapturer *weakSelf = self;
    dispatch_async(_configQueue, ^{
      [activeStream updateConfiguration:cfg
                      completionHandler:^(NSError *err) {
                        (void)err;
                        NNDeskSckCapturer *strong = weakSelf;
                        if (strong) {
                          @synchronized(strong) { strong->_reconfigInFlight = NO; }
                        }
                      }];
    });
  }
}

/// `SCStream` 异常终止委托回调：标记流失效并立即唤醒拉帧信号量触发上层退避恢复。
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
  (void)stream;
  (void)error;
  @synchronized(self) {
    if (_stopping) return;
    _streamFailed = YES;
    if (_frameSignal) dispatch_semaphore_signal(_frameSignal);
  }
}

@end

/// 创建指定显示器、分辨率、帧率与像素格式的 `NNDeskSckCapturer` 桥接句柄。
void *nndesk_sck_create(uint32_t cg_id, uint32_t tw, uint32_t th, int32_t fps, uint32_t fourcc) {
  if (@available(macOS 12.3, *)) {
    @autoreleasepool {
      NNDeskSckCapturer *c = [[NNDeskSckCapturer alloc] initWithDisplay:cg_id
                                                            targetWidth:tw
                                                           targetHeight:th
                                                              frameRate:fps
                                                            pixelFormat:fourcc];
      return c ? (__bridge_retained void *)c : NULL;
    }
  }
  return NULL;
}

/// 启动 `NNDeskSckCapturer` 屏幕采集流（返回 `0` 成功，`-2` 为 TCC 权限被拒绝）。
int32_t nndesk_sck_start(void *h) {
  if (!h) return -1;
  if (@available(macOS 12.3, *)) {
    @autoreleasepool { return [(__bridge NNDeskSckCapturer *)h startCapture]; }
  }
  return -1;
}

/// 热更新活跃采集流的目标分辨率与帧率（异步投递全新 `SCStreamConfiguration` 零可变竞争）。
int32_t nndesk_sck_update_config(void *h, uint32_t w, uint32_t ht, int32_t fps) {
  if (!h) return -1;
  if (@available(macOS 12.3, *)) {
    @autoreleasepool { return [(__bridge NNDeskSckCapturer *)h updateTargetWidth:w height:ht frameRate:fps]; }
  }
  return -1;
}

/// 更新指定采集流实例需排除的防窥窗 `CGWindowID` 数组，返回已生效的单调 `filter_epoch`。
uint64_t nndesk_sck_set_excluded_windows(void *h, const uint32_t *ids, uint32_t count) {
  if (!h) return 0;
  if (@available(macOS 12.3, *)) {
    @autoreleasepool {
      NSMutableArray<NSNumber *> *nums = [NSMutableArray arrayWithCapacity:count];
      if (ids) { for (uint32_t i = 0; i < count; i++) [nums addObject:@(ids[i])]; }
      return [(__bridge NNDeskSckCapturer *)h applyExcludedWindowNumbers:nums];
    }
  }
  return 0;
}

/// 查询指定采集流（或传空查询全局）当前已确认生效的防窥排除窗口代数 `filter_epoch`。
uint64_t nndesk_sck_get_active_filter_epoch(void *h) {
  if (@available(macOS 12.3, *)) {
    return h ? ((__bridge NNDeskSckCapturer *)h).activeFilterEpoch : nndesk_global_active_filter_epoch();
  }
  return 0;
}

/// 非阻塞或带超时拉取最新一帧零拷贝 `+1 CFRetain` `CVPixelBufferRef` 及光标元数据。
int32_t nndesk_sck_copy_latest_frame(void *h, uint32_t timeout_ms, NNDeskSckFrameResult *out_res) {
  if (!h || !out_res) return -2;
  if (@available(macOS 12.3, *)) {
    @autoreleasepool { return [(__bridge NNDeskSckCapturer *)h copyLatestFrameWithTimeoutMs:timeout_ms outResult:out_res]; }
  }
  return -2;
}

/// 停止并销毁 `NNDeskSckCapturer` 桥接句柄，归还所有 CoreFoundation / ScreenCaptureKit 资源。
void nndesk_sck_destroy(void *h) {
  if (!h) return;
  if (@available(macOS 12.3, *)) {
    @autoreleasepool { [((__bridge_transfer NNDeskSckCapturer *)h) stopCapture]; }
  }
}
