#include <CoreFoundation/CoreFoundation.h>
#include <CoreMedia/CoreMedia.h>
#include <CoreVideo/CoreVideo.h>
#include <VideoToolbox/VideoToolbox.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define SAV_MAX_INPUT (16u * 1024u * 1024u)
#define SAV_MAX_OUTPUT (64u * 1024u * 1024u)
#define SAV_MAX_PARAMETER 65536u
#define SAV_BAD_INPUT (-10001)
#define SAV_ALLOCATION_FAILED (-10002)
#define SAV_BAD_FRAME (-10003)

typedef struct {
  VTDecompressionSessionRef session;
  CMVideoFormatDescriptionRef format;
  uint8_t *sps, *pps;
  size_t sps_len, pps_len;
  uint8_t *output;
  size_t output_len, output_capacity;
  uint16_t width, height;
  int error;
} Decoder;

static void reset_session(Decoder *d) {
  if (d->session) {
    VTDecompressionSessionWaitForAsynchronousFrames(d->session);
    VTDecompressionSessionInvalidate(d->session);
    CFRelease(d->session);
    d->session = NULL;
  }
  if (d->format) {
    CFRelease(d->format);
    d->format = NULL;
  }
}
void *sav_new(void) { return calloc(1, sizeof(Decoder)); }
void sav_free(void *p) {
  Decoder *d = p;
  if (!d)
    return;
  reset_session(d);
  free(d->sps);
  free(d->pps);
  free(d);
}

static void callback(void *ref, void *source, OSStatus status,
                     VTDecodeInfoFlags flags, CVImageBufferRef image,
                     CMTime pts, CMTime duration) {
  (void)source;
  (void)flags;
  (void)pts;
  (void)duration;
  Decoder *d = ref;
  if (status) {
    d->error = status;
    return;
  }
  if (!image)
    return;
  CVPixelBufferRef pb = (CVPixelBufferRef)image;
  if (!d->output || d->output_len ||
      CVPixelBufferGetPixelFormatType(pb) != kCVPixelFormatType_32BGRA ||
      CVPixelBufferGetWidth(pb) != d->width ||
      CVPixelBufferGetHeight(pb) != d->height ||
      CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly) !=
          kCVReturnSuccess) {
    d->error = SAV_BAD_FRAME;
    return;
  }
  size_t row = (size_t)d->width * 4, size = row * d->height;
  size_t stride = CVPixelBufferGetBytesPerRow(pb);
  uint8_t *base = CVPixelBufferGetBaseAddress(pb);
  if (!base || stride < row || size > SAV_MAX_OUTPUT || size > d->output_capacity) {
    d->error = SAV_BAD_FRAME;
    goto unlock;
  }
  for (size_t y = 0; y < d->height; y++) {
    memcpy(d->output + y * row, base + y * stride, row);
    for (size_t x = 3; x < row; x += 4)
      d->output[y * row + x] = 255;
  }
  d->output_len = size;
unlock:
  CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
}

static int set_parameter(uint8_t **dest, size_t *destlen, const uint8_t *data,
                         size_t len) {
  if (!len || len > SAV_MAX_PARAMETER)
    return SAV_BAD_INPUT;
  if (*destlen == len && *dest && !memcmp(*dest, data, len))
    return 0;
  uint8_t *p = malloc(len);
  if (!p)
    return SAV_ALLOCATION_FAILED;
  memcpy(p, data, len);
  free(*dest);
  *dest = p;
  *destlen = len;
  return 1;
}
int sav_is_hardware(const void *ptr);

