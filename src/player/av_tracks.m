// Audio and text streams for the local VideoToolbox reader. No AVPlayer
// instance or second video decoder is started for these streams.
#import <AVFoundation/AVFoundation.h>
#import <stdatomic.h>

extern AVURLAsset *frame_vt_asset(void *reader);

// Interleaved float PCM. Preserve the existing speech and leveling
// controls without decoding a second audio stream through VLC.
typedef struct {
    double b0, b1, b2, a1, a2, x[8], y[8];
} Band;

typedef struct {
    Band bands[10];
    double rate, attack, release, envelope;
} Filters;

static void setupFilters(Filters *filters, double rate) {
    memset(filters, 0, sizeof(*filters));
    filters->rate = rate;
    filters->attack = exp(-1 / (rate * .008));
    filters->release = exp(-1 / (rate * .220));
    const double hz[] = {60, 170, 310, 600, 1000, 3000, 6000, 12000, 14000, 16000};
    const double db[] = {-5, -4, -1, 2, 4, 5, 2, -1, -3, -4};
    for (int j = 0; j < 10; j++) {
        Band *b = &filters->bands[j];
        if (hz[j] >= rate / 2) { b->b0 = 1; continue; }
        double w = 2 * M_PI * hz[j] / rate, alpha = sin(w) / 2.8;
        double gain = pow(10, db[j] / 40), scale = 1 / (1 + alpha / gain);
        b->b0 = (1 + alpha * gain) * scale;
        b->a1 = b->b1 = -2 * cos(w) * scale;
        b->b2 = (1 - alpha * gain) * scale;
        b->a2 = (1 - alpha / gain) * scale;
    }
}

static void filterSamples(Filters *filters, CMSampleBufferRef buffer, bool level, bool voice) {
    if (!level && !voice) return;
    const AudioStreamBasicDescription *f = CMAudioFormatDescriptionGetStreamBasicDescription(
        CMSampleBufferGetFormatDescription(buffer));
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(buffer);
    size_t size = 0, total = 0;
    char *bytes = NULL;
    if (!f || !block || f->mFormatID != kAudioFormatLinearPCM ||
        !(f->mFormatFlags & kAudioFormatFlagIsFloat) || f->mBitsPerChannel != 32 ||
        !f->mChannelsPerFrame || f->mChannelsPerFrame > 8 || f->mSampleRate < 1 ||
        f->mBytesPerFrame != f->mChannelsPerFrame * sizeof(float) ||
        CMBlockBufferGetDataPointer(block, 0, &size, &total, &bytes) || size != total) return;
    if (filters->rate != f->mSampleRate) setupFilters(filters, f->mSampleRate);
    float *pcm = (float *)bytes;
    for (size_t n = 0; n < size / f->mBytesPerFrame; ++n, pcm += f->mChannelsPerFrame) {
        double peak = 0;
        for (UInt32 c = 0; c < f->mChannelsPerFrame; ++c) {
            double sample = pcm[c];
            if (voice) {
                for (int j = 0; j < 10; ++j) {
                    Band *b = &filters->bands[j];
                    double out = b->b0 * sample + b->x[c];
                    b->x[c] = b->b1 * sample - b->a1 * out + b->y[c];
                    b->y[c] = b->b2 * sample - b->a2 * out;
                    sample = out;
                }
                pcm[c] = sample * .708;
            }
            peak = fmax(peak, fabs(pcm[c]));
        }
        // Linked channels, -22 dB threshold, 3:1 ratio and +5 dB makeup.
        double gain = 1;
        if (level) {
            double a = peak > filters->envelope ? filters->attack : filters->release;
            filters->envelope = a * filters->envelope + (1 - a) * peak;
            gain = 1.77828 * pow(fmax(1, filters->envelope / .079433), -2./3.);
        }
        for (UInt32 c = 0; c < f->mChannelsPerFrame; ++c)
            pcm[c] = fmax(-1, fmin(1, pcm[c] * gain));
    }
}

@interface FrameStreams : NSObject {
@public
    AVURLAsset *asset;
    FrameStreams *dub;
    NSArray<AVAssetTrack *> *audio, *text;
    AVSampleBufferRenderSynchronizer *sync;
    AVSampleBufferAudioRenderer *speaker;
    dispatch_queue_t queue;
    AVAssetReader *source, *captions;
    AVAssetReaderTrackOutput *samples, *lines;
    atomic_bool failed;
    bool level, voice;
    Filters filters;
    double cueStart, cueEnd, lastTime;
    NSString *cue;
    NSInteger selected;
}
@end

