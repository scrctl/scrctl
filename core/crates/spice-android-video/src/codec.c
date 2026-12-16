// Android API 26. Request linear YUV420 output and check the reported
// layout before reading any bytes. Do not guess vendor-specific tiling.
#include <android/log.h>
#if defined(__aarch64__)
#include <arm_neon.h>
#endif
#include <dlfcn.h>
#include <media/NdkMediaCodec.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
  AMediaCodec *codec;
  int32_t stride, rows, color, left, top;
  int32_t width, height;
  uint64_t sequence;
  int standard, full_range;
  bool started;
} Avc;

void scr_avc_free(Avc *d) {
  if (!d)
    return;
  if (d->codec) {
    if (d->started)
      AMediaCodec_stop(d->codec);
    AMediaCodec_delete(d->codec);
  }

  free(d);
}

static void log_component(Avc *d) {
  // getName was added in API 28. No hard dependency on newer symbols.
  media_status_t (*get_name)(AMediaCodec *, char **) =
      dlsym(RTLD_DEFAULT, "AMediaCodec_getName");
  void (*release_name)(AMediaCodec *, char *) =
      dlsym(RTLD_DEFAULT, "AMediaCodec_releaseName");
  char *name = NULL;
  if (get_name && release_name && get_name(d->codec, &name) == AMEDIA_OK &&
      name) {
    __android_log_print(ANDROID_LOG_INFO, "ScrctlSpice",
                        "AVC %dx%d component=%s", d->width, d->height, name);
    release_name(d->codec, name);
  }
}

Avc *scr_avc_new(uint16_t width, uint16_t height, const uint8_t *sps, size_t ns,
                 const uint8_t *pps, size_t np) {
  Avc *d = calloc(1, sizeof(Avc));
  if (!d)
    return NULL;
  d->width = width;
  d->height = height;
  d->codec = AMediaCodec_createDecoderByType("video/avc");
  if (!d->codec)
    goto fail;
  AMediaFormat *fmt = AMediaFormat_new();
  if (!fmt)
    goto fail;
  AMediaFormat_setString(fmt, "mime", "video/avc");
  AMediaFormat_setInt32(fmt, "width", width);
  AMediaFormat_setInt32(fmt, "height", height);
  AMediaFormat_setInt32(fmt, "color-format", 21);
  AMediaFormat_setInt32(fmt, "low-latency", 1);
  AMediaFormat_setInt32(fmt, "priority", 0);
  AMediaFormat_setBuffer(fmt, "csd-0", sps, ns);
  AMediaFormat_setBuffer(fmt, "csd-1", pps, np);
  media_status_t status = AMediaCodec_configure(d->codec, fmt, NULL, NULL, 0);
  AMediaFormat_delete(fmt);
  if (status != AMEDIA_OK || AMediaCodec_start(d->codec) != AMEDIA_OK)
    goto fail;
  d->started = true;
  log_component(d);
  return d;
fail:
  scr_avc_free(d);
  return NULL;
}

static bool layout(Avc *d, AMediaFormat *fmt) {
  int32_t w = 0, h = 0, range = 0;
  if (!AMediaFormat_getInt32(fmt, "width", &w) ||
      !AMediaFormat_getInt32(fmt, "height", &h) ||
      !AMediaFormat_getInt32(fmt, "color-format", &d->color) ||
      (d->color != 19 && d->color != 21) || w <= 0 || h <= 0 || w > 32768 ||
      h > 32768)
    return false;
  d->stride = w;
  d->rows = h;
  AMediaFormat_getInt32(fmt, "stride", &d->stride);
  AMediaFormat_getInt32(fmt, "slice-height", &d->rows);
  if (!d->rows)
    d->rows = h;
  if (d->stride < w || d->rows < h || d->stride > 32768 || d->rows > 32768 ||
      (d->stride & 1) || (d->rows & 1))
    return false;
  int32_t l = 0, t = 0, r = w - 1, b = h - 1;
  bool (*rect)(AMediaFormat *, const char *, int32_t *, int32_t *, int32_t *,
               int32_t *) = dlsym(RTLD_DEFAULT, "AMediaFormat_getRect");
  if (rect)
    rect(fmt, "crop", &l, &t, &r, &b);
  if (l < 0 || t < 0 || r >= w || b >= h || (int64_t)r + 1 - l != d->width ||
      (int64_t)b + 1 - t != d->height)
    return false;
  d->left = l;
  d->top = t;
  AMediaFormat_getInt32(fmt, "color-standard", &d->standard);
  AMediaFormat_getInt32(fmt, "color-range", &range);
  d->full_range = range == 1;
  return true;
}

