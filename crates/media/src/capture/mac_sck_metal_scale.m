/**
 * @file crates/media/src/capture/mac_sck_metal_scale.m
 * @brief macOS Metal 双平面面积平均（Area-Average）GPU 零拷贝缩小器。
 *
 * 设计原因与约束：
 * - ScreenCaptureKit 内置缩放采用单次双线性滤波，在 Retina HiDPI 桌面向窗口分辨率缩小时会导致代码小字发虚与混叠锯齿；
 * - 本模块通过 `CVMetalTextureCache` 将全尺寸 `420v`/`420f` `IOSurface` 的 Y（`R8Unorm`）与 UV（`RG8Unorm`）双平面
 *   零拷贝映射为 Metal 纹理，在 Compute Shader 中对目标纹素覆盖区执行 `n x n` 双线性网格面积平均（`n = clamp(ceil(ratio/2), 1, 4)`），
 *   输出到带 `IOSurface` 支撑的复用 `CVPixelBufferPool`，并通过 `CVBufferPropagateAttachments` 完整保留 BT.709 色彩附件，
 *   直通送入 VideoToolbox 硬件编码器全程零 CPU 像素接触。
 *
 * @author kongweiguang
 */

#import <CoreFoundation/CoreFoundation.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>

#include <stdint.h>

static NSString *const kNNDeskAreaDownsampleShaderSource =
    @"#include <metal_stdlib>\n"
     "using namespace metal;\n"
     "kernel void nndesk_area_downsample(\n"
     "    texture2d<float, access::sample> src [[texture(0)]],\n"
     "    texture2d<float, access::write> dst [[texture(1)]],\n"
     "    constant int &grid_taps [[buffer(0)]],\n"
     "    uint2 gid [[thread_position_in_grid]]) {\n"
     "  if (gid.x >= dst.get_width() || gid.y >= dst.get_height()) {\n"
     "    return;\n"
     "  }\n"
     "  constexpr sampler linear_clamp(coord::normalized, filter::linear, address::clamp_to_edge);\n"
     "  float2 inv_dst = 1.0f / float2(dst.get_width(), dst.get_height());\n"
     "  float2 origin = float2(gid) * inv_dst;\n"
     "  float step = 1.0f / float(grid_taps);\n"
     "  float4 acc = float4(0.0f);\n"
     "  for (int j = 0; j < grid_taps; ++j) {\n"
     "    for (int i = 0; i < grid_taps; ++i) {\n"
     "      float2 uv = origin + (float2(float(i), float(j)) + 0.5f) * step * inv_dst;\n"
     "      acc += src.sample(linear_clamp, uv);\n"
     "    }\n"
     "  }\n"
     "  dst.write(acc / float(grid_taps * grid_taps), gid);\n"
     "}\n";

@interface NNDeskMetalAreaDownscaler : NSObject
- (instancetype)init;
- (CVPixelBufferRef)createScaled420vFrom:(CVPixelBufferRef)srcBuffer
                                   width:(uint32_t)dstWidth
                                  height:(uint32_t)dstHeight
                                gridTaps:(int32_t)gridTaps;
@end

@implementation NNDeskMetalAreaDownscaler {
  NSLock *_lock;
  id<MTLDevice> _device;
  id<MTLCommandQueue> _commandQueue;
  id<MTLComputePipelineState> _pipeline;
  CVMetalTextureCacheRef _textureCache;
  CVPixelBufferPoolRef _pixelPool;
  uint32_t _poolWidth;
  uint32_t _poolHeight;
  OSType _poolFormat;
  uint32_t _flushTick;
}

/// 初始化系统默认 Metal 设备、命令队列、面积平均 Compute Pipeline 与 `CVMetalTextureCache`。
- (instancetype)init {
  self = [super init];
  if (!self) {
    return nil;
  }
  _lock = [[NSLock alloc] init];
  _device = MTLCreateSystemDefaultDevice();
  if (!_device) {
    return nil;
  }
  _commandQueue = [_device newCommandQueue];
  if (!_commandQueue) {
    return nil;
  }

  NSError *compileError = nil;
  id<MTLLibrary> library = [_device newLibraryWithSource:kNNDeskAreaDownsampleShaderSource
                                                 options:nil
                                                   error:&compileError];
  if (!library || compileError) {
    return nil;
  }
  id<MTLFunction> kernelFn = [library newFunctionWithName:@"nndesk_area_downsample"];
  if (!kernelFn) {
    return nil;
  }
  NSError *pipelineError = nil;
  _pipeline = [_device newComputePipelineStateWithFunction:kernelFn error:&pipelineError];
  if (!_pipeline || pipelineError) {
    return nil;
  }

  CVReturn cacheStatus =
      CVMetalTextureCacheCreate(kCFAllocatorDefault, NULL, _device, NULL, &_textureCache);
  if (cacheStatus != kCVReturnSuccess || _textureCache == NULL) {
    return nil;
  }
  return self;
}

