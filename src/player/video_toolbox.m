// The reader only demuxes compressed samples. Decoding must be hardware
// backed or the caller keeps the existing LibVLC path.
#import <AVFoundation/AVFoundation.h>
#import <CoreImage/CoreImage.h>
#import <Metal/Metal.h>
#import <VideoToolbox/VideoToolbox.h>

// CIContext is thread-safe. Filters and image graphs stay local to each
// render. Reusing the device and pipelines also covers hover and seeking.
static CIContext *videoContext(void) {
    static CIContext *context;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        NSDictionary *options = @{kCIContextCacheIntermediates: @NO};
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (device) context = [CIContext contextWithMTLDevice:device options:options];
        if (!context) context = [CIContext contextWithOptions:options];
    });
    return context;
}

static VTDecompressionSessionRef hardwareDecoder(CMFormatDescriptionRef fmt) {
    NSDictionary *spec = @{(__bridge NSString *)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: @YES};
    VTDecompressionSessionRef decoder = NULL;
    if (VTDecompressionSessionCreate(NULL, fmt, (__bridge CFDictionaryRef)spec,
                                     NULL, NULL, &decoder)) return NULL;
    return decoder;
}

// Pay the one-time framework/service initialization after the library opens.
// Only format metadata from a synthetic 128x128 H.264 color test, no samples,
// files, audio device, or decoder kept alive while browsing.
void frame_vt_prepare(void) {
    @autoreleasepool {
        videoContext();
        if (!VTIsHardwareDecodeSupported(kCMVideoCodecType_H264)) return;
        const uint8_t sps[] = {0x27,0x64,0x00,0x0b,0xac,0x56,0x83,0x04,0x78,0x21,0xd0};
        const uint8_t pps[] = {0x28,0xee,0x3c,0xb0};
        const uint8_t *sets[] = {sps, pps};
        const size_t sizes[] = {sizeof(sps), sizeof(pps)};
        CMVideoFormatDescriptionRef fmt = NULL;
        if (CMVideoFormatDescriptionCreateFromH264ParameterSets(NULL, 2, sets, sizes, 4, &fmt)) return;
        VTDecompressionSessionRef decoder = hardwareDecoder(fmt);
        CFRelease(fmt);
        if (decoder) {
            VTDecompressionSessionInvalidate(decoder);
            CFRelease(decoder);
        }
    }
}

@interface FrameVideoReader : NSObject {
@public
    AVAssetTrack *track;
    AVAssetReader *reader;
    AVAssetReaderTrackOutput *output;
    AVURLAsset *asset;
    VTDecompressionSessionRef decoder;
    CIContext *context;
    CGColorSpaceRef rgb;
}
@end

@implementation FrameVideoReader
- (void)dealloc {
    [reader cancelReading];
    if (decoder) {
        VTDecompressionSessionInvalidate(decoder);
        CFRelease(decoder);
    }
    if (rgb) CGColorSpaceRelease(rgb);
}
@end

