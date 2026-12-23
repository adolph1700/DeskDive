#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Vision/Vision.h>
#include <math.h>
#include <stdbool.h>

typedef bool (*DDTextLine)(void *, const char *, size_t, float, double, double, double, double);

static bool recognize(VNImageRequestHandler *handler, bool accurate, void *context, DDTextLine line) {
    VNRecognizeTextRequest *request = [VNRecognizeTextRequest new];
    request.recognitionLevel = accurate ? VNRequestTextRecognitionLevelAccurate
                                        : VNRequestTextRecognitionLevelFast;
    request.usesLanguageCorrection = NO;
    if (![handler performRequests:@[request] error:NULL]) return false;
    for (VNRecognizedTextObservation *observation in request.results) {
        VNRecognizedText *candidate = [observation topCandidates:1].firstObject;
        NSString *text = candidate.string;
        const char *utf8 = text.UTF8String;
        CGRect bounds = observation.boundingBox;
        if (utf8 && !line(context, utf8, [text lengthOfBytesUsingEncoding:NSUTF8StringEncoding],
                           candidate.confidence, CGRectGetMinX(bounds), 1.0 - CGRectGetMaxY(bounds),
                           CGRectGetWidth(bounds), CGRectGetHeight(bounds))) break;
    }
    return true;
}

// Recognize only the supplied viewport. The callback consumes borrowed UTF-8
// synchronously and returns false when the response budget has been reached.
bool dd_recognize_text(const uint8_t *jpeg, size_t length, bool accurate, void *context,
                       DDTextLine line) {
    @autoreleasepool {
        NSData *data = [NSData dataWithBytesNoCopy:(void *)jpeg length:length freeWhenDone:NO];
        VNImageRequestHandler *handler = [[VNImageRequestHandler alloc] initWithData:data options:@{}];
        return recognize(handler, accurate, context, line);
    }
}

static CGImageRef copy_bounded_view(CGImageRef window) {
    size_t width = CGImageGetWidth(window);
    size_t height = CGImageGetHeight(window);
    // Cap work for Accurate OCR even when the capture came from a Retina display.
    double scale = fmin(1280.0 / width, 960.0 / height);
    if (scale >= 1.0) return CGImageRetain(window);
    size_t scaledWidth = (size_t)fmax(1.0, round(width * scale));
    size_t scaledHeight = (size_t)fmax(1.0, round(height * scale));
    CGColorSpaceRef colorSpace = CGColorSpaceCreateDeviceRGB();
    if (!colorSpace) return NULL;
    CGContextRef bitmap = CGBitmapContextCreate(NULL, scaledWidth, scaledHeight, 8, 0, colorSpace,
                                                kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast);
    CGColorSpaceRelease(colorSpace);
    if (!bitmap) return NULL;
    CGContextSetInterpolationQuality(bitmap, kCGInterpolationMedium);
    CGContextDrawImage(bitmap, CGRectMake(0, 0, scaledWidth, scaledHeight), window);
    CGImageRef scaled = CGBitmapContextCreateImage(bitmap);
    CGContextRelease(bitmap);
    return scaled;
}

bool dd_recognize_window_rgba(const uint8_t *rgba, size_t length, size_t width, size_t height,
                              size_t left, size_t top, size_t cropWidth, size_t cropHeight,
                              void *context, DDTextLine line) {
    if (!width || !height || width > SIZE_MAX / 4 / height || length < width * height * 4 ||
        left > width || top > height || !cropWidth || !cropHeight ||
        cropWidth > width - left || cropHeight > height - top) {
        return false;
    }
    @autoreleasepool {
        // The caller retains the pixel buffer for this synchronous request.
        NSData *data = [NSData dataWithBytesNoCopy:(void *)rgba length:length freeWhenDone:NO];
        CGDataProviderRef provider = CGDataProviderCreateWithCFData((__bridge CFDataRef)data);
        CGColorSpaceRef colorSpace = CGColorSpaceCreateDeviceRGB();
        CGImageRef image = provider && colorSpace
            ? CGImageCreate(width, height, 8, 32, width * 4, colorSpace,
                            kCGBitmapByteOrder32Big | kCGImageAlphaLast, provider,
                            NULL, false, kCGRenderingIntentDefault)
            : NULL;
        if (provider) CGDataProviderRelease(provider);
        if (colorSpace) CGColorSpaceRelease(colorSpace);
        if (!image) return false;
        CGImageRef window = CGImageCreateWithImageInRect(image, CGRectMake(left, top, cropWidth, cropHeight));
        CGImageRelease(image);
        if (!window) return false;
        CGImageRef sampled = copy_bounded_view(window);
        CGImageRelease(window);
        if (!sampled) return false;
        VNImageRequestHandler *handler = [[VNImageRequestHandler alloc] initWithCGImage:sampled options:@{}];
        bool ok = recognize(handler, true, context, line);
        CGImageRelease(sampled);
        return ok;
    }
}