/// 析构时配对释放复用 `CVPixelBufferPool` 与 `CVMetalTextureCache`。
- (void)dealloc {
  if (_pixelPool != NULL) {
    CVPixelBufferPoolRelease(_pixelPool);
    _pixelPool = NULL;
  }
  if (_textureCache != NULL) {
    CFRelease(_textureCache);
    _textureCache = NULL;
  }
}

/// 按目标宽高与像素格式（`420v` / `420f`）延迟创建或热重建带 `IOSurface` 与 Metal 兼容标志的 `CVPixelBufferPool`。
- (BOOL)ensurePixelPoolLockedForWidth:(uint32_t)width
                               height:(uint32_t)height
                          pixelFormat:(OSType)pixelFormat {
  if (_pixelPool != NULL && _poolWidth == width && _poolHeight == height &&
      _poolFormat == pixelFormat) {
    return YES;
  }
  if (_pixelPool != NULL) {
    CVPixelBufferPoolRelease(_pixelPool);
    _pixelPool = NULL;
  }

  NSDictionary *poolAttrs = @{
    (__bridge NSString *)kCVPixelBufferPoolMinimumBufferCountKey : @4,
  };
  NSDictionary *bufferAttrs = @{
    (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey : @(pixelFormat),
    (__bridge NSString *)kCVPixelBufferWidthKey : @(width),
    (__bridge NSString *)kCVPixelBufferHeightKey : @(height),
    (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey : @{},
    (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey : @YES,
  };

  CVPixelBufferPoolRef createdPool = NULL;
  CVReturn status = CVPixelBufferPoolCreate(kCFAllocatorDefault,
                                            (__bridge CFDictionaryRef)poolAttrs,
                                            (__bridge CFDictionaryRef)bufferAttrs,
                                            &createdPool);
  if (status != kCVReturnSuccess || createdPool == NULL) {
    return NO;
  }
  _pixelPool = createdPool;
  _poolWidth = width;
  _poolHeight = height;
  _poolFormat = pixelFormat;
  return YES;
}

/// 为指定 `CVPixelBuffer` 平面构建零拷贝 `CVMetalTextureRef` 包装视图。
- (CVMetalTextureRef)createPlaneTextureLocked:(CVPixelBufferRef)pixelBuffer
                                        plane:(size_t)planeIndex
                                  metalFormat:(MTLPixelFormat)metalFormat {
  if (_textureCache == NULL || pixelBuffer == NULL) {
    return NULL;
  }
  size_t planeW = CVPixelBufferGetWidthOfPlane(pixelBuffer, planeIndex);
  size_t planeH = CVPixelBufferGetHeightOfPlane(pixelBuffer, planeIndex);
  if (planeW == 0 || planeH == 0) {
    return NULL;
  }
  CVMetalTextureRef textureOut = NULL;
  CVReturn st = CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault,
                                                          _textureCache,
                                                          pixelBuffer,
                                                          NULL,
                                                          metalFormat,
                                                          planeW,
                                                          planeH,
                                                          planeIndex,
                                                          &textureOut);
  if (st != kCVReturnSuccess) {
    return NULL;
  }
  return textureOut;
}

/// 在 GPU 上将双平面 `420v`/`420f` 源帧按面积平均缩小为 `(dstWidth, dstHeight)`，返回 `+1` 持有的 `CVPixelBufferRef`。
- (CVPixelBufferRef)createScaled420vFrom:(CVPixelBufferRef)srcBuffer
                                   width:(uint32_t)dstWidth
                                  height:(uint32_t)dstHeight
                                gridTaps:(int32_t)gridTaps {
  if (!srcBuffer || dstWidth < 2 || dstHeight < 2 || (dstWidth & 1u) != 0 ||
      (dstHeight & 1u) != 0) {
    return NULL;
  }
  OSType srcFormat = CVPixelBufferGetPixelFormatType(srcBuffer);
  if ((srcFormat != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange &&
       srcFormat != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) ||
      CVPixelBufferGetPlaneCount(srcBuffer) < 2) {
    return NULL;
  }

  [_lock lock];
  if (![self ensurePixelPoolLockedForWidth:dstWidth height:dstHeight pixelFormat:srcFormat]) {
    [_lock unlock];
    return NULL;
  }

  CVPixelBufferRef dstBuffer = NULL;
  if (CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, _pixelPool, &dstBuffer) !=
          kCVReturnSuccess ||
      dstBuffer == NULL) {
    [_lock unlock];
    return NULL;
  }

  // 完整传播源帧的色彩空间、YCbCrMatrix 与色域附件，保证 VideoToolbox 零色偏编码。
  CVBufferPropagateAttachments(srcBuffer, dstBuffer);

  CVMetalTextureRef srcY =
      [self createPlaneTextureLocked:srcBuffer plane:0 metalFormat:MTLPixelFormatR8Unorm];
  CVMetalTextureRef srcUV =
      [self createPlaneTextureLocked:srcBuffer plane:1 metalFormat:MTLPixelFormatRG8Unorm];
  CVMetalTextureRef dstY =
      [self createPlaneTextureLocked:dstBuffer plane:0 metalFormat:MTLPixelFormatR8Unorm];
  CVMetalTextureRef dstUV =
      [self createPlaneTextureLocked:dstBuffer plane:1 metalFormat:MTLPixelFormatRG8Unorm];

  id<MTLTexture> sYTex = srcY ? CVMetalTextureGetTexture(srcY) : nil;
  id<MTLTexture> sUVTex = srcUV ? CVMetalTextureGetTexture(srcUV) : nil;
  id<MTLTexture> dYTex = dstY ? CVMetalTextureGetTexture(dstY) : nil;
  id<MTLTexture> dUVTex = dstUV ? CVMetalTextureGetTexture(dstUV) : nil;
  id<MTLCommandBuffer> cmdBuf = [_commandQueue commandBuffer];
  id<MTLComputeCommandEncoder> encoder = cmdBuf ? [cmdBuf computeCommandEncoder] : nil;

  BOOL ok = NO;
  if (sYTex && sUVTex && dYTex && dUVTex && cmdBuf && encoder) {
    int taps = gridTaps < 1 ? 1 : (gridTaps > 4 ? 4 : (int)gridTaps);
    [encoder setComputePipelineState:_pipeline];
    [encoder setBytes:&taps length:sizeof(int) atIndex:0];

    MTLSize threadgroup = MTLSizeMake(16, 16, 1);

    [encoder setTexture:sYTex atIndex:0];
    [encoder setTexture:dYTex atIndex:1];
    MTLSize gridY = MTLSizeMake((dYTex.width + 15) / 16, (dYTex.height + 15) / 16, 1);
    [encoder dispatchThreadgroups:gridY threadsPerThreadgroup:threadgroup];

    [encoder setTexture:sUVTex atIndex:0];
    [encoder setTexture:dUVTex atIndex:1];
    MTLSize gridUV = MTLSizeMake((dUVTex.width + 15) / 16, (dUVTex.height + 15) / 16, 1);
    [encoder dispatchThreadgroups:gridUV threadsPerThreadgroup:threadgroup];

    [encoder endEncoding];
    [cmdBuf commit];
    [cmdBuf waitUntilCompleted];
    ok = (cmdBuf.status == MTLCommandBufferStatusCompleted);
  } else if (encoder) {
    [encoder endEncoding];
  }

  if (srcY) CFRelease(srcY);
  if (srcUV) CFRelease(srcUV);
  if (dstY) CFRelease(dstY);
  if (dstUV) CFRelease(dstUV);

  _flushTick += 1;
  if ((_flushTick & 31u) == 0 && _textureCache != NULL) {
    CVMetalTextureCacheFlush(_textureCache, 0);
  }
  [_lock unlock];

  if (!ok) {
    CVPixelBufferRelease(dstBuffer);
    return NULL;
  }
  return dstBuffer;
}

@end

/// 创建 Metal 双平面面积平均缩小器句柄；若当前设备无可用 Metal 管线则返回 `NULL`。
void *nndesk_metal_scaler_create(void) {
  @autoreleasepool {
    NNDeskMetalAreaDownscaler *scaler = [[NNDeskMetalAreaDownscaler alloc] init];
    if (!scaler) {
      return NULL;
    }
    return (__bridge_retained void *)scaler;
  }
}

/// 将源 `420v` `CVPixelBufferRef` 在 GPU 上缩小至 `(dst_width, dst_height)`，返回调用方独占拥有（`+1`）的 `CVPixelBufferRef`。
void *nndesk_metal_scaler_scale_420v(void *handle,
                                     void *src_pixel_buffer,
                                     uint32_t dst_width,
                                     uint32_t dst_height,
                                     int32_t grid_taps) {
  if (!handle || !src_pixel_buffer) {
    return NULL;
  }
  @autoreleasepool {
    NNDeskMetalAreaDownscaler *scaler = (__bridge NNDeskMetalAreaDownscaler *)handle;
    return (void *)[scaler createScaled420vFrom:(CVPixelBufferRef)src_pixel_buffer
                                          width:dst_width
                                         height:dst_height
                                       gridTaps:grid_taps];
  }
}

/// 销毁 Metal 缩小器句柄并释放底层命令队列、纹理缓存与缓冲池。
void nndesk_metal_scaler_destroy(void *handle) {
  if (!handle) {
    return;
  }
  @autoreleasepool {
    NNDeskMetalAreaDownscaler *scaler = (__bridge_transfer NNDeskMetalAreaDownscaler *)handle;
    (void)scaler;
  }
}