// Called once per open, after Frame has checked the local path and container.
void *frame_vt_open(const char *uri, uint32_t *width, uint32_t *height,
                    double *duration, double *fps) {
    @autoreleasepool {
        NSURL *url = [NSURL URLWithString:[NSString stringWithUTF8String:uri]];
        if (!url.isFileURL || url.host.length) return NULL;
        FrameVideoReader *s = [FrameVideoReader new];
        NSMutableDictionary *options = [@{
            AVURLAssetReferenceRestrictionsKey: @(AVAssetReferenceRestrictionForbidAll)
        } mutableCopy];
        // AVFoundation does not infer the ISO base media type from F4V.
        // Weak linking keeps the normal container path available on macOS 11.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunguarded-availability-new"
        if ([url.pathExtension.lowercaseString isEqual:@"f4v"] &&
            &AVURLAssetOverrideMIMETypeKey != NULL)
            options[AVURLAssetOverrideMIMETypeKey] = @"video/mp4";
#pragma clang diagnostic pop
        s->asset = [AVURLAsset URLAssetWithURL:url options:options];
        NSArray *videos = [s->asset tracksWithMediaType:AVMediaTypeVideo];
        if (videos.count != 1) return NULL;
        AVAssetTrack *v = s->track = videos.firstObject;
        if (!v.enabled || !CGAffineTransformIsIdentity(v.preferredTransform) ||
            v.formatDescriptions.count != 1 || CMTimeCompare(v.timeRange.start, kCMTimeZero))
            return NULL;
        CMFormatDescriptionRef fmt = (__bridge CMFormatDescriptionRef)v.formatDescriptions.firstObject;
        FourCharCode codec = CMFormatDescriptionGetMediaSubType(fmt);
        switch (codec) {
            case kCMVideoCodecType_HEVC:
            case kCMVideoCodecType_H264:
            case kCMVideoCodecType_AV1:
            case kCMVideoCodecType_AppleProRes422:
            case kCMVideoCodecType_AppleProRes422HQ:
            case kCMVideoCodecType_AppleProRes422LT:
            case kCMVideoCodecType_AppleProRes422Proxy:
                break;
            default: return NULL;
        }
        CMVideoDimensions size = CMVideoFormatDescriptionGetDimensions(fmt);
        if (size.width < 2 || size.height < 2 || size.width > 8192 || size.height > 8192 ||
            (int64_t)size.width * size.height > 16777216) return NULL;
        CGSize display = CMVideoFormatDescriptionGetPresentationDimensions(fmt, true, true);
        if (display.width != size.width || display.height != size.height) return NULL;
        *width = size.width;
        *height = size.height;
        *duration = CMTimeGetSeconds(v.timeRange.duration);
        *fps = v.nominalFrameRate;
        s->decoder = hardwareDecoder(fmt);
        if (!s->decoder) return NULL;
        CFTypeRef hardware = NULL;
        VTSessionCopyProperty(s->decoder, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
                              NULL, &hardware);
        bool accelerated = hardware && CFEqual(hardware, kCFBooleanTrue);
        if (hardware) CFRelease(hardware);
        if (!accelerated) return NULL;

        // Let the decoder discard only expendable temporal layers. The MOV
        // clock and all reference frames stay intact even at 240 fps.
        if (codec == kCMVideoCodecType_HEVC && *fps > 120) {
            VTSessionSetProperty(s->decoder, kVTDecompressionProperty_TemporalLevelLimit,
                                 (__bridge CFNumberRef)@2);
        }
        s->context = videoContext();
        s->rgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if (!s->context || !s->rgb) return NULL;
        return (__bridge_retained void *)s;
    }
}

AVURLAsset *frame_vt_asset(void *ref) {
    return ((__bridge FrameVideoReader *)ref)->asset;
}

void frame_vt_close(void *ref) {
    @autoreleasepool {
        FrameVideoReader *s = CFBridgingRelease(ref);
        [s->reader cancelReading];
    }
}

bool frame_vt_seek(void *ref, double seconds) {
    @autoreleasepool {
        FrameVideoReader *s = (__bridge FrameVideoReader *)ref;
        [s->reader cancelReading];
        s->reader = [[AVAssetReader alloc] initWithAsset:s->asset error:NULL];
        s->output = [AVAssetReaderTrackOutput assetReaderTrackOutputWithTrack:s->track outputSettings:nil];
        s->output.alwaysCopiesSampleData = NO;
        if (![s->reader canAddOutput:s->output]) return false;
        [s->reader addOutput:s->output];
        CMTime t = CMTimeMakeWithSeconds(seconds, 60000);
        s->reader.timeRange = CMTimeRangeMake(t, kCMTimePositiveInfinity);
        return [s->reader startReading];
    }
}