// The caller stops requests before releasing the streams. An in-progress
// request can finish on the serial queue without retaining the video reader.
@implementation FrameStreams
- (void)dealloc {
    [source cancelReading];
    [captions cancelReading];
}
@end

void *frame_streams_open(void *reader) {
    @autoreleasepool {
        FrameStreams *s = [FrameStreams new];
        s->asset = frame_vt_asset(reader);
        s->selected = -1;
        s->audio = [s->asset tracksWithMediaType:AVMediaTypeAudio];
        s->text = [s->asset tracksWithMediaType:AVMediaTypeSubtitle];
        if (s->audio.count + s->text.count > 64 ||
            s->asset.tracks.count != 1 + s->audio.count + s->text.count) return NULL;
        for (AVAssetTrack *track in s->audio) {
            if (!track.playable || track.formatDescriptions.count != 1) return NULL;
        }
        for (AVAssetTrack *track in s->text) {
            if (track.formatDescriptions.count != 1 ||
                CMFormatDescriptionGetMediaSubType((__bridge CMFormatDescriptionRef)track.formatDescriptions.firstObject)
                != kCMTextFormatType_3GText) return NULL;
        }
        if (s->audio.count) {
            s->queue = dispatch_queue_create("frame.audio", DISPATCH_QUEUE_SERIAL);
            s->sync = [AVSampleBufferRenderSynchronizer new];
            s->speaker = [AVSampleBufferAudioRenderer new];
            if (!s->speaker || !s->sync) return NULL;
            [s->sync addRenderer:s->speaker];
        }
        return (__bridge_retained void *)s;
    }
}

int frame_stream_info(void *ref, bool sound, int index, char *name, size_t capacity) {
    @autoreleasepool {
        FrameStreams *s = (__bridge FrameStreams *)ref;
        NSArray *tracks = sound ? s->audio : s->text;
        if (index < 0 || (NSUInteger)index >= tracks.count) return -1;
        AVAssetTrack *track = tracks[index];
        NSString *language = track.extendedLanguageTag ?: track.languageCode;
        if (!language.length || [language isEqual:@"und"]) language = @"";
        [language getCString:name maxLength:capacity encoding:NSUTF8StringEncoding];
        return track.enabled ? 1 : 0;
    }
}

static AVAssetReader *streamReader(AVURLAsset *asset, AVAssetTrack *track, double at,
                                   NSDictionary *settings, AVAssetReaderTrackOutput **result) {
    AVAssetReader *source = [[AVAssetReader alloc] initWithAsset:asset error:NULL];
    AVAssetReaderTrackOutput *output = [AVAssetReaderTrackOutput assetReaderTrackOutputWithTrack:track
                                                                              outputSettings:settings];
    if (![source canAddOutput:output]) return nil;
    output.alwaysCopiesSampleData = YES;
    [source addOutput:output];
    CMTime time = CMTimeMakeWithSeconds(at, 60000);
    source.timeRange = CMTimeRangeMake(time, kCMTimePositiveInfinity);
    if (![source startReading]) return nil;
    *result = output;
    return source;
}

static void stopRenderer(FrameStreams *s) {
    [s->speaker stopRequestingMediaData];
    dispatch_sync(s->queue, ^{
        [s->source cancelReading];
        s->source = nil;
        s->samples = nil;
        [s->speaker flush];
    });
}

static void stopAudio(FrameStreams *s) {
    if (!s->speaker) return;
    s->sync.rate = 0;
    stopRenderer(s);
    if (s->dub) stopRenderer(s->dub);
}

