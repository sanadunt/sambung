// SPDX-License-Identifier: GPL-3.0-or-later
// This Mac's main screen for a phone that views it: captured with
// ScreenCaptureKit (SCStream), encoded to H.264 with VideoToolbox, and handed
// on as Annex-B access units (a keyframe carries its SPS and PPS).

#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>

#include <atomic>
#include <cstdint>
#include <cstdio>
#include <vector>

#include <dispatch/dispatch.h>

extern "C" {

// One encoded access unit. `time_us` counts from the first frame.
typedef void (*MacScreenPacketCallback)(
    void *ctx,
    const uint8_t *data,
    size_t len,
    uint64_t time_us,
    bool keyframe);

// The capture ended by itself (the user stopped it in the menu bar, the
// display went away): no packet follows.
typedef void (*MacScreenStopCallback)(void *ctx, int32_t code, const char *msg);

} // extern "C"

namespace {

void write_err(char *buf, size_t len, const char *msg)
{
    if (!buf || len == 0)
        return;
    std::snprintf(buf, len, "%s", msg ? msg : "");
}

const uint8_t kStartCode[4] = {0, 0, 0, 1};

void append_nal(std::vector<uint8_t> &out, const uint8_t *nal, size_t len)
{
    out.insert(out.end(), kStartCode, kStartCode + sizeof(kStartCode));
    out.insert(out.end(), nal, nal + len);
}

struct MacScreenCapture;

void encoded_frame(
    void *refcon,
    void *frameRefcon,
    OSStatus status,
    VTEncodeInfoFlags flags,
    CMSampleBufferRef sample);

struct MacScreenCapture {
    MacScreenPacketCallback onPacket = nullptr;
    MacScreenStopCallback onStop = nullptr;
    void *ctx = nullptr;
    std::atomic<bool> stopped{false};
    std::atomic<bool> forceKeyframe{true};
    VTCompressionSessionRef session = nullptr;
    dispatch_queue_t queue = nullptr;
    uint32_t fps = 30;
    // Touched on `queue` only.
    CVPixelBufferRef last = nullptr;
    CMTime firstTime = kCMTimeInvalid;
    CMTime lastTime = kCMTimeInvalid;
    SCStream *stream API_AVAILABLE(macos(13.0)) = nil;
    id delegate = nil;

    // Creates the H.264 session: hardware, real time, no frame reordering.
    bool openEncoder(uint32_t width, uint32_t height, uint32_t bitrate)
    {
        // Low-latency rate control keeps frames small and even; without it
        // (an encoder that lacks it) the plain real-time session still works.
        NSDictionary *lowLatency = nil;
        if (@available(macOS 11.3, *)) {
            lowLatency = @{
                (__bridge NSString *)kVTVideoEncoderSpecification_EnableLowLatencyRateControl : @YES
            };
        }
        OSStatus status = VTCompressionSessionCreate(
            kCFAllocatorDefault,
            static_cast<int32_t>(width),
            static_cast<int32_t>(height),
            kCMVideoCodecType_H264,
            (__bridge CFDictionaryRef)lowLatency,
            nullptr,
            nullptr,
            encoded_frame,
            this,
            &session);
        if (status != noErr || !session) {
            session = nullptr;
            status = VTCompressionSessionCreate(
                kCFAllocatorDefault,
                static_cast<int32_t>(width),
                static_cast<int32_t>(height),
                kCMVideoCodecType_H264,
                nullptr,
                nullptr,
                nullptr,
                encoded_frame,
                this,
                &session);
        }
        if (status != noErr || !session) {
            session = nullptr;
            return false;
        }
        VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
        VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
        VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_ProfileLevel,
            kVTProfileLevel_H264_High_AutoLevel);
        VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_ExpectedFrameRate,
            (__bridge CFNumberRef) @(fps));
        // The phone asks for a keyframe when it needs one; these are only a floor.
        VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
            (__bridge CFNumberRef) @(10));
        VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_MaxKeyFrameInterval,
            (__bridge CFNumberRef) @(fps * 10));
        setBitrate(bitrate);
        VTCompressionSessionPrepareToEncodeFrames(session);
        return true;
    }

    void setBitrate(uint32_t bitrate)
    {
        if (session) {
            VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_AverageBitRate,
                (__bridge CFNumberRef) @(bitrate));
        }
    }

    // On `queue`: encodes `pixels` as the frame at `time`.
    void encode(CVPixelBufferRef pixels, CMTime time)
    {
        if (stopped.load(std::memory_order_acquire) || !session || !pixels)
            return;
        if (pixels != last) {
            CVPixelBufferRetain(pixels);
            if (last)
                CVPixelBufferRelease(last);
            last = pixels;
        }
        if (!CMTIME_IS_VALID(firstTime))
            firstTime = time;
        lastTime = time;
        NSDictionary *options = nil;
        if (forceKeyframe.exchange(false, std::memory_order_acq_rel))
            options = @{(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame : @YES};
        VTCompressionSessionEncodeFrame(
            session,
            pixels,
            time,
            kCMTimeInvalid,
            (__bridge CFDictionaryRef)options,
            nullptr,
            nullptr);
    }

    // On `queue`: the screen sends nothing while it doesn't change, so a
    // keyframe asked for then is the last picture again.
    void repeatLastIfIdle()
    {
        if (!last || !CMTIME_IS_VALID(lastTime))
            return;
        CMTime now = CMClockGetTime(CMClockGetHostTimeClock());
        if (CMTimeGetSeconds(CMTimeSubtract(now, lastTime)) * fps >= 2.0)
            encode(last, now);
    }

    void closeEncoder()
    {
        if (session) {
            VTCompressionSessionCompleteFrames(session, kCMTimeInvalid);
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
            session = nullptr;
        }
        if (last) {
            CVPixelBufferRelease(last);
            last = nullptr;
        }
    }
};