// One sample per call so a long keyframe preroll can be interrupted. Both
// asynchronous and temporal processing flags are OFF. The output block has
// completed before DecodeFrame returns, even if it ran on another thread.
int frame_vt_read(void *ref, double earliest, double *pts, CVPixelBufferRef *out) {
    @autoreleasepool {
        FrameVideoReader *s = (__bridge FrameVideoReader *)ref;
        CMSampleBufferRef sample = [s->output copyNextSampleBuffer];
        if (!sample) return s->reader.status == AVAssetReaderStatusCompleted ? 0 : -1;
        if (!CMSampleBufferGetNumSamples(sample)) {
            CFRelease(sample); // AVAssetReader time-range marker
            return 1;
        }
        double time = CMTimeGetSeconds(CMSampleBufferGetPresentationTimeStamp(sample));
        VTDecodeFrameFlags flags = time < earliest ? kVTDecodeFrame_DoNotOutputFrame : 0;
        __block OSStatus error = noErr;
        OSStatus rc = VTDecompressionSessionDecodeFrameWithOutputHandler(s->decoder, sample, flags, NULL,
            ^(OSStatus status, VTDecodeInfoFlags info, CVImageBufferRef image, CMTime stamp, CMTime length) {
                error = status;
                if (!status && image && !flags) {
                    *pts = CMTimeGetSeconds(stamp);
                    *out = CVPixelBufferRetain(image);
                }
            });
        CFRelease(sample);
        return (rc || error) ? -1 : 1;
    }
}

void frame_vt_render(void *ref, CVPixelBufferRef image, void *bytes, uint32_t w, uint32_t h, bool sharpen) {
    @autoreleasepool {
        FrameVideoReader *s = (__bridge FrameVideoReader *)ref;
        CIImage *input = [CIImage imageWithCVPixelBuffer:image];
        CGSize size = input.extent.size;
        if (w != size.width || h != size.height) {
            CGFloat sy = h / size.height, sx = w / size.width;
            input = [[input imageByClampingToExtent] imageByApplyingFilter:@"CILanczosScaleTransform"
                    withInputParameters:@{kCIInputScaleKey: @(sy), kCIInputAspectRatioKey: @(sx / sy)}];
        }
        if (sharpen) {
            input = [[input imageByClampingToExtent] imageByApplyingFilter:@"CISharpenLuminance"
                    withInputParameters:@{kCIInputSharpnessKey: @0.35}];
        }
        [s->context render:input toBitmap:bytes rowBytes:w * 4
                     bounds:CGRectMake(0, 0, w, h) format:kCIFormatRGBA8 colorSpace:s->rgb];
    }
}

// The bundled FFmpeg has an AV1 parser but no software AV1 decoder. Reuse
// the same constrained asset and hardware checks as playback. Rust owns
// the temporary JPEG path and publishes it only after validation.
bool frame_vt_cover(const char *uri, uint8_t *bytes, size_t capacity, size_t *written) {
    @autoreleasepool {
        uint32_t w, h;
        double duration, fps;
        void *ref = frame_vt_open(uri, &w, &h, &duration, &fps);
        if (!ref) return false;
        FrameVideoReader *s = CFBridgingRelease(ref);
        AVAssetImageGenerator *generator = [AVAssetImageGenerator assetImageGeneratorWithAsset:s->asset];
        generator.maximumSize = CGSizeMake(320, 320);
        CGImageRef picture = [generator copyCGImageAtTime:kCMTimeZero actualTime:NULL error:NULL];
        if (!picture) return false;
        CIImage *input = [CIImage imageWithCGImage:picture];
        CGImageRelease(picture);
        NSData *jpeg = [s->context JPEGRepresentationOfImage:input colorSpace:s->rgb options:@{}];
        if (!jpeg.length || jpeg.length > capacity) return false;
        [jpeg getBytes:bytes length:jpeg.length];
        *written = jpeg.length;
        return true;
    }
}