#if defined(__aarch64__)
// Use the same signed Q8 matrix and rounding as the scalar tail. Intermediate
// sums can exceed 16 bits, including for legal-range saturated colours.
static inline uint8x8_t pack8(int32x4_t lo, int32x4_t hi) {
  return vqmovun_s16(vcombine_s16(vrshrn_n_s32(lo, 8), vrshrn_n_s32(hi, 8)));
}
static inline void pixels8(uint8_t *out, const uint8_t *yp, int16x8_t u,
                           int16x8_t v, int bias, int cy, int rv, int gu,
                           int gv, int bu) {
  int16x8_t y = vreinterpretq_s16_u16(vsubl_u8(vld1_u8(yp), vdup_n_u8(bias)));
  int32x4_t yl = vmull_n_s16(vget_low_s16(y), cy);
  int32x4_t yh = vmull_high_n_s16(y, cy);
  uint8x8x4_t bgra;
  bgra.val[0] =
      pack8(vmlal_n_s16(yl, vget_low_s16(u), bu), vmlal_high_n_s16(yh, u, bu));
  bgra.val[1] = pack8(
      vmlsl_n_s16(vmlsl_n_s16(yl, vget_low_s16(u), gu), vget_low_s16(v), gv),
      vmlsl_high_n_s16(vmlsl_high_n_s16(yh, u, gu), v, gv));
  bgra.val[2] =
      pack8(vmlal_n_s16(yl, vget_low_s16(v), rv), vmlal_high_n_s16(yh, v, rv));
  bgra.val[3] = vdup_n_u8(255);
  vst4_u8(out, bgra);
}

// 4:2:0 shares chroma across a 2x2 block. Compute the three signed
// corrections once, then add luminance for both rows before rounding.
static inline void pair8(uint8_t *out, const uint8_t *yp, int stride, int pitch,
                         int16x4_t u, int16x4_t v, int bias, int cy, int rv,
                         int gu, int gv, int bu) {
  int32x4_t b = vmull_n_s16(u, bu);
  int32x4_t g = vmlsl_n_s16(vmull_n_s16(u, -gu), v, gv);
  int32x4_t r = vmull_n_s16(v, rv);
  for (int i = 0; i < 2; ++i) {
    int16x8_t y = vreinterpretq_s16_u16(
        vsubl_u8(vld1_u8(yp + i * stride), vdup_n_u8(bias)));
    int32x4_t lo = vmull_n_s16(vget_low_s16(y), cy);
    int32x4_t hi = vmull_high_n_s16(y, cy);
    uint8x8x4_t pixels;
    pixels.val[0] = pack8(vaddq_s32(lo, vzip1q_s32(b, b)),
                          vaddq_s32(hi, vzip2q_s32(b, b)));
    pixels.val[1] = pack8(vaddq_s32(lo, vzip1q_s32(g, g)),
                          vaddq_s32(hi, vzip2q_s32(g, g)));
    pixels.val[2] = pack8(vaddq_s32(lo, vzip1q_s32(r, r)),
                          vaddq_s32(hi, vzip2q_s32(r, r)));
    pixels.val[3] = vdup_n_u8(255);
    vst4_u8(out + i * pitch, pixels);
  }
}
#endif