// VideoToolbox's output: AVCC (length-prefixed NAL units) to Annex B.
void encoded_frame(void *refcon, void *, OSStatus status, VTEncodeInfoFlags, CMSampleBufferRef sample)
{
    auto *self = static_cast<MacScreenCapture *>(refcon);
    if (!self || status != noErr || !sample || !CMSampleBufferDataIsReady(sample))
        return;
    if (self->stopped.load(std::memory_order_acquire) || !self->onPacket)
        return;

    bool keyframe = true;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample, false);
    if (attachments && CFArrayGetCount(attachments) > 0) {
        auto info = static_cast<CFDictionaryRef>(CFArrayGetValueAtIndex(attachments, 0));
        CFBooleanRef notSync = nullptr;
        if (CFDictionaryGetValueIfPresent(
                info,
                kCMSampleAttachmentKey_NotSync,
                reinterpret_cast<const void **>(&notSync))
            && notSync == kCFBooleanTrue)
            keyframe = false;
    }

    CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
    if (!format || !block)
        return;

    std::vector<uint8_t> out;
    size_t setCount = 0;
    int lengthSize = 4;
    if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, 0, nullptr, nullptr, &setCount, &lengthSize)
        != noErr)
        return;
    if (lengthSize < 1 || lengthSize > 4)
        return;
    if (keyframe) {
        for (size_t i = 0; i < setCount; ++i) {
            const uint8_t *set = nullptr;
            size_t setSize = 0;
            if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, i, &set, &setSize, nullptr, nullptr)
                    == noErr
                && set && setSize > 0)
                append_nal(out, set, setSize);
        }
    }

    const size_t total = CMBlockBufferGetDataLength(block);
    std::vector<uint8_t> avcc(total);
    if (total == 0 || CMBlockBufferCopyDataBytes(block, 0, total, avcc.data()) != kCMBlockBufferNoErr)
        return;
    out.reserve(out.size() + total + 16);
    size_t offset = 0;
    const size_t prefix = static_cast<size_t>(lengthSize);
    while (offset + prefix <= total) {
        size_t nalSize = 0;
        for (size_t i = 0; i < prefix; ++i)
            nalSize = (nalSize << 8) | avcc[offset + i];
        offset += prefix;
        if (nalSize == 0 || nalSize > total - offset)
            break;
        append_nal(out, avcc.data() + offset, nalSize);
        offset += nalSize;
    }
    if (out.empty())
        return;

    CMTime time = CMSampleBufferGetPresentationTimeStamp(sample);
    double seconds = 0.0;
    if (CMTIME_IS_VALID(time) && CMTIME_IS_VALID(self->firstTime))
        seconds = CMTimeGetSeconds(CMTimeSubtract(time, self->firstTime));
    const uint64_t timeUs = seconds > 0.0 ? static_cast<uint64_t>(seconds * 1000000.0) : 0;
    self->onPacket(self->ctx, out.data(), out.size(), timeUs, keyframe);
}

} // namespace

API_AVAILABLE(macos(13.0))
@interface NectarLinkScreenStreamDelegate : NSObject <SCStreamDelegate, SCStreamOutput>
@property (nonatomic, assign) MacScreenCapture *capture;
@end

