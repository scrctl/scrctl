#pragma once
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef struct {uint32_t tile; int16_t coeff[66];} ScrctlDctJob;
// Per-registration callbacks are serialized on the decoder side; synchronize separately
// with UI rendering. begin..end holds exclusive mapped framebuffer ownership.
// False/failure is 0. finish must quiesce all submitted work even on failure.
// submit receives borrowed jobs: copy before returning, no references to Core memory.
// Full-desktop rectangles only. Unique tiles; tile = y * ceil(width/8) + x.
// coeff holds wrapped dequantised Y[64] in natural order then Cb and Cr DC.
// On successful end Core has written a complete coherent BGRA frame to begin's buffer.
// publish follows end only when that image describes the final framebuffer for seq.
typedef struct {
 uint8_t* (*begin)(void*,uint32_t,uint32_t);
 uint8_t (*submit)(void*,const ScrctlDctJob*,uint32_t);
 uint8_t (*finish)(void*);
 void (*end)(void*,uint8_t valid);
 void (*publish)(void*,uint64_t sequence);
 void (*destroy)(void*);
} ScrctlDctCallbacks;
// Ownership of ctx passes only on nonzero token. setDctBackend(token) consumes it.
// If never attached, call discard; discard after consumption is a no-op.
uint64_t scrctl_dct_register(void* ctx,const ScrctlDctCallbacks* callbacks);
// Separate entry point keeps the original callback table and Metal ABI intact.
// Signed AC bytes use natural order. Ignore ac[0], use the full DC predictor.
// Multiply by quant_y[64] with signed 16-bit wrapping. Chroma is dequantised.
// Both arrays are borrowed for the duration of submit only.
typedef struct {
 uint32_t tile;
 int8_t ac[64];
 int16_t dc, reserved, chroma[2];
} ScrctlPackedDctJob;
typedef struct {
 uint8_t* (*begin)(void*,uint32_t,uint32_t);
 uint8_t (*submit)(void*,const ScrctlPackedDctJob*,uint32_t,const uint8_t* quant_y);
 uint8_t (*finish)(void*);
 void (*end)(void*,uint8_t valid);
 void (*publish)(void*,uint64_t sequence);
 void (*destroy)(void*);
} ScrctlPackedDctCallbacks;
uint64_t scrctl_dct_register_packed(void* ctx,const ScrctlPackedDctCallbacks* callbacks);
void scrctl_dct_discard(uint64_t token);
#ifdef __cplusplus
}
#endif