static uint8_t clamp(int v) { return (uint8_t)(v < 0 ? 0 : v > 255 ? 255 : v); }
static bool convert(const Avc *d, const uint8_t *src, size_t bytes,
                    uint8_t *out) {
  size_t plane = (size_t)d->stride * d->rows;
  if (!src || !plane || plane + plane / 2 > bytes)
    return false;
  int step = d->color == 21 ? 2 : 1;
  int chroma_stride = d->stride / 2 * step;
  const uint8_t *u = src + plane, *v = u + (step == 2 ? 1 : plane / 4);
  // BT.709 (standard 1) or BT.601. Range 1 is full, default to limited.
  int hd = d->standard == 1, full = d->full_range;
  int cy = full ? 256 : 298;
  int rv = full ? (hd ? 403 : 359) : (hd ? 459 : 409);
  int gu = full ? (hd ? 48 : 88) : (hd ? 55 : 100);
  int gv = full ? (hd ? 120 : 183) : (hd ? 136 : 208);
  int bu = full ? (hd ? 475 : 454) : (hd ? 541 : 516);
  for (int row = d->top; row < d->top + d->height; row++) {
    const uint8_t *yp = src + row * d->stride;
    const uint8_t *up = u + (row / 2) * chroma_stride;
    const uint8_t *vp = v + (row / 2) * chroma_stride;
    int x = d->left;
#if defined(__aarch64__)
    bool pair = !(row & 1) && row + 1 < d->top + d->height &&
                !(x & 1) && d->width % 16 == 0;
    if (!(x & 1)) {
      for (; x + 16 <= d->left + d->width; x += 16) {
        uint8x8x2_t uv;
        if (step == 2)
          uv = vld2_u8(up + x);
        else {
          uv.val[0] = vld1_u8(up + x / 2);
          uv.val[1] = vld1_u8(vp + x / 2);
        }
        int16x8_t cb =
            vreinterpretq_s16_u16(vsubl_u8(uv.val[0], vdup_n_u8(128)));
        int16x8_t cr =
            vreinterpretq_s16_u16(vsubl_u8(uv.val[1], vdup_n_u8(128)));
        if (pair) {
          pair8(out, yp + x, d->stride, d->width * 4, vget_low_s16(cb),
                vget_low_s16(cr), full ? 0 : 16, cy, rv, gu, gv, bu);
          pair8(out + 32, yp + x + 8, d->stride, d->width * 4, vget_high_s16(cb),
                vget_high_s16(cr), full ? 0 : 16, cy, rv, gu, gv, bu);
        } else {
          pixels8(out, yp + x, vzip1q_s16(cb, cb), vzip1q_s16(cr, cr),
                  full ? 0 : 16, cy, rv, gu, gv, bu);
          pixels8(out + 32, yp + x + 8, vzip2q_s16(cb, cb), vzip2q_s16(cr, cr),
                  full ? 0 : 16, cy, rv, gu, gv, bu);
        }
        out += 64;
      }
    }
    if (pair) {
      ++row;
      out += d->width * 4;
    }
#endif
    for (; x < d->left + d->width; x++) {
      int l = (yp[x] - (full ? 0 : 16)) * cy + 128;
      int cb = up[(x / 2) * step] - 128, cr = vp[(x / 2) * step] - 128;
      *out++ = clamp((l + bu * cb) >> 8);
      *out++ = clamp((l - gu * cb - gv * cr) >> 8);
      *out++ = clamp((l + rv * cr) >> 8);
      *out++ = 255;
    }
  }
  return true;
}

// One low-latency access unit in display order. Return 0 while priming,
// 1 for BGRA output, 2 for a consumed hidden picture, or a negative error.
// Bound every dequeue so a stalled stream cannot block forever.
int scr_avc_frame(Avc *d, const uint8_t *data, size_t len, uint8_t *out,
                  size_t capacity) {
  if (!d || !data || !len ||
      capacity != (size_t)d->width * d->height * 4)
    return -1;
  ssize_t in = AMediaCodec_dequeueInputBuffer(d->codec, 40000);
  if (in < 0)
    return -2;
  size_t available = 0;
  uint8_t *buf = AMediaCodec_getInputBuffer(d->codec, in, &available);
  if (!buf || len > available)
    return -3;
  memcpy(buf, data, len);
  if (AMediaCodec_queueInputBuffer(d->codec, in, 0, len, ++d->sequence * 33333,
                                   0) != AMEDIA_OK)
    return -4;
  for (int i = 0; i < 5; i++) {
    AMediaCodecBufferInfo info = {0};
    ssize_t idx = AMediaCodec_dequeueOutputBuffer(
        d->codec, &info, d->sequence == 1 ? 200000 : 40000);
    if (idx == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED) {
      AMediaFormat *fmt = AMediaCodec_getOutputFormat(d->codec);
      if (!fmt)
        return -5;
      bool valid = layout(d, fmt);
      AMediaFormat_delete(fmt);
      if (!valid)
        return -6;
      continue;
    }
    if (idx == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED)
      continue;
    if (idx == AMEDIACODEC_INFO_TRY_AGAIN_LATER)
      return 0;
    if (idx < 0)
      return -7;
    // Consume hidden reference pictures without a linear YUV readback.
    if (!out)
      return AMediaCodec_releaseOutputBuffer(d->codec, idx, false) == AMEDIA_OK
                 ? 2
                 : -8;
    size_t size = 0;
    const uint8_t *base = AMediaCodec_getOutputBuffer(d->codec, idx, &size);
    bool ok = base && info.offset >= 0 && info.size > 0 &&
              (size_t)info.offset <= size &&
              (size_t)info.size <= size - (size_t)info.offset &&
              convert(d, base + info.offset, (size_t)info.size, out);
    if (AMediaCodec_releaseOutputBuffer(d->codec, idx, false) != AMEDIA_OK)
      return -8;
    return ok ? 1 : -9;
  }
  return -10;
}