@implementation NectarLinkScreenStreamDelegate

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type
{
    (void)stream;
    MacScreenCapture *capture = _capture;
    if (!capture || type != SCStreamOutputTypeScreen || capture->stopped.load(std::memory_order_acquire))
        return;
    if (!sampleBuffer || !CMSampleBufferIsValid(sampleBuffer))
        return;
    // Only a complete frame has a picture; idle and blank ones don't.
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (!attachments || CFArrayGetCount(attachments) == 0)
        return;
    NSDictionary *info = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
    NSNumber *frameStatus = info[SCStreamFrameInfoStatus];
    if (!frameStatus || frameStatus.integerValue != SCFrameStatusComplete)
        return;
    CVPixelBufferRef pixels = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!pixels)
        return;
    capture->encode(pixels, CMSampleBufferGetPresentationTimeStamp(sampleBuffer));
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error
{
    (void)stream;
    MacScreenCapture *capture = _capture;
    if (!capture || capture->stopped.exchange(true, std::memory_order_acq_rel))
        return;
    if (capture->onStop) {
        const int32_t code = error ? static_cast<int32_t>(error.code) : 0;
        const char *msg = error ? error.localizedDescription.UTF8String : nullptr;
        capture->onStop(capture->ctx, code, msg ? msg : "screen capture stopped");
    }
}

@end