// Attach the MP3 to the original audio clock. Rust stops both queues before
// reconfiguration. A missing or unreadable track leaves the video playable.
bool frame_voice_attach(void *ref, const char *uri, float volume) {
    @autoreleasepool {
        FrameStreams *s = (__bridge FrameStreams *)ref;
        if (s->dub) {
            s->dub->speaker.muted = YES;
            [s->sync removeRenderer:s->dub->speaker atTime:kCMTimeInvalid completionHandler:nil];
            s->dub = nil;
        }
        if (!uri) return true;
        if (!s->speaker) return false;
        NSURL *url = [NSURL URLWithString:[NSString stringWithUTF8String:uri]];
        if (!url.isFileURL || url.host.length) return false;
        FrameStreams *d = [FrameStreams new];
        d->asset = [AVURLAsset URLAssetWithURL:url options:@{
            AVURLAssetReferenceRestrictionsKey: @(AVAssetReferenceRestrictionForbidAll)
        }];
        d->audio = [d->asset tracksWithMediaType:AVMediaTypeAudio];
        if (d->audio.count != 1 || !d->audio.firstObject.playable) return false;
        d->queue = s->queue;
        d->speaker = [AVSampleBufferAudioRenderer new];
        if (!d->speaker) return false;
        d->speaker.volume = volume;
        [s->sync addRenderer:d->speaker];
        s->dub = d;
        return true;
    }
}

double frame_voice_time(void *ref) {
    @autoreleasepool {
        FrameStreams *s = (__bridge FrameStreams *)ref;
        FrameStreams *d = s->dub;
        if (!d || atomic_load(&d->failed) ||
            d->speaker.status == AVQueuedSampleBufferRenderingStatusFailed) return -1;
        return CMTimeGetSeconds(CMTimebaseGetTime(d->speaker.timebase));
    }
}

void frame_voice_volume(void *ref, float volume) {
    @autoreleasepool {
        FrameStreams *s = (__bridge FrameStreams *)ref;
        if (s->dub) s->dub->speaker.volume = volume;
    }
}

void frame_streams_close(void *ref) {
    @autoreleasepool {
        FrameStreams *s = CFBridgingRelease(ref);
        if (!s->speaker) return;
        // The retiring renderer will never be reused. Mute it immediately
        // and join its producer before returning the file to the library.
        // Only the system audio drain (~40 ms) can outlive the stream.
        AVSampleBufferAudioRenderer *speaker = s->speaker;
        AVSampleBufferRenderSynchronizer *sync = s->sync;
        speaker.muted = YES;
        if (s->dub) {
            s->dub->speaker.muted = YES;
            stopRenderer(s->dub);
        }
        [speaker stopRequestingMediaData];
        dispatch_sync(s->queue, ^{
            [s->source cancelReading];
            s->source = nil;
            s->samples = nil;
        });
        dispatch_async(s->queue, ^{
            @autoreleasepool {
                sync.rate = 0;
                [speaker flush];
            }
        });
    }
}

void frame_audio_volume(void *ref, float volume) {
    @autoreleasepool {
        FrameStreams *s = (__bridge FrameStreams *)ref;
        s->speaker.volume = volume;
    }
}

double frame_audio_time(void *ref) {
    @autoreleasepool {
        FrameStreams *s = (__bridge FrameStreams *)ref;
        return CMTimeGetSeconds(s->sync.currentTime);
    }
}

bool frame_audio_failed(void *ref) {
    @autoreleasepool {
        FrameStreams *s = (__bridge FrameStreams *)ref;
        return atomic_load(&s->failed) || s->speaker.status == AVQueuedSampleBufferRenderingStatusFailed;
    }
}

// Keep queued PCM and the renderer timebase intact on a speed change.
void frame_audio_rate(void *ref, float rate) {
    @autoreleasepool {
        FrameStreams *s = (__bridge FrameStreams *)ref;
        s->sync.rate = rate;
    }
}

void frame_audio_pause(void *ref) {
    @autoreleasepool {
        FrameStreams *s = (__bridge FrameStreams *)ref;
        stopAudio(s);
    }
}

// The Rust clock stops and drains the queue before changing effects.
void frame_audio_effects(void *ref, bool level, bool voice) {
    FrameStreams *s = (__bridge FrameStreams *)ref;
    s->level = level;
    s->voice = voice;
}

static void feed(FrameStreams *s) {
    while (s->source && s->speaker.readyForMoreMediaData) {
        @autoreleasepool {
            CMSampleBufferRef buffer = [s->samples copyNextSampleBuffer];
            if (!buffer) {
                if (s->source.status == AVAssetReaderStatusFailed) atomic_store(&s->failed, true);
                [s->speaker stopRequestingMediaData];
                s->source = nil;
                s->samples = nil;
                break;
            }
            // AVAssetReaderTrackOutput copies sample data by default.
            filterSamples(&s->filters, buffer, s->level, s->voice);
            [s->speaker enqueueSampleBuffer:buffer];
            CFRelease(buffer);
        }
    }
}

