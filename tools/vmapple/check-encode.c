// Run inside macOS. See crates/vmapple/README.md for the build command.
#include <VideoToolbox/VideoToolbox.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum { width = 1920, height = 1080, frames = 60, band = 64 };

static void check(OSStatus status, const char *operation)
{
    if (status) {
        fprintf(stderr, "%s failed (%d)\n", operation, (int)status);
        exit(1);
    }
}

static CFDictionaryRef requireHardware(CFStringRef key)
{
    const void *keys[] = { key };
    const void *values[] = { kCFBooleanTrue };
    return CFDictionaryCreate(NULL, keys, values, 1,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
}

static void verifyHardware(VTSessionRef session, CFStringRef key)
{
    CFTypeRef hw = NULL;
    check(VTSessionCopyProperty(session, key, NULL, &hw), "query hardware");
    check(hw != kCFBooleanTrue, "software codec selected");
    CFRelease(hw);
}

struct test {
    VTDecompressionSessionRef decoder;
    int encoded, decoded;
    size_t bytes, largest;
};

// A moving bright stripe on a dark background tests the contents and timing
// of each frame without depending on the exact output of a lossy codec.
static int stripe(int frame) { return frame % (width / band) * band; }

static void decoded(void *context, void *source, OSStatus status,
                    VTDecodeInfoFlags flags, CVImageBufferRef image,
                    CMTime pts, CMTime duration)
{
    struct test *test = context;
    check(status, "decode callback");
    check(!image || (flags & kVTDecodeInfo_FrameDropped), "missing decoded frame");
    check(CMTimeCompare(pts, CMTimeMake(test->decoded, 30)), "unexpected timestamp");
    check(CVPixelBufferLockBaseAddress(image, kCVPixelBufferLock_ReadOnly), "lock decoded");
    const UInt8 *row = CVPixelBufferGetBaseAddressOfPlane(image, 0);
    check(!row || CVPixelBufferGetWidthOfPlane(image, 0) != width ||
          CVPixelBufferGetHeightOfPlane(image, 0) != height, "luma plane");
    row += (height / 2) * CVPixelBufferGetBytesPerRowOfPlane(image, 0);
    for (int x = band / 2; x < width; x += band)
        check((row[x] > 128) != (x == stripe(test->decoded) + band / 2), "wrong stripe");
    CVPixelBufferUnlockBaseAddress(image, kCVPixelBufferLock_ReadOnly);
    test->decoded++;
}

static void encoded(void *context, void *source, OSStatus status,
                    VTEncodeInfoFlags flags, CMSampleBufferRef sample)
{
    struct test *test = context;
    check(status, "encode callback");
    check(!sample || (flags & kVTEncodeInfo_FrameDropped), "missing encoded frame");
    if (!test->decoder) {
        VTDecompressionOutputCallbackRecord cb = {decoded, test};
        CFDictionaryRef spec = requireHardware(
            kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder);
        check(VTDecompressionSessionCreate(NULL, CMSampleBufferGetFormatDescription(sample),
                                            spec, NULL, &cb, &test->decoder), "create hardware decoder");
        CFRelease(spec);
        verifyHardware(test->decoder, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder);
    }
    size_t bytes = CMSampleBufferGetTotalSampleSize(sample);
    check(!bytes, "empty sample");
    test->bytes += bytes;
    if (bytes > test->largest) test->largest = bytes;
    test->encoded++;
    check(VTDecompressionSessionDecodeFrame(test->decoder, sample, 0, NULL, NULL), "decode");
}

static void run(CMVideoCodecType codec, const char *name)
{
    struct test test = {0};
    VTCompressionSessionRef encoder;
    CFDictionaryRef spec = requireHardware(
        kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder);
    check(VTCompressionSessionCreate(NULL, width, height, codec, spec, NULL, NULL,
                                     encoded, &test, &encoder), "create hardware encoder");
    CFRelease(spec);
    check(VTSessionSetProperty(encoder, kVTCompressionPropertyKey_AllowFrameReordering,
                               kCFBooleanFalse), "disable reordering");
    check(VTCompressionSessionPrepareToEncodeFrames(encoder), "prepare");
    verifyHardware(encoder, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder);

    CFDictionaryRef empty = CFDictionaryCreate(NULL, NULL, NULL, 0,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    const void *attrs[] = { kCVPixelBufferIOSurfacePropertiesKey };
    const void *props[] = { empty };
    CFDictionaryRef config = CFDictionaryCreate(NULL, attrs, props, 1,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    for (int i = 0; i < frames; i++) {
        CVPixelBufferRef image;
        check(CVPixelBufferCreate(NULL, width, height,
                                  kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                                  config, &image), "create NV12 IOSurface");
        check(CVPixelBufferLockBaseAddress(image, 0), "lock input");
        for (int p = 0; p < 2; p++) {
            UInt8 *row = CVPixelBufferGetBaseAddressOfPlane(image, p);
            for (int y = 0; y < CVPixelBufferGetHeightOfPlane(image, p); y++) {
                if (p) {
                    memset(row, 128, width);
                } else {
                    // Texture makes keyframes larger than a single 16 KiB reply.
                    for (int x = 0; x < width; x++)
                        row[x] = 16 + ((x * y + i) & 63);
                    memset(row + stripe(i), 220, band);
                }
                row += CVPixelBufferGetBytesPerRowOfPlane(image, p);
            }
        }
        CVPixelBufferUnlockBaseAddress(image, 0);
        check(VTCompressionSessionEncodeFrame(encoder, image, CMTimeMake(i, 30),
                                              CMTimeMake(1, 30), NULL, NULL, NULL), "encode");
        CVPixelBufferRelease(image);
    }
    CFRelease(config);
    CFRelease(empty);
    check(VTCompressionSessionCompleteFrames(encoder, kCMTimeInvalid), "flush encoder");
    VTCompressionSessionInvalidate(encoder);
    CFRelease(encoder);
    check(test.encoded != frames || test.largest <= 16384, "incomplete bitstream or no fragmented sample");
    check(VTDecompressionSessionFinishDelayedFrames(test.decoder), "flush decoder");
    check(VTDecompressionSessionWaitForAsynchronousFrames(test.decoder), "wait for decoder");
    VTDecompressionSessionInvalidate(test.decoder);
    CFRelease(test.decoder);
    check(test.decoded != frames, "incomplete decode");
    printf("%s hardware round trip: %d encoded, %zu bytes, largest %zu, %d verified\n",
           name, test.encoded, test.bytes, test.largest, test.decoded);
}

int main(void)
{
    run(kCMVideoCodecType_H264, "H.264");
    run(kCMVideoCodecType_HEVC, "HEVC");
}