static int make_session(Decoder *d) {
  const uint8_t *sets[] = {d->sps, d->pps};
  size_t lengths[] = {d->sps_len, d->pps_len};
  OSStatus s = CMVideoFormatDescriptionCreateFromH264ParameterSets(
      kCFAllocatorDefault, 2, sets, lengths, 4, &d->format);
  if (s)
    return s;
  CMVideoDimensions dims = CMVideoFormatDescriptionGetDimensions(d->format);
  if (dims.width != d->width || dims.height != d->height) {
    reset_session(d);
    return SAV_BAD_FRAME;
  }
  int32_t pixel = kCVPixelFormatType_32BGRA;
  CFNumberRef n =
      CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &pixel);
  if (!n) {
    reset_session(d);
    return SAV_ALLOCATION_FAILED;
  }
  const void *keys[] = {kCVPixelBufferPixelFormatTypeKey};
  const void *values[] = {n};
  CFDictionaryRef attrs = CFDictionaryCreate(kCFAllocatorDefault, keys, values,
                                             1, &kCFTypeDictionaryKeyCallBacks,
                                             &kCFTypeDictionaryValueCallBacks);
  CFRelease(n);
  if (!attrs) {
    reset_session(d);
    return SAV_ALLOCATION_FAILED;
  }
  VTDecompressionOutputCallbackRecord record = {callback, d};
  // Enable, rather than require, acceleration so a busy decoder can fall back.
  CFDictionaryRef spec = NULL;
  if (__builtin_available(macOS 10.9, iOS 17.0, tvOS 17.0, visionOS 1.0, *)) {
    const void *key = kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder;
    const void *enabled = kCFBooleanTrue;
    spec = CFDictionaryCreate(kCFAllocatorDefault, &key, &enabled, 1,
                              &kCFTypeDictionaryKeyCallBacks,
                              &kCFTypeDictionaryValueCallBacks);
  }
  s = VTDecompressionSessionCreate(kCFAllocatorDefault, d->format, spec, attrs,
                                   &record, &d->session);
  if (spec)
    CFRelease(spec);
  CFRelease(attrs);
  if (s) {
    reset_session(d);
    return s;
  }
  if (getenv("SCRCTL_SPICE_VIDEO_TRACE")) {
    int hw = sav_is_hardware(d);
    fprintf(stderr, "SPICE H264 %ux%u VideoToolbox hardware=%s\n",
            (unsigned)d->width, (unsigned)d->height,
            hw < 0 ? "unknown" : (hw ? "yes" : "no"));
  }
  return 0;
}
static size_t start_code(const uint8_t *p, size_t len, size_t from,
                         size_t *prefix) {
  for (size_t i = from; i + 3 <= len; i++) {
    if (p[i] == 0 && p[i + 1] == 0) {
      if (p[i + 2] == 1) {
        *prefix = 3;
        return i;
      }
      if (i + 4 <= len && p[i + 2] == 0 && p[i + 3] == 1) {
        *prefix = 4;
        return i;
      }
    }
  }
  return len;
}
int sav_decode(void *ptr, const uint8_t *data, size_t len, uint16_t width,
               uint16_t height, uint8_t *out, size_t capacity, size_t *outlen) {
  Decoder *d = ptr;
  *outlen = 0;
  if (!d || !data || !len || len > SAV_MAX_INPUT || !width || !height ||
      (size_t)width * height * 4 > SAV_MAX_OUTPUT ||
      capacity < (size_t)width * height * 4)
    return SAV_BAD_INPUT;
  if (d->width != width || d->height != height) {
    reset_session(d);
    d->width = width;
    d->height = height;
  }
  size_t prefix = 0, pos = start_code(data, len, 0, &prefix);
  if (pos != 0)
    return SAV_BAD_INPUT;
  uint8_t *avcc = malloc(len * 2);
  if (!avcc)
    return SAV_ALLOCATION_FAILED;
  size_t used = 0;
  int has_slice = 0, result = 0;
  while (pos < len) {
    size_t begin = pos + prefix, nextprefix = 0;
    size_t next = start_code(data, len, begin, &nextprefix);
    size_t end = next;
    while (end > begin && data[end - 1] == 0)
      end--;
    size_t n = end - begin;
    if (!n || n > UINT32_MAX || used + 4 + n > len * 2) {
      result = SAV_BAD_INPUT;
      goto done;
    }
    unsigned type = data[begin] & 31;
    if (type == 7 || type == 8) {
      int r = type == 7 ? set_parameter(&d->sps, &d->sps_len, data + begin, n)
                        : set_parameter(&d->pps, &d->pps_len, data + begin, n);
      if (r < 0) {
        result = r;
        goto done;
      }
      if (r)
        reset_session(d);
    }
    if (type == 1 || type == 5)
      has_slice = 1;
    avcc[used++] = (uint8_t)(n >> 24);
    avcc[used++] = (uint8_t)(n >> 16);
    avcc[used++] = (uint8_t)(n >> 8);
    avcc[used++] = (uint8_t)n;
    memcpy(avcc + used, data + begin, n);
    used += n;
    pos = next;
    prefix = nextprefix;
  }
  if (!has_slice)
    goto done;
  if (!d->sps || !d->pps) {
    result = SAV_BAD_INPUT;
    goto done;
  }
  if (!d->session && (result = make_session(d)))
    goto done;
  CMBlockBufferRef block = NULL;
  CMSampleBufferRef sample = NULL;
  OSStatus s = CMBlockBufferCreateWithMemoryBlock(kCFAllocatorDefault, NULL,
                                                  used, kCFAllocatorDefault,
                                                  NULL, 0, used, 0, &block);
  if (!s)
    s = CMBlockBufferReplaceDataBytes(avcc, block, 0, used);
  if (!s)
    s = CMSampleBufferCreateReady(kCFAllocatorDefault, block, d->format, 1, 0,
                                  NULL, 1, &used, &sample);
  d->error = 0;
  d->output = out;
  d->output_capacity = capacity;
  d->output_len = 0;
  if (!s) {
    VTDecodeFrameFlags flags = out ? 0 : kVTDecodeFrame_DoNotOutputFrame;
    s = VTDecompressionSessionDecodeFrame(d->session, sample, flags, NULL, NULL);
    OSStatus wait_status =
        VTDecompressionSessionWaitForAsynchronousFrames(d->session);
    if (!s)
      s = wait_status;
    // Invalidate on failure so no callback can outlive the caller's buffer.
    if (wait_status)
      reset_session(d);
  }
  if (sample)
    CFRelease(sample);
  if (block)
    CFRelease(block);
  if (s || d->error)
    result = s ? s : d->error;
  else
    *outlen = d->output_len;
  d->output = NULL;
  d->output_capacity = 0;
  d->output_len = 0;
done:
  free(avcc);
  return result;
}
int sav_is_hardware(const void *ptr) {
  const Decoder *d = ptr;
  if (!d || !d->session)
    return -1;
  if (__builtin_available(macOS 10.9, iOS 17.0, tvOS 17.0, visionOS 1.0, *)) {
    CFTypeRef value = NULL;
    OSStatus s = VTSessionCopyProperty(
        d->session,
        kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
        kCFAllocatorDefault, &value);
    if (s || !value)
      return -1;
    int result = CFGetTypeID(value) == CFBooleanGetTypeID()
                     ? (CFBooleanGetValue(value) ? 1 : 0)
                     : -1;
    CFRelease(value);
    return result;
  }
  return -1;
}