extern "C" {

bool mac_screen_capture_has_permission(void)
{
    return CGPreflightScreenCaptureAccess();
}

// Has macOS ask to allow this app under Screen & System Audio Recording.
bool mac_screen_capture_request_permission(void)
{
    return CGRequestScreenCaptureAccess();
}

// The main screen's size in pixels.
bool mac_screen_capture_display_size(uint32_t *width, uint32_t *height)
{
    if (!width || !height)
        return false;
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(CGMainDisplayID());
    if (!mode)
        return false;
    const size_t w = CGDisplayModeGetPixelWidth(mode);
    const size_t h = CGDisplayModeGetPixelHeight(mode);
    CGDisplayModeRelease(mode);
    if (w == 0 || h == 0)
        return false;
    *width = static_cast<uint32_t>(w);
    *height = static_cast<uint32_t>(h);
    return true;
}

// Starts capturing the main screen at `width` x `height` and `fps`, encoded
// at `bitrate` bits a second. Null with a message in `err_buf` when it can't.
void *mac_screen_capture_start(
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate,
    MacScreenPacketCallback on_packet,
    MacScreenStopCallback on_stop,
    void *ctx,
    char *err_buf,
    size_t err_buf_len)
{
    if (width == 0 || height == 0 || fps == 0 || !on_packet) {
        write_err(err_buf, err_buf_len, "invalid screen capture settings");
        return nullptr;
    }
    if (@available(macOS 13.0, *)) {
        @autoreleasepool {
            __block SCShareableContent *content = nil;
            __block NSError *contentErr = nil;
            dispatch_semaphore_t contentSem = dispatch_semaphore_create(0);
            [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                                                      onScreenWindowsOnly:NO
                                                        completionHandler:^(SCShareableContent *sc, NSError *err) {
                                                            content = sc;
                                                            contentErr = err;
                                                            dispatch_semaphore_signal(contentSem);
                                                        }];
            if (dispatch_semaphore_wait(contentSem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0) {
                write_err(err_buf, err_buf_len, "timed out waiting for the screens ScreenCaptureKit can share");
                return nullptr;
            }
            if (contentErr || !content) {
                const char *msg = contentErr ? contentErr.localizedDescription.UTF8String : nullptr;
                write_err(err_buf, err_buf_len, msg ? msg : "ScreenCaptureKit has no screens to share");
                return nullptr;
            }

            const CGDirectDisplayID mainDisplay = CGMainDisplayID();
            SCDisplay *display = content.displays.firstObject;
            for (SCDisplay *candidate in content.displays) {
                if (candidate.displayID == mainDisplay) {
                    display = candidate;
                    break;
                }
            }
            if (!display) {
                write_err(err_buf, err_buf_len, "no screen to share");
                return nullptr;
            }

            auto *capture = new MacScreenCapture();
            capture->onPacket = on_packet;
            capture->onStop = on_stop;
            capture->ctx = ctx;
            capture->fps = fps;
            if (!capture->openEncoder(width, height, bitrate)) {
                delete capture;
                write_err(err_buf, err_buf_len, "no H.264 encoder for the screen");
                return nullptr;
            }

            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display
                                                         excludingApplications:@[]
                                                              exceptingWindows:@[]];
            SCStreamConfiguration *config = [[SCStreamConfiguration alloc] init];
            config.width = width;
            config.height = height;
            config.minimumFrameInterval = CMTimeMake(1, static_cast<int32_t>(fps));
            config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
            config.showsCursor = YES;
            config.capturesAudio = NO;
            // One more than the frames in flight, with the one kept for a repeated keyframe.
            config.queueDepth = 6;

            auto *delegate = [[NectarLinkScreenStreamDelegate alloc] init];
            delegate.capture = capture;
            SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:delegate];
            dispatch_queue_t queue = dispatch_queue_create("com.nectarlink.pc_mirror_capture", DISPATCH_QUEUE_SERIAL);
            capture->queue = queue;
            capture->stream = stream;
            capture->delegate = delegate;

            NSError *addErr = nil;
            if (![stream addStreamOutput:delegate type:SCStreamOutputTypeScreen sampleHandlerQueue:queue error:&addErr]) {
                const char *msg = addErr ? addErr.localizedDescription.UTF8String : nullptr;
                write_err(err_buf, err_buf_len, msg ? msg : "can't read the screen from ScreenCaptureKit");
                capture->stopped.store(true, std::memory_order_release);
                delegate.capture = nullptr;
                capture->closeEncoder();
                delete capture;
                return nullptr;
            }

            __block NSError *startErr = nil;
            dispatch_semaphore_t startSem = dispatch_semaphore_create(0);
            [stream startCaptureWithCompletionHandler:^(NSError *err) {
                startErr = err;
                dispatch_semaphore_signal(startSem);
            }];
            const bool timedOut =
                dispatch_semaphore_wait(startSem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0;
            if (timedOut || startErr) {
                capture->stopped.store(true, std::memory_order_release);
                if (timedOut)
                    [stream stopCaptureWithCompletionHandler:^(NSError *err) { (void)err; }];
                const char *msg = startErr ? startErr.localizedDescription.UTF8String : nullptr;
                write_err(
                    err_buf,
                    err_buf_len,
                    timedOut ? "timed out starting the screen capture" : (msg ? msg : "can't start the screen capture"));
                dispatch_sync(queue, ^{});
                delegate.capture = nullptr;
                capture->closeEncoder();
                delete capture;
                return nullptr;
            }
            return capture;
        }
    }
    write_err(err_buf, err_buf_len, "sharing the screen needs macOS 13 or newer");
    return nullptr;
}

void mac_screen_capture_set_bitrate(void *raw_handle, uint32_t bitrate)
{
    auto *capture = static_cast<MacScreenCapture *>(raw_handle);
    if (!capture || !capture->queue)
        return;
    dispatch_async(capture->queue, ^{
        if (!capture->stopped.load(std::memory_order_acquire))
            capture->setBitrate(bitrate);
    });
}

// The next frame is a keyframe; when the screen is still, the last picture
// comes again as one.
void mac_screen_capture_keyframe(void *raw_handle)
{
    auto *capture = static_cast<MacScreenCapture *>(raw_handle);
    if (!capture || !capture->queue)
        return;
    capture->forceKeyframe.store(true, std::memory_order_release);
    dispatch_async(capture->queue, ^{
        if (!capture->stopped.load(std::memory_order_acquire)
            && capture->forceKeyframe.load(std::memory_order_acquire))
            capture->repeatLastIfIdle();
    });
}

// Stops the capture and frees it. No callback runs after this returns.
void mac_screen_capture_stop(void *raw_handle)
{
    auto *capture = static_cast<MacScreenCapture *>(raw_handle);
    if (!capture)
        return;
    const bool alreadyStopped = capture->stopped.exchange(true, std::memory_order_acq_rel);
    if (@available(macOS 13.0, *)) {
        @autoreleasepool {
            if (!alreadyStopped && capture->stream) {
                dispatch_semaphore_t stopSem = dispatch_semaphore_create(0);
                [capture->stream stopCaptureWithCompletionHandler:^(NSError *err) {
                    (void)err;
                    dispatch_semaphore_signal(stopSem);
                }];
                dispatch_semaphore_wait(stopSem, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
            }
            // Let a frame already on the queue finish before the encoder goes.
            if (capture->queue)
                dispatch_sync(capture->queue, ^{});
            if (capture->delegate)
                ((NectarLinkScreenStreamDelegate *)capture->delegate).capture = nullptr;
            capture->stream = nil;
            capture->delegate = nil;
        }
    }
    // Waits for frames still in the encoder: their callback sees `stopped`.
    capture->closeEncoder();
    delete capture;
}

} // extern "C"