static bool startRenderer(FrameStreams *s, int index, double at) {
    atomic_store(&s->failed, false);
    s->filters.rate = 0;
    AVAssetReaderTrackOutput *output = nil;
    s->source = streamReader(s->asset, s->audio[index], at, @{
        AVFormatIDKey: @(kAudioFormatLinearPCM), AVLinearPCMBitDepthKey: @32,
        AVLinearPCMIsFloatKey: @YES, AVLinearPCMIsNonInterleaved: @NO,
        AVLinearPCMIsBigEndianKey: @NO
    }, &output);
    if (!s->source) return false;
    s->samples = output;
    __weak FrameStreams *weak = s;
    [s->speaker requestMediaDataWhenReadyOnQueue:s->queue usingBlock:^{
        FrameStreams *strong = weak;
        if (strong) feed(strong);
    }];
    return true;
}

// Use the original output PTS, including edit lists and AAC priming. The
// audio device drives the timebase read by the video scheduling thread.
bool frame_audio_start(void *ref, int index, double at, float rate) {
    @autoreleasepool {
        FrameStreams *s = (__bridge FrameStreams *)ref;
        if (index < 0 || (NSUInteger)index >= s->audio.count) return false;
        stopAudio(s);
        CMTime time = CMTimeMakeWithSeconds(at, 60000);
        [s->sync setRate:0 time:time];
        if (!startRenderer(s, index, at)) return false;
        if (s->dub && !startRenderer(s->dub, 0, at))
            atomic_store(&s->dub->failed, true);
        [s->sync setRate:rate time:time];
        return true;
    }
}

// QuickTime tx3g samples have a two-byte big-endian text length followed
// by UTF-8 or BOM-marked UTF-16. Ignore style boxes and empty transitions.
static NSString *sampleText(CMSampleBufferRef sample) {
    CMBlockBufferRef data = CMSampleBufferGetDataBuffer(sample);
    uint8_t header[2];
    if (!data || CMBlockBufferCopyDataBytes(data, 0, 2, header)) return nil;
    size_t size = header[0] * 256 + header[1];
    if (!size || size > 8192 || size + 2 > CMBlockBufferGetDataLength(data)) return nil;
    uint8_t bytes[8192];
    if (CMBlockBufferCopyDataBytes(data, 2, size, bytes)) return nil;
    bool bom = size >= 2 && ((bytes[0] == 0xfe && bytes[1] == 0xff) ||
                             (bytes[0] == 0xff && bytes[1] == 0xfe));
    return [[NSString alloc] initWithBytes:bytes length:size
                                 encoding:bom ? NSUTF16StringEncoding : NSUTF8StringEncoding];
}

// Only read the selected subtitle stream, retaining at most one future cue.
// Reposition at a discontinuity instead of walking all preceding packets.
void frame_caption(void *ref, int index, double now, char *dst, size_t capacity) {
    @autoreleasepool {
        FrameStreams *s = (__bridge FrameStreams *)ref;
        if (index < 0 || (NSUInteger)index >= s->text.count) return;
        if (index != s->selected || now < s->lastTime || now - s->lastTime > 1.) {
            [s->captions cancelReading];
            AVAssetReaderTrackOutput *output = nil;
            s->captions = streamReader(s->asset, s->text[index], now, nil, &output);
            s->lines = output;
            s->selected = index;
            s->cue = nil;
            s->cueEnd = -1;
        }
        s->lastTime = now;
        for (unsigned i = 0; i < 64 && s->lines && now >= s->cueEnd; ++i) {
            CMSampleBufferRef sample = [s->lines copyNextSampleBuffer];
            if (!sample) {
                s->lines = nil;
                s->cue = nil;
                break;
            }
            if (CMSampleBufferGetNumSamples(sample)) {
                s->cueStart = CMTimeGetSeconds(CMSampleBufferGetPresentationTimeStamp(sample));
                s->cueEnd = s->cueStart + CMTimeGetSeconds(CMSampleBufferGetDuration(sample));
                s->cue = sampleText(sample);
            }
            CFRelease(sample);
        }
        if (s->cue && now >= s->cueStart && now < s->cueEnd)
            [s->cue getCString:dst maxLength:capacity encoding:NSUTF8StringEncoding];
    }
}
