//! Apple Adaptive DCT (encoding 1011 / 0x3F3) rectangle decoder.
//!
//! The wire format and decoder behaviour were reverse-engineered from
//! VNCKit's `VncCodecAppleAdaptiveDCT` (see
//! `var/research/screens-vnckit-deep.md`). A rectangle payload starts with a
//! big-endian `u32` message length followed by one of:
//!
//! * type 2: a 129-byte quantisation table update
//!   (`[2][64 B Y][64 B CbCr]`),
//! * type 0: a tile update with a command bitstream and a coefficient
//!   bitstream,
//! * type 1: incremental updates of type-0 DCT tiles (skip and refine).
//!
//! Type 0 encodes 8x8 tiles as YCbCr 4:2:0 DCT coefficients. Quantisation
//! tables and the framebuffer live in [`AdaptiveDctDecoder`], which callers
//! should keep for the whole session. The convenience
//! [`decode_apple_dct`] / [`decode_apple_dct_message`] functions decode a
//! single message into a fresh full-frame BGRA8888 buffer.
//!
//! Output is always tightly packed BGRA8888 (the same layout as
//! [`crate::Framebuffer`]); `pixel_format` must be a 32 bpp true-colour
//! format because Apple forces that format before enabling this encoding.

use rfb_proto::pixel_format::PixelFormat;

use crate::{DecodeError, Rect};

const TILE: usize = 8;
const TILE_PIXELS: usize = TILE * TILE;
const TILE_BYTES: usize = TILE_PIXELS * 4;
const MAX_MESSAGE_LENGTH: usize = 100_000_000;
const REPLAY_PAGE: usize = 256;
const MAX_CACHE_INDEX: u16 = 64_999;

/// Default luma quantisation table (`_vnc_adaptive_quality_default_quantisation_y`).
pub const DEFAULT_QUANT_Y: [u8; 64] = [
    0x10, 0x0b, 0x0b, 0x0e, 0x18, 0x16, 0x18, 0x21, 0x0b, 0x0c, 0x0b, 0x0b, 0x1a, 0x12, 0x13, 0x17,
    0x0d, 0x0d, 0x0e, 0x18, 0x14, 0x15, 0x16, 0x1c, 0x0d, 0x11, 0x0e, 0x15, 0x17, 0x19, 0x22, 0x22,
    0x11, 0x16, 0x12, 0x19, 0x1f, 0x20, 0x22, 0x2c, 0x18, 0x14, 0x11, 0x1b, 0x23, 0x28, 0x2c, 0x36,
    0x1e, 0x23, 0x1c, 0x1e, 0x22, 0x2c, 0x36, 0x40, 0x23, 0x1e, 0x21, 0x26, 0x2d, 0x37, 0x41, 0x4b,
];

/// Default chroma quantisation table (`_vnc_adaptive_quality_default_quantisation_cbcr`).
pub const DEFAULT_QUANT_CBCR: [u8; 64] = [
    0x13, 0x13, 0x18, 0x2f, 0x4c, 0x63, 0x63, 0x63, 0x13, 0x15, 0x1a, 0x42, 0x63, 0x63, 0x63, 0x63,
    0x18, 0x1a, 0x38, 0x63, 0x63, 0x63, 0x63, 0x63, 0x2f, 0x42, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63,
    0x4c, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63,
    0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63, 0x63,
];

/// Zigzag scan index to natural (row-major) index.
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

type ReplayPage = Box<[Option<[u8; TILE_BYTES]>]>;

/// A decoded tile: Y, Cb and Cr planes in natural order.
type Planes = [i16; 3 * 64];
type TilePosition = (u16, u16);

// Type 1 always refines the type-0 coefficients, even after another refinement.
struct TileBase {
    // Luma coefficients use the same natural order as the decoded plane.
    y: [i8; 64],
    cb: i8,
    cr: i8,
    threshold: u8,
}

// Type-0 visits tiles in raster order. Keep adjacent coefficient histories
// together. Allocate a page only when its first base tile arrives.
const BASE_PAGE_SIZE: usize = 64;
type BasePage = [Option<TileBase>; BASE_PAGE_SIZE];

#[derive(Default)]
struct TileBases {
    pages: Vec<Option<Box<BasePage>>>,
}

impl TileBases {
    fn get(&self, index: usize) -> Option<&TileBase> {
        self.pages.get(index / BASE_PAGE_SIZE)?.as_ref()?[index % BASE_PAGE_SIZE].as_ref()
    }

    fn set(&mut self, index: usize, base: Option<TileBase>) {
        let page_index = index / BASE_PAGE_SIZE;
        let slot = index % BASE_PAGE_SIZE;
        if let Some(base) = base {
            if page_index >= self.pages.len() {
                self.pages.resize_with(page_index + 1, || None);
            }
            let page = self.pages[page_index]
                .get_or_insert_with(|| Box::new([const { None }; BASE_PAGE_SIZE]));
            page[slot] = Some(base);
        } else if let Some(Some(page)) = self.pages.get_mut(page_index) {
            page[slot] = None;
        }
    }

    fn clear(&mut self) {
        self.pages.clear();
    }
}

impl TileBase {
    fn refine(
        &self,
        bits: &mut BitReader<'_>,
        cr_limit: u8,
        cb_limit: u8,
    ) -> Result<Planes, DecodeError> {
        if cr_limit >= 16 || cb_limit >= 21 {
            return Err(DecodeError::InvalidData("invalid refinement chroma limits"));
        }
        let mut planes = [0; 192];
        planes[0] = i16::from(self.y[0]);
        let last = bits.read(6)? as usize;
        for k in 1..=last {
            let prior = self.y[ZIGZAG[k]];
            let within = k < usize::from(self.threshold);
            let value = if self.threshold >= 15 && within {
                adjust_one(bits, prior)?
            } else if prior == 0 {
                read_dc_rice(bits)? as i8
            } else {
                let width = if self.threshold >= 15 || within { 3 } else { 4 };
                prior.wrapping_add(prior.signum() * bits.read(width)? as i8)
            };
            planes[ZIGZAG[k]] = i16::from(value);
        }
        for (offset, prior, limit) in [(128, self.cr, cr_limit), (64, self.cb, cb_limit)] {
            planes[offset] = i16::from(adjust_one(bits, prior)?);
            decode_chroma_ac(bits, limit, &mut planes[offset..offset + 64])?;
            // The reference consumes up to 15/20 ACs but stores 15/20 total
            // coefficients per chroma plane, including DC.
            let packed_len = if offset == 128 { 15 } else { 20 };
            planes[offset + ZIGZAG[packed_len]] = 0;
        }
        Ok(planes)
    }
}

fn adjust_one(bits: &mut BitReader<'_>, prior: i8) -> Result<i8, DecodeError> {
    Ok(match (bits.read(1)?, prior) {
        (0, _) => prior,
        (_, 0) => {
            if bits.read(1)? == 0 {
                1
            } else {
                -1
            }
        }
        _ => prior.wrapping_add(prior.signum()),
    })
}

// ITU-T T.81 Annex K, default luminance AC table, used for Apple chroma ACs.
const AC_COUNTS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125];
const AC_SYMBOLS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
    0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
    0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

fn read_ac_symbol(bits: &mut BitReader<'_>) -> Result<u8, DecodeError> {
    let (mut code, mut first, mut index) = (0u32, 0u32, 0usize);
    for count in AC_COUNTS {
        code = (code << 1) | bits.read(1)?;
        let end = first + u32::from(count);
        if code < end {
            return Ok(AC_SYMBOLS[index + (code - first) as usize]);
        }
        first = end << 1;
        index += usize::from(count);
    }
    Err(DecodeError::InvalidData("invalid refinement Huffman code"))
}

fn decode_chroma_ac(
    bits: &mut BitReader<'_>,
    limit: u8,
    plane: &mut [i16],
) -> Result<(), DecodeError> {
    let mut k = 1;
    while k <= usize::from(limit) {
        let symbol = read_ac_symbol(bits)?;
        match symbol {
            0 => break,
            0xf0 => k += 16,
            _ => {
                k += usize::from(symbol >> 4);
                if k > usize::from(limit) {
                    return Err(DecodeError::InvalidData("refinement AC run exceeds limit"));
                }
                let size = symbol & 15;
                let raw = bits.read(size)? as i32;
                let signed = if raw < 1 << (size - 1) {
                    raw + 1 - (1 << size)
                } else {
                    raw
                };
                plane[ZIGZAG[k]] = i16::from(signed as i8);
                k += 1;
            }
        }
    }
    Ok(())
}

/// Persistent Adaptive DCT state: quantisation tables, tile predictor and
/// the BGRA framebuffer.
pub struct AdaptiveDctDecoder {
    width: u16,
    height: u16,
    pixel_format: PixelFormat,
    framebuffer: Vec<u8>,
    quant_y: [u16; 64],
    quant_cbcr: [u16; 64],
    bases: TileBases,
    // Same dense index as tile_generations. Repeated backgrounds can touch
    // every tile, so avoid removing and reinserting a hash entry per tile.
    refinement_sources: Vec<TilePosition>,
    tile_generations: Vec<u32>,
    refinement_damage: Vec<Rect>,
    generation: u32,
    cache: Vec<[i8; 99]>,
    // Cache reconstructed pixels by protocol slot. Allocate a page only on
    // replay, keeping the packed coefficients for quantisation table changes.
    rendered: Vec<Option<ReplayPage>>,
    cache_last_write: u16,
    cache_last_read: u16,
}

// Tile coordinates are bounded by ceil(u16::MAX / 8).
const NO_SOURCE: TilePosition = (u16::MAX, u16::MAX);

impl AdaptiveDctDecoder {
    pub fn new(width: u16, height: u16, pixel_format: PixelFormat) -> Self {
        let mut quant_y = [0u16; 64];
        let mut quant_cbcr = [0u16; 64];
        for (dst, src) in quant_y.iter_mut().zip(DEFAULT_QUANT_Y) {
            *dst = u16::from(src);
        }
        for (dst, src) in quant_cbcr.iter_mut().zip(DEFAULT_QUANT_CBCR) {
            *dst = u16::from(src);
        }
        Self {
            width,
            height,
            pixel_format,
            framebuffer: vec![0; usize::from(width) * usize::from(height) * 4],
            quant_y,
            quant_cbcr,
            bases: Default::default(),
            refinement_sources: Default::default(),
            refinement_damage: Vec::new(),
            tile_generations: vec![
                0;
                usize::from(width).div_ceil(TILE)
                    * usize::from(height).div_ceil(TILE)
            ],
            generation: 0,
            cache: Vec::new(),
            rendered: Vec::new(),
            cache_last_write: 0,
            cache_last_read: 0,
        }
    }

    pub fn width(&self) -> u16 {
        self.width
    }

    pub fn height(&self) -> u16 {
        self.height
    }

    /// Rebase tile coordinates for a new desktop size. The server keeps its
    /// quantisation tables and coefficient cache for the connection.
    pub fn resize(&mut self, width: u16, height: u16) {
        if (width, height) == (self.width, self.height) {
            return;
        }
        self.width = width;
        self.height = height;
        self.framebuffer = vec![0; usize::from(width) * usize::from(height) * 4];
        self.invalidate_refinement_bases();
        self.tile_generations =
            vec![0; usize::from(width).div_ceil(TILE) * usize::from(height).div_ceil(TILE)];
        self.generation = 0;
    }

    /// Tightly packed BGRA8888 pixels.
    pub fn framebuffer(&self) -> &[u8] {
        &self.framebuffer
    }

    /// Decodes the payload of one rectangle, including its leading big-endian
    /// `u32` message length. Returns the number of bytes consumed.
    pub fn decode_rect(&mut self, data: &[u8], rect: Rect) -> Result<usize, DecodeError> {
        if data.len() < 4 {
            return Err(DecodeError::Incomplete);
        }
        let length = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        if length > MAX_MESSAGE_LENGTH {
            return Err(DecodeError::InvalidData(
                "adaptive DCT message exceeds maximum size",
            ));
        }
        let consumed = 4usize
            .checked_add(length)
            .ok_or(DecodeError::InvalidData("adaptive DCT length overflow"))?;
        let message = data.get(4..consumed).ok_or(DecodeError::Incomplete)?;
        self.decode_message(message, rect)?;
        Ok(consumed)
    }

    /// Decodes one Adaptive DCT message (without the `u32` length prefix).
    pub fn decode_message(&mut self, message: &[u8], rect: Rect) -> Result<(), DecodeError> {
        self.decode_message_damage(message, rect).map(|_| ())
    }

    /// Decodes the update and returns the bounding rectangle of pixels written.
    /// A table update or a refinement containing only skipped tiles has no damage.
    pub fn decode_message_damage(
        &mut self,
        message: &[u8],
        rect: Rect,
    ) -> Result<Option<Rect>, DecodeError> {
        self.check_format()?;
        let kind = *message
            .first()
            .ok_or(DecodeError::InvalidData("empty adaptive DCT message"))?;
        match kind {
            0 => {
                self.check_rect(rect)?;
                self.decode_type0(message, rect)?;
                Ok(Some(rect))
            }
            1 => {
                self.check_rect(rect)?;
                self.decode_type1(message, rect)
            }
            2 => {
                self.decode_type2(message)?;
                Ok(None)
            }
            _ => Err(DecodeError::InvalidData(
                "invalid adaptive DCT message type",
            )),
        }
    }

    /// Returns whether this update produced a complete frame in the native backend.
    pub fn decode_with_backend(
        &mut self,
        message: &[u8],
        rect: Rect,
        backend: &mut dyn crate::dct_backend::DctBackend,
    ) -> Result<(Option<Rect>, bool), DecodeError> {
        if message.first() == Some(&0)
            && rect.x == 0
            && rect.y == 0
            && (rect.width, rect.height) == (self.width, self.height)
            && u32::from(rect.width) * u32::from(rect.height) >= 65536
        {
            self.check_format()?;
            self.check_rect(rect)?;
            if let Some(mut batch) = crate::dct_backend::Batch::start(
                backend,
                self.width,
                self.height,
                &self.quant_y,
                self.quant_cbcr[0],
            ) {
                self.decode_type0_inner::<true>(message, rect, Some(&mut batch))?;
                return Ok((Some(rect), batch.valid));
            }
        }
        self.decode_message_damage(message, rect)
            .map(|r| (r, false))
    }

    fn check_format(&self) -> Result<(), DecodeError> {
        if !self.pixel_format.true_colour || self.pixel_format.bits_per_pixel != 32 {
            return Err(DecodeError::InvalidData(
                "adaptive DCT requires a 32 bpp true-colour pixel format",
            ));
        }
        Ok(())
    }

    fn check_rect(&self, rect: Rect) -> Result<(), DecodeError> {
        let x = u32::from(rect.x);
        let y = u32::from(rect.y);
        let width = u32::from(rect.width);
        let height = u32::from(rect.height);
        if width == 0 || height == 0 {
            return Err(DecodeError::InvalidData("empty adaptive DCT rectangle"));
        }
        if x + width > u32::from(self.width) || y + height > u32::from(self.height) {
            return Err(DecodeError::InvalidData(
                "adaptive DCT rectangle out of bounds",
            ));
        }
        Ok(())
    }

    fn decode_type2(&mut self, message: &[u8]) -> Result<(), DecodeError> {
        if message.len() != 129 {
            return Err(DecodeError::InvalidData(
                "adaptive DCT type 2 message must be 129 bytes",
            ));
        }
        self.rendered.clear();
        for (dst, src) in self.quant_y.iter_mut().zip(&message[1..65]) {
            *dst = u16::from(*src);
        }
        for (dst, src) in self.quant_cbcr.iter_mut().zip(&message[65..129]) {
            *dst = u16::from(*src);
        }
        Ok(())
    }

    fn decode_type0(&mut self, message: &[u8], rect: Rect) -> Result<(), DecodeError> {
        self.decode_type0_inner::<false>(message, rect, None)
    }

    fn decode_type0_inner<const ACCEL: bool>(
        &mut self,
        message: &[u8],
        rect: Rect,
        mut batch: Option<&mut crate::dct_backend::Batch<'_>>,
    ) -> Result<(), DecodeError> {
        if message.len() < 7 {
            return Err(DecodeError::InvalidData(
                "adaptive DCT type 0 message too short",
            ));
        }
        let threshold1 = AcSteps::new(message[1]);
        let threshold2 = AcSteps::new(message[2]);
        let data_offset = (usize::from(message[3]) << 16)
            | (usize::from(message[4]) << 8)
            | usize::from(message[5]);
        if data_offset <= 6 || data_offset > message.len() {
            return Err(DecodeError::InvalidData(
                "invalid adaptive DCT type 0 data offset",
            ));
        }

        let mut commands = BitReader::new(&message[6..data_offset]);
        // The command bitstream starts with one unused bit.
        commands.read(1)?;
        let mut coefficients = BitReader::new(&message[data_offset..]);

        let rect_tiles_x = u32::from(rect.width).div_ceil(8);
        let rect_tiles_y = u32::from(rect.height).div_ceil(8);
        let left = rect.x / TILE as u16;
        let top = rect.y / TILE as u16;
        self.generation = match self.generation.checked_add(1) {
            Some(generation) => generation,
            None => {
                self.refinement_sources.clear();
                self.tile_generations.fill(0);
                1
            }
        };
        let total = rect_tiles_x * rect_tiles_y;
        let fb_tiles_x = u32::from(self.width).div_ceil(8);
        let fb_tiles_y = u32::from(self.height).div_ceil(8);

        let mut planes: Planes = [0; 3 * 64];
        let mut previous_threshold = None;
        let mut last_dct_pixels = [0; TILE_BYTES];
        let mut pixels_ready = false;
        let mut last_single = [0xFFu8; 4];
        let mut last_a = [0u8; 4];
        let mut last_b = [0u8; 4];
        let mut tiles_done: u32 = 0;

        while tiles_done < total {
            let command = commands.read(3)? as u8;
            let count = read_num_boxes(&mut commands)?;
            // VNCKit clamps an over-long final run to the remaining tiles.
            let count = count.min((total - tiles_done) as usize);

            // Keep the scalar path for short runs and GPU
            // commands. A row boundary can change the horizontal predictor.
            if !ACCEL
                && command <= 2
                && count >= 4
                && (command == 0 || tiles_done > 0)
                && (command != 2 || top > 0 || tiles_done >= rect_tiles_x)
            {
                self.blit_run(rect, command, tiles_done as usize, count);
                tiles_done += count as u32;
                continue;
            }
            for run_index in 0..count {
                let column = (tiles_done % rect_tiles_x) as usize;
                let row = (tiles_done / rect_tiles_x) as usize;
                let tile_x = u32::from(rect.x) / 8 + column as u32;
                let tile_y = u32::from(rect.y) / 8 + row as u32;
                if tile_x >= fb_tiles_x || tile_y >= fb_tiles_y {
                    return Err(DecodeError::InvalidData(
                        "adaptive DCT tile outside framebuffer",
                    ));
                }

                let key = (tile_x as u16, tile_y as u16);
                let index = self.tile_index(key);
                if command != 1 && command != 2 && !self.refinement_sources.is_empty() {
                    self.refinement_sources[index] = NO_SOURCE;
                }
                self.tile_generations[index] = self.generation;
                if command != 5 {
                    self.bases.set(index, None);
                }
                match command {
                    0 => {
                        let tile = [0xFFu8; TILE_BYTES];
                        self.blit_tile(rect, column, row, &tile);
                    }
                    1 => {
                        if tiles_done == 0 {
                            return Err(DecodeError::InvalidData(
                                "adaptive DCT repeat tile without a previous tile",
                            ));
                        }
                        let source = tiles_done - 1;
                        let source_column = (source % rect_tiles_x) as usize;
                        let source_row = (source / rect_tiles_x) as usize;
                        let source = (left + source_column as u16, top + source_row as u16);
                        self.set_source(index, source);
                        if ACCEL {
                            batch
                                .as_mut()
                                .unwrap()
                                .copies
                                .push((tiles_done - 1, tiles_done));
                            tiles_done += 1;
                            continue;
                        }
                        let mut tile = [0u8; TILE_BYTES];
                        self.read_tile(
                            rect,
                            usize::from(source.0),
                            usize::from(source.1),
                            &mut tile,
                        );
                        self.blit_tile(rect, column, row, &tile);
                    }
                    2 => {
                        let source_y = usize::from(rect.y) / TILE + row;
                        if source_y == 0 {
                            return Err(DecodeError::InvalidData(
                                "adaptive DCT copy tile above the framebuffer",
                            ));
                        }
                        self.set_source(index, (key.0, key.1 - 1));
                        if ACCEL {
                            batch
                                .as_mut()
                                .unwrap()
                                .copies
                                .push((tiles_done - rect_tiles_x, tiles_done));
                            tiles_done += 1;
                            continue;
                        }
                        let mut tile = [0u8; TILE_BYTES];
                        self.read_tile(
                            rect,
                            usize::from(rect.x) / TILE + column,
                            source_y - 1,
                            &mut tile,
                        );
                        self.blit_tile(rect, column, row, &tile);
                    }
                    3 => {
                        let tile = read_two_colour_tile(
                            &mut coefficients,
                            [0xFF, 0xFF, 0xFF, 0xFF],
                            [0, 0, 0, 0xFF],
                        )?;
                        self.blit_tile(rect, column, row, &tile);
                    }
                    4 => {
                        let subtype = coefficients.read(2)? as u8;
                        let tile = match subtype {
                            0 => {
                                last_single = read_ycc20_bgra(&mut coefficients)?;
                                solid_tile(last_single)
                            }
                            1 => solid_tile(last_single),
                            2 => {
                                last_a = read_ycc20_bgra(&mut coefficients)?;
                                last_b = read_ycc20_bgra(&mut coefficients)?;
                                read_two_colour_tile(&mut coefficients, last_a, last_b)?
                            }
                            3 => read_two_colour_tile(&mut coefficients, last_a, last_b)?,
                            _ => unreachable!(),
                        };
                        self.blit_tile(rect, column, row, &tile);
                    }
                    5 => {
                        let duplicate = coefficients.read(1)? == 1;
                        if !duplicate {
                            previous_threshold = Some(decode_new_coefficients(
                                &mut coefficients,
                                &mut planes,
                                &threshold1,
                                &threshold2,
                            )?);
                        }
                        let base = previous_threshold.map(|threshold| TileBase {
                            y: std::array::from_fn(|i| planes[i] as i8),
                            cb: planes[64] as i8,
                            cr: planes[128] as i8,
                            threshold,
                        });
                        self.bases.set(index, base);
                        if !duplicate {
                            pixels_ready = false;
                        }
                        // Inside a command-5 run the next bit is the next duplicate flag.
                        // Decode repeated predictors once, including clipped edge tiles.
                        // A later duplicate after a literal can still render from planes.
                        if ACCEL
                            && !duplicate
                            && !(run_index + 1 < count
                                && coefficients.ensure(1).is_ok()
                                && coefficients.window >> 63 != 0)
                            && planes[1..64].iter().any(|&v| v != 0)
                        {
                            batch.as_mut().unwrap().push(tiles_done, &planes);
                            tiles_done += 1;
                            continue;
                        }
                        if !pixels_ready {
                            last_dct_pixels = self.idct_tile(&planes, true);
                            pixels_ready = true;
                        }
                        self.blit_tile(rect, column, row, &last_dct_pixels);
                    }
                    6 => {
                        let index = coefficients.read(16)? as u16;
                        self.copy_from_cache(index, rect, column, row)?;
                    }
                    7 => {
                        let index = next_cache_index(self.cache_last_read);
                        self.copy_from_cache(index, rect, column, row)?;
                    }
                    _ => unreachable!(),
                }
                tiles_done += 1;
            }
        }
        if ACCEL {
            let batch = batch.unwrap();
            self.finish_batch(batch, rect, total, rect_tiles_x)?;
        }
        Ok(())
    }

    fn finish_batch(
        &mut self,
        batch: &mut crate::dct_backend::Batch<'_>,
        rect: Rect,
        total: u32,
        rect_tiles_x: u32,
    ) -> Result<(), DecodeError> {
        let copies = std::mem::take(&mut batch.copies);
        let jobs = std::mem::take(&mut batch.recovery);
        if let Some(mapped) = batch.finish() {
            if jobs.is_empty() {
                // All pixels already live on the CPU. Publish once without reading back.
                for (source, destination) in copies {
                    copy_native_tile(
                        &mut self.framebuffer,
                        source,
                        destination,
                        self.width,
                        self.height,
                    );
                }
                mapped.copy_from_slice(&self.framebuffer);
            } else {
                // A contiguous readback is cheaper than thousands of small
                // alternating transfers when the frame contains sparse fills.
                if jobs.len() != total as usize {
                    let mut start = 0;
                    for &(tile, _) in &jobs {
                        if start != tile {
                            copy_tile_span(
                                &self.framebuffer,
                                mapped,
                                start,
                                tile,
                                self.width,
                                self.height,
                            );
                        }
                        start = tile + 1;
                    }
                    copy_tile_span(
                        &self.framebuffer,
                        mapped,
                        start,
                        total,
                        self.width,
                        self.height,
                    );
                }
                for (source, destination) in copies {
                    copy_native_tile(mapped, source, destination, self.width, self.height);
                }
                self.framebuffer.copy_from_slice(mapped);
            }
            batch.valid = true;
        } else {
            // Only full desktop updates reach this path, so tile and base
            // indices coincide. AC values are signed bytes in the bitstream.
            for (tile, dc) in jobs {
                let base = self
                    .bases
                    .get(tile as usize)
                    .ok_or(DecodeError::InvalidData(
                        "missing adaptive DCT recovery base",
                    ))?;
                let mut values = [0; 192];
                for (v, &y) in values[..64].iter_mut().zip(&base.y) {
                    *v = i16::from(y);
                }
                [values[0], values[64], values[128]] = dc;
                let pixels = self.idct_tile(&values, true);
                self.blit_tile(
                    rect,
                    (tile % rect_tiles_x) as usize,
                    (tile / rect_tiles_x) as usize,
                    &pixels,
                );
            }
            for (source, destination) in copies {
                copy_native_tile(
                    &mut self.framebuffer,
                    source,
                    destination,
                    self.width,
                    self.height,
                );
            }
        }
        Ok(())
    }

    /// Forget coefficient history when another encoding writes the framebuffer.
    pub fn invalidate_refinement_bases(&mut self) {
        self.bases.clear();
        self.refinement_sources.clear();
    }

    /// Standard pixels supersede the DCT history of each tile they touch.
    /// Other tiles can still receive refinements from the preceding base update.
    pub fn invalidate_region(&mut self, rect: Rect) {
        if rect.width == 0
            || rect.height == 0
            || rect.x >= self.width
            || rect.y >= self.height
            || (self.bases.pages.is_empty() && self.refinement_sources.is_empty())
        {
            return;
        }
        let right = (usize::from(rect.x) + usize::from(rect.width)).min(usize::from(self.width));
        let bottom = (usize::from(rect.y) + usize::from(rect.height)).min(usize::from(self.height));
        if rect.x == 0
            && rect.y == 0
            && right == usize::from(self.width)
            && bottom == usize::from(self.height)
        {
            self.invalidate_refinement_bases();
            return;
        }
        for y in usize::from(rect.y) / TILE..bottom.div_ceil(TILE) {
            for x in usize::from(rect.x) / TILE..right.div_ceil(TILE) {
                let key = (x as u16, y as u16);
                let index = self.tile_index(key);
                self.bases.set(index, None);
                if let Some(source) = self.refinement_sources.get_mut(index) {
                    *source = NO_SOURCE;
                }
                // Also invalidate copies whose source was overwritten.
                self.tile_generations[index] = 0;
            }
        }
    }

    fn set_source(&mut self, index: usize, source: TilePosition) {
        if self.refinement_sources.is_empty() {
            self.refinement_sources
                .resize(self.tile_generations.len(), NO_SOURCE);
        }
        self.refinement_sources[index] = source;
    }

    fn tile_index(&self, (x, y): TilePosition) -> usize {
        usize::from(y) * usize::from(self.width).div_ceil(TILE) + usize::from(x)
    }

    /// Seed skipped type-1 tiles with the currently visible pixels (the RFB
    /// server may interleave standard rectangles with DCT rectangles).
    pub fn prepare_refinement(&mut self, rect: Rect, visible: &[u8]) -> Result<(), DecodeError> {
        self.check_rect(rect)?;
        if visible.len() != self.framebuffer.len() {
            return Err(DecodeError::InvalidData(
                "refinement framebuffer size mismatch",
            ));
        }
        for row in usize::from(rect.y)..usize::from(rect.y) + usize::from(rect.height) {
            let start = (row * usize::from(self.width) + usize::from(rect.x)) * 4;
            let range = start..start + usize::from(rect.width) * 4;
            self.framebuffer[range.clone()].copy_from_slice(&visible[range]);
        }
        Ok(())
    }

    /// Exact spans for the most recent successful type-1 message. An empty
    /// slice means use its bounding damage (including fragmented updates).
    pub fn refinement_damage(&self) -> &[Rect] {
        &self.refinement_damage
    }

    fn decode_type1(&mut self, message: &[u8], rect: Rect) -> Result<Option<Rect>, DecodeError> {
        if message.len() < 4 {
            return Err(DecodeError::Incomplete);
        }
        let mut bits = BitReader::new(&message[3..]);
        let cols = usize::from(rect.width).div_ceil(TILE);
        let rows = usize::from(rect.height).div_ceil(TILE);
        let (mut first_col, mut first_row) = (cols, rows);
        let (mut last_col, mut last_row) = (0, 0);
        self.refinement_damage.clear();
        let mut fragmented = false;
        for row in 0..rows {
            let mut next = 0;
            while next < cols {
                // Tag 00 doesn't touch predictors or caches. Count only
                // complete tags in the valid part of the bit window.
                bits.ensure(2)?;
                let zeros = bits.window.leading_zeros().min(u32::from(bits.available));
                let skipped = (zeros as usize / 2).min(cols - next);
                if skipped != 0 {
                    bits.window <<= skipped * 2;
                    bits.available -= (skipped * 2) as u8;
                    next += skipped;
                    continue;
                }
                let col = next;
                next += 1;
                let key = (rect.x / 8 + col as u16, rect.y / 8 + row as u16);
                match bits.read(2)? {
                    1 => {
                        let base = self.bases.get(self.tile_index(key)).ok_or(
                            DecodeError::InvalidData("adaptive DCT refinement without a base tile"),
                        )?;
                        let planes = base.refine(&mut bits, message[1], message[2])?;
                        self.store_refined(&planes);
                        self.blit_tile(rect, col, row, &self.idct_tile(&planes, false));
                    }
                    2 => {
                        // A missing source or a source overwritten by a later
                        // base update leaves this tile unchanged.
                        let index = self.tile_index(key);
                        if let Some(&source @ (x, y)) = self.refinement_sources.get(index)
                            && source != NO_SOURCE
                            && self.tile_generations[self.tile_index(source)]
                                == self.tile_generations[index]
                        {
                            let mut tile = [0; TILE_BYTES];
                            self.read_tile(rect, usize::from(x), usize::from(y), &mut tile);
                            self.blit_tile(rect, col, row, &tile);
                        } else {
                            continue;
                        }
                    }
                    3 => {
                        let index = if bits.read(1)? == 0 {
                            bits.read(16)? as u16
                        } else {
                            next_cache_index(self.cache_last_read)
                        };
                        self.copy_from_cache(index, rect, col, row)?;
                    }
                    _ => unreachable!(),
                }
                if !fragmented {
                    let (tx, ty) = tile_origin(rect, col, row);
                    let x = tx.max(usize::from(rect.x));
                    let y = ty.max(usize::from(rect.y));
                    let end = (tx + TILE).min(usize::from(rect.x) + usize::from(rect.width));
                    let bottom = (ty + TILE).min(usize::from(rect.y) + usize::from(rect.height));
                    if let Some(last) = self.refinement_damage.last_mut()
                        && usize::from(last.y) == y
                        && usize::from(last.x) + usize::from(last.width) == x
                    {
                        last.width = (end - usize::from(last.x)) as u16;
                    } else if self.refinement_damage.len() < 64 {
                        self.refinement_damage.push(Rect {
                            x: x as u16,
                            y: y as u16,
                            width: (end - x) as u16,
                            height: (bottom - y) as u16,
                        });
                    } else {
                        self.refinement_damage.clear();
                        fragmented = true;
                    }
                }
                first_col = first_col.min(col);
                first_row = first_row.min(row);
                last_col = last_col.max(col + 1);
                last_row = last_row.max(row + 1);
            }
        }
        if last_col == 0 {
            return Ok(None);
        }
        let (left, top) = tile_origin(rect, first_col, first_row);
        let (right, bottom) = tile_origin(rect, last_col, last_row);
        let x = left.max(usize::from(rect.x));
        let y = top.max(usize::from(rect.y));
        let width = right.min(usize::from(rect.x) + usize::from(rect.width)) - x;
        let height = bottom.min(usize::from(rect.y) + usize::from(rect.height)) - y;
        Ok(Some(Rect {
            x: x as u16,
            y: y as u16,
            width: width as u16,
            height: height as u16,
        }))
    }

    fn store_refined(&mut self, planes: &Planes) {
        let mut packed = [0; 99];
        for (plane, dst) in [(0, 0..64), (64, 64..84), (128, 84..99)] {
            for (i, dst) in dst.enumerate() {
                packed[dst] = planes[plane + ZIGZAG[i]] as i8;
            }
        }
        self.cache_last_write = next_cache_index(self.cache_last_write);
        let slot = usize::from(self.cache_last_write - 1);
        if slot == self.cache.len() {
            self.cache.push(packed);
        } else {
            self.cache[slot] = packed;
            if let Some(Some(page)) = self.rendered.get_mut(slot / REPLAY_PAGE) {
                page[slot % REPLAY_PAGE] = None;
            }
        }
    }

    fn copy_from_cache(
        &mut self,
        index: u16,
        rect: Rect,
        column: usize,
        row: usize,
    ) -> Result<(), DecodeError> {
        let packed = index
            .checked_sub(1)
            .and_then(|slot| self.cache.get(usize::from(slot)))
            .ok_or(DecodeError::InvalidData("missing adaptive DCT cache entry"))?;
        let slot = usize::from(index - 1);
        let page = slot / REPLAY_PAGE;
        let offset = slot % REPLAY_PAGE;
        let tile = if let Some(tile) = self
            .rendered
            .get(page)
            .and_then(Option::as_ref)
            .and_then(|p| p[offset])
        {
            tile
        } else {
            let mut planes = [0; 192];
            for (plane, src) in [(0, 0..64), (64, 64..84), (128, 84..99)] {
                for (i, src) in src.enumerate() {
                    planes[plane + ZIGZAG[i]] = i16::from(packed[src]);
                }
            }
            let tile = self.idct_tile(&planes, false);
            if self.rendered.len() <= page {
                self.rendered.resize_with(page + 1, || None);
            }
            self.rendered[page].get_or_insert_with(|| vec![None; REPLAY_PAGE].into_boxed_slice())
                [offset] = Some(tile);
            tile
        };
        self.blit_tile(rect, column, row, &tile);
        self.cache_last_read = index;
        Ok(())
    }

    fn idct_tile(&self, planes: &Planes, dc_only_chroma: bool) -> [u8; TILE_BYTES] {
        let planes = planes.as_chunks::<64>().0;
        let y = reconstruct_plane(&planes[0], &self.quant_y);
        if dc_only_chroma {
            let quant = self.quant_cbcr[0] as i16;
            let cb = idct_dc(planes[1][0].wrapping_mul(quant));
            let cr = idct_dc(planes[2][0].wrapping_mul(quant));
            return constant_chroma_tile(&y, cb, cr);
        }
        let cb = reconstruct_plane(&planes[1], &self.quant_cbcr);
        let cr = reconstruct_plane(&planes[2], &self.quant_cbcr);
        let mut tile = [0u8; TILE_BYTES];
        for row in 0..TILE {
            for column in 0..TILE {
                let i = row * TILE + column;
                let pixel = ycbcr_to_bgra(y[i], cb[i], cr[i]);
                tile[i * 4..i * 4 + 4].copy_from_slice(&pixel);
            }
        }
        tile
    }

    fn read_tile(&self, rect: Rect, tile_x: usize, tile_y: usize, tile: &mut [u8; TILE_BYTES]) {
        let origin_x = tile_x * TILE + usize::from(rect.x) % TILE;
        let origin_y = tile_y * TILE + usize::from(rect.y) % TILE;
        let stride = usize::from(self.width) * 4;
        let fb_right = usize::from(self.width);
        let fb_bottom = usize::from(self.height);
        if origin_x >= fb_right || origin_y >= fb_bottom {
            return;
        }
        let start = origin_y * stride + origin_x * 4;
        let rows = tile.as_chunks_mut::<{ TILE * 4 }>().0;
        if fb_right - origin_x >= TILE && fb_bottom - origin_y >= TILE {
            for (y, pixels) in rows.iter_mut().enumerate() {
                let offset = start + y * stride;
                pixels.copy_from_slice(&self.framebuffer[offset..offset + TILE * 4]);
            }
        } else {
            let width_bytes = (fb_right - origin_x).min(TILE) * 4;
            for (y, pixels) in rows.iter_mut().take(fb_bottom - origin_y).enumerate() {
                let offset = start + y * stride;
                pixels[..width_bytes]
                    .copy_from_slice(&self.framebuffer[offset..offset + width_bytes]);
            }
        }
    }

    // The caller has checked the rectangle and the initial source. Re-read
    // the previous tile at each row start, including a clipped right edge.
    fn blit_run(&mut self, rect: Rect, command: u8, mut start: usize, mut count: usize) {
        let cols = usize::from(rect.width).div_ceil(TILE);
        let stride = usize::from(self.width) * 4;
        let right = usize::from(rect.x) + usize::from(rect.width);
        let bottom = usize::from(rect.y) + usize::from(rect.height);
        if command != 0 && self.refinement_sources.is_empty() {
            self.refinement_sources
                .resize(self.tile_generations.len(), NO_SOURCE);
        }
        while count > 0 {
            let col = start % cols;
            let row = start / cols;
            let n = count.min(cols - col);
            let (x, y) = tile_origin(rect, col, row);
            let index = self.tile_index(((x / TILE) as u16, (y / TILE) as u16));
            self.tile_generations[index..index + n].fill(self.generation);
            if !self.bases.pages.is_empty() {
                for i in index..index + n {
                    self.bases.set(i, None);
                }
            }
            let mut tile = [0; TILE_BYTES];
            if command == 1 {
                let (px, py) = tile_origin(rect, (start - 1) % cols, (start - 1) / cols);
                self.read_tile(rect, px / TILE, py / TILE, &mut tile);
                self.refinement_sources[index] = ((px / TILE) as u16, (py / TILE) as u16);
                for i in 1..n {
                    self.refinement_sources[index + i] =
                        ((x / TILE + i - 1) as u16, (y / TILE) as u16);
                }
            } else if command == 2 {
                for i in 0..n {
                    self.refinement_sources[index + i] =
                        ((x / TILE + i) as u16, (y / TILE - 1) as u16);
                }
            } else if !self.refinement_sources.is_empty() {
                self.refinement_sources[index..index + n].fill(NO_SOURCE);
            }
            let len = (right - x).min(n * TILE) * 4;
            for dy in 0..TILE.min(bottom - y) {
                let dst = (y + dy) * stride + x * 4;
                match command {
                    0 => self.framebuffer[dst..dst + len].fill(255),
                    1 => {
                        let line = &mut self.framebuffer[dst..dst + len];
                        // Reuse the predictor directly rather than repeatedly
                        // reading the growing destination for doubling copies.
                        let pattern = &tile.as_chunks::<{ TILE * 4 }>().0[dy];
                        let (blocks, tail) = line.as_chunks_mut::<{ TILE * 4 }>();
                        blocks.fill(*pattern);
                        tail.copy_from_slice(&pattern[..tail.len()]);
                    }
                    _ => {
                        let src = dst - TILE * stride;
                        self.framebuffer.copy_within(src..src + len, dst);
                    }
                }
            }
            start += n;
            count -= n;
        }
    }

    fn blit_tile(&mut self, rect: Rect, column: usize, row: usize, tile: &[u8; TILE_BYTES]) {
        let (origin_x, origin_y) = tile_origin(rect, column, row);
        let stride = usize::from(self.width) * 4;
        let rect_x = usize::from(rect.x);
        let rect_y = usize::from(rect.y);
        let rect_right = rect_x + usize::from(rect.width);
        let rect_bottom = rect_y + usize::from(rect.height);
        let fb_right = usize::from(self.width);
        let fb_bottom = usize::from(self.height);
        if origin_x >= rect_x
            && origin_y >= rect_y
            && origin_x + TILE <= rect_right.min(fb_right)
            && origin_y + TILE <= rect_bottom.min(fb_bottom)
        {
            let start = origin_y * stride + origin_x * 4;
            for (row, pixels) in tile.as_chunks::<{ TILE * 4 }>().0.iter().enumerate() {
                let offset = start + row * stride;
                self.framebuffer[offset..offset + TILE * 4].copy_from_slice(pixels);
            }
            return;
        }
        for y in 0..TILE {
            let target_y = origin_y + y;
            if target_y < rect_y || target_y >= rect_bottom || target_y >= fb_bottom {
                continue;
            }
            let start_x = origin_x.max(rect_x);
            let end_x = (origin_x + TILE).min(rect_right).min(fb_right);
            if start_x >= end_x {
                continue;
            }
            let source_start = (y * TILE + (start_x - origin_x)) * 4;
            let source_end = source_start + (end_x - start_x) * 4;
            let target_start = target_y * stride + start_x * 4;
            let target_end = target_start + (end_x - start_x) * 4;
            self.framebuffer[target_start..target_end]
                .copy_from_slice(&tile[source_start..source_end]);
        }
    }
}

fn copy_tile_span(
    source: &[u8],
    dest: &mut [u8],
    mut first: u32,
    end: u32,
    width: u16,
    height: u16,
) {
    let columns = u32::from(width).div_ceil(8);
    let stride = usize::from(width) * 4;
    while first < end {
        let row = first / columns;
        let stop = end.min((row + 1) * columns);
        let x = (first % columns) as usize * 32;
        let right = (((stop - row * columns) as usize) * 32).min(stride);
        for y in row as usize * 8..((row as usize + 1) * 8).min(usize::from(height)) {
            let span = y * stride + x..y * stride + right;
            dest[span.clone()].copy_from_slice(&source[span]);
        }
        first = stop;
    }
}

fn copy_native_tile(frame: &mut [u8], src: u32, dst: u32, width: u16, height: u16) {
    let columns = u32::from(width).div_ceil(8);
    let (sx, sy) = ((src % columns) as usize * 8, (src / columns) as usize * 8);
    let (dx, dy) = ((dst % columns) as usize * 8, (dst / columns) as usize * 8);
    let w = usize::from(width);
    let dest_bytes = (w - dx).min(8) * 4;
    let copied = dest_bytes.min((w - sx).min(8) * 4);
    for y in 0..(usize::from(height) - dy).min(8) {
        let a = ((sy + y) * w + sx) * 4;
        let b = ((dy + y) * w + dx) * 4;
        frame.copy_within(a..a + copied, b);
        frame[b + copied..b + dest_bytes].fill(0);
    }
}

/// Decodes a single length-prefixed Adaptive DCT message covering the whole
/// `width` x `height` framebuffer. `data` starts with the big-endian message
/// length, as it appears after the 12-byte rectangle header.
///
/// Quantisation tables start at the VNCKit defaults; use
/// [`AdaptiveDctDecoder`] when a session sends type 2 updates first.
pub fn decode_apple_dct(
    data: &[u8],
    width: u16,
    height: u16,
    pixel_format: &PixelFormat,
) -> Result<Vec<u8>, DecodeError> {
    let mut decoder = AdaptiveDctDecoder::new(width, height, *pixel_format);
    decoder.decode_rect(
        data,
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
    )?;
    Ok(decoder.framebuffer().to_vec())
}

/// Decodes a single Adaptive DCT message without the `u32` length prefix,
/// covering the whole `width` x `height` framebuffer.
pub fn decode_apple_dct_message(
    message: &[u8],
    width: u16,
    height: u16,
    pixel_format: &PixelFormat,
) -> Result<Vec<u8>, DecodeError> {
    let mut decoder = AdaptiveDctDecoder::new(width, height, *pixel_format);
    decoder.decode_message(
        message,
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
    )?;
    Ok(decoder.framebuffer().to_vec())
}

// The grid starts at the update origin. Global tile indices are storage
// keys only. Rounding down here repeats stale edge pixels in every copy.
fn tile_origin(rect: Rect, column: usize, row: usize) -> (usize, usize) {
    (
        usize::from(rect.x) + column * TILE,
        usize::from(rect.y) + row * TILE,
    )
}

fn next_cache_index(last: u16) -> u16 {
    let next = last.wrapping_add(1);
    if next > MAX_CACHE_INDEX { 1 } else { next }
}

/// MSB-first bit reader matching VNCKit's `reader` structure.
struct BitReader<'a> {
    tail: &'a [u8],
    // Unread bits are left-aligned. A refill appends up to 32 bits.
    window: u64,
    available: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            tail: data,
            window: 0,
            available: 0,
        }
    }

    #[inline]
    fn ensure(&mut self, bits: u8) -> Result<(), DecodeError> {
        if self.available < bits {
            let n = self.tail.len().min(4);
            if self.available + (n as u8) * 8 < bits {
                return Err(DecodeError::InvalidData("adaptive DCT bitstream exhausted"));
            }
            let mut word = [0u8; 4];
            if let Some((chunk, rest)) = self.tail.split_first_chunk::<4>() {
                word = *chunk;
                self.tail = rest;
            } else {
                word[..n].copy_from_slice(self.tail);
                self.tail = &[];
            }
            self.window |= u64::from(u32::from_be_bytes(word)) << (32 - self.available);
            self.available += (n as u8) * 8;
        }
        Ok(())
    }

    #[inline]
    fn read(&mut self, bits: u8) -> Result<u32, DecodeError> {
        debug_assert!(bits <= 32);
        if bits == 0 {
            return Ok(0);
        }
        self.ensure(bits)?;
        let value = self.window >> (64 - bits);
        self.window <<= bits;
        self.available -= bits;
        Ok(value as u32)
    }
}

/// Variable-length run length (`_decode_num_boxes_for_command`).
fn read_num_boxes(reader: &mut BitReader<'_>) -> Result<usize, DecodeError> {
    if reader.read(1)? == 0 {
        return Ok(1);
    }
    let value = reader.read(4)?;
    if value != 0xF {
        return Ok(value as usize + 2);
    }
    let a = reader.read(8)?;
    let mut count = 17 + (a & 0x7F) as usize;
    if a < 0x80 {
        return Ok(count);
    }
    let b = reader.read(8)?;
    count += ((b & 0x7F) as usize) << 7;
    if b < 0x80 {
        return Ok(count);
    }
    let c = reader.read(8)?;
    count += (c as usize) << 14;
    Ok(count)
}

// A DC difference of magnitude 0..15, including its sign, fits in eight bits.
const DC_PREFIXES: [(i8, u8); 256] = {
    let mut entries = [(0, 0); 256];
    let mut index = 0;
    while index < entries.len() {
        let byte = index as u8;
        let quotient = byte.leading_ones() as u8;
        if quotient <= 3 {
            let suffix_bits = if quotient == 0 { 1 } else { quotient };
            let unsigned_bits = quotient + 1 + suffix_bits;
            let suffix = (byte >> (8 - unsigned_bits)) & ((1 << suffix_bits) - 1);
            let base = if quotient == 0 { 0 } else { 1 << quotient };
            let magnitude = (base + suffix) as i8;
            let bits = unsigned_bits + (magnitude != 0) as u8;
            let negative = magnitude != 0 && (byte >> (8 - bits)) & 1 != 0;
            entries[index] = (if negative { -magnitude } else { magnitude }, bits);
        }
        index += 1;
    }
    entries
};

/// Rice-coded DC difference (`_read_dc_rice`).
fn read_dc_rice(reader: &mut BitReader<'_>) -> Result<i32, DecodeError> {
    if reader.ensure(8).is_ok() {
        let (delta, bits) = DC_PREFIXES[(reader.window >> 56) as usize];
        if bits != 0 {
            reader.window <<= bits;
            reader.available -= bits;
            return Ok(i32::from(delta));
        }
    }
    read_dc_rice_long_or_tail(reader)
}

fn read_dc_rice_long_or_tail(reader: &mut BitReader<'_>) -> Result<i32, DecodeError> {
    let mut quotient = 0u32;
    while reader.read(1)? == 1 {
        quotient += 1;
        if quotient >= 0x27 {
            return Err(DecodeError::InvalidData("adaptive DCT Rice quotient"));
        }
    }
    let magnitude = match quotient {
        0 => {
            if reader.read(1)? == 0 {
                return Ok(0);
            }
            1
        }
        1 => 2 | reader.read(1)?,
        2 => 4 | reader.read(2)?,
        _ => 8 * (quotient - 2) + reader.read(3)?,
    };
    let negative = reader.read(1)? == 1;
    Ok(if negative {
        -(magnitude as i32)
    } else {
        magnitude as i32
    })
}

/// Chroma DC predictor: VNCKit rounds the previous DC value down to an even
/// 16-bit value (in unsigned space) before subtracting twice the Rice delta.
fn chroma_dc(previous: i16, delta: i32) -> i16 {
    let previous = previous as u16;
    let even = previous.wrapping_add(previous >> 15) & !1;
    even.wrapping_sub((delta * 2) as u16) as i16
}

/// Short AC symbols that fit in one byte. Zero length delegates rare long
/// prefixes and extended zero runs to the bit-by-bit grammar below.
// Four-byte entries allow a scaled-index load in the hot AC loop.
#[repr(align(4))]
#[derive(Clone, Copy)]
struct AcPrefix {
    bits: u8,
    advance: u8,
    coefficient: i8,
}

const fn ac_prefixes(early: bool) -> [AcPrefix; 256] {
    let mut table = [AcPrefix {
        bits: 0,
        advance: 0,
        coefficient: 0,
    }; 256];
    let mut i = 0;
    while i < 256 {
        let byte = i as u8;
        let (bits, advance, coefficient) = if byte & 0x80 == 0 {
            match byte >> 5 {
                0 => (3, 1, 0),
                2 => (3, 1, 1),
                3 => (3, 1, -1),
                _ if byte & 0x10 == 0 => (4, 64, 0),
                _ => {
                    let run = (byte >> 2) & 3;
                    if run < 3 { (6, 3 + run, 0) } else { (0, 0, 0) }
                }
            }
        } else {
            // 1, unary quotient (terminated by zero), suffix, sign.
            let q = (byte << 1).leading_ones() as u8;
            let suffix = if early {
                if q < 4 { 2 } else { 3 }
            } else if q == 0 {
                1
            } else if q == 1 {
                2
            } else {
                3
            };
            let used = 3 + q + suffix;
            if used > 8 {
                (0, 0, 0)
            } else {
                let sign = (byte >> (8 - used)) & 1;
                let value = (byte >> (9 - used)) & ((1 << suffix) - 1);
                let base = if early {
                    if q < 4 { 2 + 4 * q } else { 8 * q - 14 }
                } else if q == 0 {
                    2
                } else if q == 1 {
                    4
                } else {
                    8 * q - 8
                };
                let magnitude = (base + value) as i8;
                (used, 1, if sign == 0 { magnitude } else { -magnitude })
            }
        };
        table[i] = AcPrefix {
            bits,
            advance,
            coefficient,
        };
        i += 1;
    }
    table
}

// The first five AC positions use a different magnitude grammar.
static EARLY_AC: [AcPrefix; 256] = ac_prefixes(true);
static LATE_AC: [AcPrefix; 256] = ac_prefixes(false);

// An entry consumes one short symbol, or two when the first advances one
// position and both fit in the lookahead. Zero bits indicates a long code.
#[derive(Clone, Copy)]
#[repr(align(4))]
struct AcGroup {
    bits: u8,
    advance: u8,
    first: i8,
    second: i8,
}
const GROUP_BITS: u8 = 12;

const fn ac_groups(prefixes: &[AcPrefix; 256]) -> [AcGroup; 1 << GROUP_BITS] {
    let mut groups = [AcGroup {
        bits: 0,
        advance: 0,
        first: 0,
        second: 0,
    }; 1 << GROUP_BITS];
    let mut i = 0;
    while i < groups.len() {
        let left = (i as u32) << (32 - GROUP_BITS);
        let first = prefixes[(left >> 24) as usize];
        let mut entry = AcGroup {
            bits: first.bits,
            advance: first.advance,
            first: first.coefficient,
            second: 0,
        };
        if first.advance == 1 {
            let second = prefixes[((left << first.bits) >> 24) as usize];
            if second.bits != 0 && first.bits + second.bits <= GROUP_BITS {
                entry.bits += second.bits;
                entry.advance += second.advance;
                entry.second = second.coefficient;
            }
        }
        // An end marker uses the same four bits in both AC grammars.
        // After two ordinary coefficients, consume a trailing end marker too.
        if entry.advance == 2 && entry.bits + 4 <= GROUP_BITS && (left << entry.bits) >> 28 == 2 {
            entry.bits += 4;
            entry.advance = 64;
        }
        groups[i] = entry;
        i += 1;
    }
    groups
}
static EARLY_GROUPS: [AcGroup; 1 << GROUP_BITS] = ac_groups(&EARLY_AC);
static LATE_GROUPS: [AcGroup; 1 << GROUP_BITS] = ac_groups(&LATE_AC);

fn ac_step(position: usize, maximum: u8) -> i16 {
    match (maximum < 15, position < usize::from(maximum)) {
        (true, true) | (false, false) => 8,
        (true, false) => 16,
        (false, true) => 2,
    }
}

struct AcSteps {
    maximum: u8,
    steps: [i16; 64],
}
impl AcSteps {
    fn new(maximum: u8) -> Self {
        Self {
            maximum,
            steps: std::array::from_fn(|k| ac_step(k, maximum)),
        }
    }
}
/// Decodes a new tile's coefficients (`_decode_new_idct_coefficients`).
fn decode_new_coefficients(
    reader: &mut BitReader<'_>,
    planes: &mut Planes,
    threshold1: &AcSteps,
    threshold2: &AcSteps,
) -> Result<u8, DecodeError> {
    // The three DC values predict the next tile. Type 0 only writes luma AC.
    planes[1..64].fill(0);
    let copy_chroma = reader.read(1)? == 1;
    let scale = if reader.read(1)? == 1 {
        threshold2
    } else {
        threshold1
    };

    if !copy_chroma {
        planes[64] = chroma_dc(planes[64], read_dc_rice(reader)?);
        planes[128] = chroma_dc(planes[128], read_dc_rice(reader)?);
    }
    planes[0] = planes[0].wrapping_sub(read_dc_rice(reader)? as i16);

    let mut k = 1usize;
    while k < 64 {
        let step = scale.steps[k];
        // Keep the second coefficient in the same grammar and leave room for
        // a trailing end marker within this block.
        if k < 62 && k != 5 && reader.ensure(GROUP_BITS).is_ok() {
            let index = (reader.window >> (64 - GROUP_BITS)) as usize;
            let group = if k <= 5 {
                EARLY_GROUPS[index]
            } else {
                LATE_GROUPS[index]
            };
            if group.bits != 0 {
                reader.window <<= group.bits;
                reader.available -= group.bits;
                planes[ZIGZAG[k]] = i16::from((i16::from(group.first) * step) as i8);
                // A single-symbol entry stores zero in the next, still clear slot.
                // A paired entry may cross the quantisation threshold.
                let next_step = scale.steps[k + 1];
                planes[ZIGZAG[k + 1]] = i16::from((i16::from(group.second) * next_step) as i8);
                k += usize::from(group.advance);
                continue;
            }
        }
        if reader.ensure(8).is_ok() {
            let index = (reader.window >> 56) as usize;
            let prefix = if k <= 5 {
                EARLY_AC[index]
            } else {
                LATE_AC[index]
            };
            if prefix.bits != 0 {
                reader.window <<= prefix.bits;
                reader.available -= prefix.bits;
                // Each position is visited at most once. End-of-block and
                // zero-run entries can also store their zero coefficient here.
                planes[ZIGZAG[k]] = i16::from((i16::from(prefix.coefficient) * step) as i8);
                k += usize::from(prefix.advance);
                continue;
            }
        }
        let shift = match step {
            2 => 1,
            8 => 3,
            _ => 4,
        };
        if reader.read(1)? == 0 {
            k = decode_small_coefficient(reader, planes, k, step)?;
        } else {
            let limit = if k <= 5 { 0x21 } else { 0x13 };
            let mut quotient = 0u32;
            while reader.read(1)? == 1 {
                quotient += 1;
                if quotient >= limit {
                    return Err(DecodeError::InvalidData(
                        "adaptive DCT coefficient prefix too long",
                    ));
                }
            }
            let magnitude = if k <= 5 {
                if quotient < 4 {
                    ((quotient << 2) | reader.read(2)?) + 2
                } else {
                    ((quotient << 3) | reader.read(3)?).wrapping_sub(14)
                }
            } else {
                match quotient {
                    0 => 2 | reader.read(1)?,
                    1 => 4 | reader.read(2)?,
                    _ => ((quotient << 3) | reader.read(3)?).wrapping_sub(8),
                }
            };
            let signed = if reader.read(1)? == 1 {
                -(magnitude as i32)
            } else {
                magnitude as i32
            };
            let byte = ((signed << shift) & 0xFF) as u8 as i8;
            planes[ZIGZAG[k]] = i16::from(byte);
            k += 1;
        }
    }
    Ok(scale.maximum)
}

/// The zero / end-of-block / run sub-code (`_decode_small_or_0_idct_coefficients`).
fn decode_small_coefficient(
    reader: &mut BitReader<'_>,
    planes: &mut Planes,
    k: usize,
    step: i16,
) -> Result<usize, DecodeError> {
    match reader.read(2)? {
        0 => Ok(k + 1),
        2 => {
            planes[ZIGZAG[k]] = step;
            Ok(k + 1)
        }
        3 => {
            planes[ZIGZAG[k]] = -step;
            Ok(k + 1)
        }
        _ => {
            if reader.read(1)? == 0 {
                return Ok(64);
            }
            let run = reader.read(2)? as usize;
            if run != 3 {
                return Ok(k + 3 + run);
            }
            let mut skip = 6usize;
            loop {
                let value = reader.read(3)? as usize;
                skip += value;
                if k + skip >= 64 {
                    return Err(DecodeError::InvalidData(
                        "adaptive DCT coefficient run past block end",
                    ));
                }
                if value != 7 {
                    break;
                }
            }
            Ok(k + skip)
        }
    }
}

fn solid_tile(color: [u8; 4]) -> [u8; TILE_BYTES] {
    let mut tile = [0u8; TILE_BYTES];
    for pixel in tile.as_chunks_mut::<4>().0 {
        *pixel = color;
    }
    tile
}

/// Reads a 20-bit YCC pixel (8 bit Y, 6 bit Cb, 6 bit Cr) as BGRA.
fn read_ycc20_bgra(reader: &mut BitReader<'_>) -> Result<[u8; 4], DecodeError> {
    let y = reader.read(8)? as u8;
    let cb = (reader.read(6)? as u8) << 2;
    let cr = (reader.read(6)? as u8) << 2;
    Ok(ycbcr_to_bgra(y, cb, cr))
}

/// Two-colour tile fill (`_fill_2_colour`).
///
/// The payload starts with an 8-bit row map. For each of the eight rows the
/// current top bit is inspected: 1 fills the whole row with `color_a` and
/// consumes nothing else, 0 reads an 8-bit row mask (MSB = leftmost pixel,
/// 1 = `color_a`) and chooses per pixel. The row map is shifted left by one
/// after every row, so one byte covers all eight rows. VNCKit does not treat
/// the byte as a single "fill whole tile" flag.
fn read_two_colour_tile(
    reader: &mut BitReader<'_>,
    color_a: [u8; 4],
    color_b: [u8; 4],
) -> Result<[u8; TILE_BYTES], DecodeError> {
    let mut row_map = reader.read(8)? as u8;
    let mut tile = [0u8; TILE_BYTES];
    for row in 0..TILE {
        if row_map & 0x80 != 0 {
            for column in 0..TILE {
                let offset = (row * TILE + column) * 4;
                tile[offset..offset + 4].copy_from_slice(&color_a);
            }
        } else {
            let bits = reader.read(8)?;
            for column in 0..TILE {
                let color = if bits & (0x80 >> column) != 0 {
                    color_a
                } else {
                    color_b
                };
                let offset = (row * TILE + column) * 4;
                tile[offset..offset + 4].copy_from_slice(&color);
            }
        }
        row_map <<= 1;
    }
    Ok(tile)
}

// --- IDCT and colour conversion (port of stb_image's integer path) ---

struct Idct1d {
    x0: i32,
    x1: i32,
    x2: i32,
    x3: i32,
    t0: i32,
    t1: i32,
    t2: i32,
    t3: i32,
}

fn idct_1d(s: [i32; 8]) -> Idct1d {
    let mut p2 = s[2];
    let mut p3 = s[6];
    let p1 = (p2 + p3) * 2217;
    let t2 = p1 + p3 * -7567;
    let t3 = p1 + p2 * 3135;
    p2 = s[0];
    p3 = s[4];
    let t0 = (p2 + p3) * 4096;
    let t1 = (p2 - p3) * 4096;
    let x0 = t0 + t3;
    let x3 = t0 - t3;
    let x1 = t1 + t2;
    let x2 = t1 - t2;

    let mut t0 = s[7];
    let mut t1 = s[5];
    let mut t2 = s[3];
    let mut t3 = s[1];
    let mut p3 = t0 + t2;
    let mut p4 = t1 + t3;
    let mut p1 = t0 + t3;
    let mut p2 = t1 + t2;
    let p5 = (p3 + p4) * 4816;
    t0 *= 1223;
    t1 *= 8410;
    t2 *= 12586;
    t3 *= 6149;
    p1 = p5 + p1 * -3685;
    p2 = p5 + p2 * -10497;
    p3 *= -8034;
    p4 *= -1597;
    Idct1d {
        x0,
        x1,
        x2,
        x3,
        t0: t0.wrapping_add(p1).wrapping_add(p3),
        t1: t1.wrapping_add(p2).wrapping_add(p4),
        t2: t2.wrapping_add(p2).wrapping_add(p3),
        t3: t3.wrapping_add(p1).wrapping_add(p4),
    }
}

fn clamp_u8(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

fn reconstruct_plane(coefficients: &[i16; 64], quantisation: &[u16; 64]) -> [u8; 64] {
    if coefficients[1..]
        .iter()
        .all(|&coefficient| coefficient == 0)
    {
        return [idct_dc(coefficients[0].wrapping_mul(quantisation[0] as i16)); 64];
    }
    let dequantised = std::array::from_fn(|i| coefficients[i].wrapping_mul(quantisation[i] as i16));
    idct_block(&dequantised)
}

/// Constant value of a DC-only plane, with the same rounding as the full inverse DCT.
fn idct_dc(dc: i16) -> u8 {
    clamp_u8(128 + ((i32::from(dc) + 4) >> 3))
}

// Process adjacent columns together so the compiler can vectorize independent transforms.
fn idct_columns<const ROWS: usize>(coefficients: &[i16; 64]) -> [i32; 64] {
    let mut intermediate = [0; 64];
    for column in 0..8 {
        let d = std::array::from_fn(|row| {
            if row < ROWS {
                i32::from(coefficients[row * 8 + column])
            } else {
                0
            }
        });
        let r = idct_1d(d);
        let x0 = r.x0.wrapping_add(512);
        let x1 = r.x1.wrapping_add(512);
        let x2 = r.x2.wrapping_add(512);
        let x3 = r.x3.wrapping_add(512);
        intermediate[column] = (x0 + r.t3) >> 10;
        intermediate[56 + column] = (x0 - r.t3) >> 10;
        intermediate[8 + column] = (x1 + r.t2) >> 10;
        intermediate[48 + column] = (x1 - r.t2) >> 10;
        intermediate[16 + column] = (x2 + r.t1) >> 10;
        intermediate[40 + column] = (x2 - r.t1) >> 10;
        intermediate[24 + column] = (x3 + r.t0) >> 10;
        intermediate[32 + column] = (x3 - r.t0) >> 10;
    }
    intermediate
}

/// 8x8 inverse DCT on dequantised coefficients, in natural order.
fn idct_block(coefficients: &[i16; 64]) -> [u8; 64] {
    let intermediate = if coefficients[32..].iter().all(|&value| value == 0) {
        idct_columns::<4>(coefficients)
    } else {
        idct_columns::<8>(coefficients)
    };
    let mut output = [0u8; 64];
    for row in 0..8 {
        let v = [
            intermediate[row * 8],
            intermediate[row * 8 + 1],
            intermediate[row * 8 + 2],
            intermediate[row * 8 + 3],
            intermediate[row * 8 + 4],
            intermediate[row * 8 + 5],
            intermediate[row * 8 + 6],
            intermediate[row * 8 + 7],
        ];
        let r = idct_1d(v);
        let bias = 65_536 + (128 << 17);
        let x0 = r.x0.wrapping_add(bias);
        let x1 = r.x1.wrapping_add(bias);
        let x2 = r.x2.wrapping_add(bias);
        let x3 = r.x3.wrapping_add(bias);
        output[row * 8] = clamp_u8((x0 + r.t3) >> 17);
        output[row * 8 + 7] = clamp_u8((x0 - r.t3) >> 17);
        output[row * 8 + 1] = clamp_u8((x1 + r.t2) >> 17);
        output[row * 8 + 6] = clamp_u8((x1 - r.t2) >> 17);
        output[row * 8 + 2] = clamp_u8((x2 + r.t1) >> 17);
        output[row * 8 + 5] = clamp_u8((x2 - r.t1) >> 17);
        output[row * 8 + 3] = clamp_u8((x3 + r.t0) >> 17);
        output[row * 8 + 4] = clamp_u8((x3 - r.t0) >> 17);
    }
    output
}

const FLOAT2FIXED_1_402: i32 = 5743 << 8;
const FLOAT2FIXED_0_71414: i32 = 2925 << 8;
const FLOAT2FIXED_0_34414: i32 = 1410 << 8;
const FLOAT2FIXED_1_772: i32 = 7258 << 8;

/// All pixels in a type-0 tile share chroma. Round the fixed-point offsets
/// once, then add to the luma lanes before saturating to BGRA.
fn constant_chroma_tile(y: &[u8; 64], cb: u8, cr: u8) -> [u8; TILE_BYTES] {
    let cb = i32::from(cb) - 128;
    let cr = i32::from(cr) - 128;
    let round = |offset: i32| ((offset + (1 << 19)) >> 20) as i16;
    let blue = round(cb * FLOAT2FIXED_1_772);
    let green = round(cr * -FLOAT2FIXED_0_71414 + ((cb * -FLOAT2FIXED_0_34414) & !0xFFFF));
    let red = round(cr * FLOAT2FIXED_1_402);
    // Each rounded offset fits in -227..=225. At most one term is non-zero,
    // so the two saturating byte operations exactly implement clamp(Y + offset).
    let adjust = |luma: u8, offset: i16| {
        luma.saturating_add(offset.max(0) as u8)
            .saturating_sub((-offset).max(0) as u8)
    };
    let mut tile = [0; TILE_BYTES];
    for i in 0..TILE_PIXELS {
        tile[4 * i] = adjust(y[i], blue);
        tile[4 * i + 1] = adjust(y[i], green);
        tile[4 * i + 2] = adjust(y[i], red);
        tile[4 * i + 3] = 255;
    }
    tile
}

/// stb_image's fixed-point YCbCr to BGRA conversion.
fn ycbcr_to_bgra(y: u8, cb: u8, cr: u8) -> [u8; 4] {
    let y_fixed = (i32::from(y) << 20) + (1 << 19);
    let cb = i32::from(cb) - 128;
    let cr = i32::from(cr) - 128;
    let r = (y_fixed + cr * FLOAT2FIXED_1_402) >> 20;
    let g =
        (y_fixed + cr * -FLOAT2FIXED_0_71414 + ((cb * -FLOAT2FIXED_0_34414) & !0xFFFFi32)) >> 20;
    let b = (y_fixed + cb * FLOAT2FIXED_1_772) >> 20;
    [clamp_u8(b), clamp_u8(g), clamp_u8(r), 255]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_transforms_match_the_scalar_transform_on_sparse_and_dense_blocks() {
        for rows in 1..=8 {
            for seed in 0usize..32 {
                let block: [i16; 64] = std::array::from_fn(|i| {
                    if i / 8 < rows && !(i % 8 + seed).is_multiple_of(3) {
                        ((i * 193 + seed * 131) % 1021) as i16 - 510
                    } else {
                        0
                    }
                });
                let mut expected = [0; 64];
                for col in 0..8 {
                    let d: [i32; 8] = std::array::from_fn(|row| i32::from(block[row * 8 + col]));
                    let r = idct_1d(d);
                    let values = [
                        r.x0 + r.t3,
                        r.x1 + r.t2,
                        r.x2 + r.t1,
                        r.x3 + r.t0,
                        r.x3 - r.t0,
                        r.x2 - r.t1,
                        r.x1 - r.t2,
                        r.x0 - r.t3,
                    ];
                    for (row, value) in values.into_iter().enumerate() {
                        expected[8 * row + col] = (value + 512) >> 10;
                    }
                }
                assert_eq!(idct_columns::<8>(&block), expected);
                if rows <= 4 {
                    assert_eq!(idct_columns::<4>(&block), expected);
                }
            }
        }
    }

    #[test]
    fn dc_prefix_matches_general_decoder_and_preserves_following_bits() {
        for first in 0..=255u8 {
            for suffix in [0x00, 0x69, 0xff] {
                let bytes = [first, suffix, 0x95];
                for len in 1..=bytes.len() {
                    for offset in 0..8 {
                        let mut fast = BitReader::new(&bytes[..len]);
                        let mut general = BitReader::new(&bytes[..len]);
                        fast.read(offset).unwrap();
                        general.read(offset).unwrap();
                        let actual = read_dc_rice(&mut fast);
                        let expected = read_dc_rice_long_or_tail(&mut general);
                        assert_eq!(actual, expected);
                        loop {
                            let bit = fast.read(1).ok();
                            assert_eq!(bit, general.read(1).ok());
                            if bit.is_none() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn tile_transfers_match_pixel_reference_across_clipped_edges() {
        let (width, height) = (19, 17);
        let mut decoder = AdaptiveDctDecoder::new(width, height, PixelFormat::bgra8888());
        let stride = usize::from(width) * 4;
        let tile = std::array::from_fn(|i| i as u8);
        for rect in [
            Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            Rect {
                x: 3,
                y: 5,
                width: 15,
                height: 11,
            },
            Rect {
                x: 18,
                y: 16,
                width: 1,
                height: 1,
            },
        ] {
            for row in 0..3 {
                for col in 0..3 {
                    decoder.framebuffer.fill(0x79);
                    let mut expected = decoder.framebuffer.clone();
                    let (left, top) = tile_origin(rect, col, row);
                    for y in usize::from(rect.y)..usize::from(rect.y + rect.height) {
                        for x in usize::from(rect.x)..usize::from(rect.x + rect.width) {
                            if (left..left + TILE).contains(&x) && (top..top + TILE).contains(&y) {
                                let dest = y * stride + x * 4;
                                let src = ((y - top) * TILE + x - left) * 4;
                                expected[dest..dest + 4].copy_from_slice(&tile[src..src + 4]);
                            }
                        }
                    }
                    decoder.blit_tile(rect, col, row, &tile);
                    assert_eq!(decoder.framebuffer, expected);

                    let mut actual = [0xff; TILE_BYTES];
                    decoder.read_tile(rect, left / TILE, top / TILE, &mut actual);
                    for (i, rgba) in actual.as_chunks::<4>().0.iter().enumerate() {
                        let (x, y) = (left + i % TILE, top + i / TILE);
                        if x < usize::from(width) && y < usize::from(height) {
                            let src = y * stride + x * 4;
                            assert_eq!(rgba, &expected[src..src + 4]);
                        } else {
                            assert_eq!(rgba, &[0xff; 4]);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn bit_window_matches_msb_reader_across_refills_and_short_tails() {
        let input = [0x9a, 0xc3, 0xf5, 0x18, 0x12, 0xf8, 0xa7, 0xed, 0x48, 0x73];
        for len in 0..=input.len() {
            for start in 0..=len * 8 {
                for width in 0..=32 {
                    let mut reader = BitReader::new(&input[..len]);
                    for _ in 0..start {
                        reader.read(1).unwrap();
                    }
                    if start + width > len * 8 {
                        assert!(reader.read(width as u8).is_err());
                        if start < len * 8 {
                            assert_eq!(
                                reader.read(1).unwrap(),
                                u32::from(input[start / 8] >> (7 - start % 8) & 1)
                            );
                        }
                    } else {
                        let expected = (start..start + width).fold(0u32, |v, i| {
                            (v << 1) | u32::from(input[i / 8] >> (7 - i % 8) & 1)
                        });
                        assert_eq!(reader.read(width as u8).unwrap(), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn short_ac_tables_cover_exact_prefixes_in_both_zigzag_ranges() {
        for (early, table) in [(true, &EARLY_AC), (false, &LATE_AC)] {
            let mut specified = [false; 256];
            let mut check = |code: usize, len: u8, advance: u8, coefficient: i8| {
                for suffix in 0..1 << (8 - len) {
                    let i = (code << (8 - len)) | suffix;
                    assert!(!specified[i]);
                    specified[i] = true;
                    let symbol = table[i];
                    assert_eq!(
                        (symbol.bits, symbol.advance, symbol.coefficient),
                        (len, advance, coefficient)
                    );
                }
            };
            check(0b000, 3, 1, 0);
            check(0b010, 3, 1, 1);
            check(0b011, 3, 1, -1);
            check(0b0010, 4, 64, 0);
            for run in 0..3 {
                check(0b001100 | run, 6, 3 + run as u8, 0);
            }
            // Emit the prefix as a sequence of grammar tokens. Every
            // possible eight-bit lookahead must select exactly one entry
            // or fall through to the general decoder.
            for q in 0..6 {
                let width = if early {
                    if q < 4 { 2 } else { 3 }
                } else {
                    (q + 1).min(3)
                };
                for value in 0..1 << width {
                    for sign in [false, true] {
                        let mut bits = Bits::new();
                        bits.push_bit(true);
                        for _ in 0..q {
                            bits.push_bit(true);
                        }
                        bits.push_bit(false);
                        bits.push(value, width);
                        bits.push_bit(sign);
                        if bits.bits.len() > 8 {
                            continue;
                        }
                        let magnitude = if early {
                            2 + q as i8 * 4
                        } else {
                            (2 << q) as i8
                        };
                        let signed = magnitude + value as i8;
                        let code = bits.bits.iter().fold(0, |v, &b| (v << 1) | usize::from(b));
                        check(
                            code,
                            bits.bits.len() as u8,
                            1,
                            if sign { -signed } else { signed },
                        );
                    }
                }
            }
            for (symbol, expected) in table.iter().zip(specified) {
                assert_eq!(symbol.bits != 0, expected);
            }
        }
    }

    #[test]
    fn grouped_end_marker_respects_the_end_of_the_luma_block() {
        for last in 1..=63 {
            let mut bits = Bits::new();
            bits.push(0b1000, 4); // Reuse chroma, first threshold, zero DC.
            for _ in 1..=last {
                bits.push(0b010, 3); // +1 in either AC grammar.
            }
            if last < 63 {
                bits.push(0b0010, 4);
            }
            // The next tile may begin with the same four bits as an end marker.
            bits.push(0b0010_1010_0110_1001, 16);
            let bytes = bits.bytes();
            let mut reader = BitReader::new(&bytes);
            let mut planes = [0; 192];
            decode_new_coefficients(
                &mut reader,
                &mut planes,
                &AcSteps::new(15),
                &AcSteps::new(25),
            )
            .unwrap();
            for k in 1..64 {
                let expected = if k <= last { ac_step(k, 15) } else { 0 };
                assert_eq!(planes[ZIGZAG[k]], expected);
            }
            assert_eq!(reader.read(16), Ok(0x2a69));
        }
    }

    #[test]
    fn grouped_ac_preserves_thresholds_grammar_boundaries_and_following_bits() {
        for maximum in [0, 2, 5, 6, 14, 15, 16, 62, 63, 64, 255] {
            for end in 1..=64 {
                let mut bits = Bits::new();
                bits.push(0b1000, 4); // Reuse chroma, first threshold, zero DC difference.
                let mut expected = [0; 192];
                for k in 1..end {
                    let negative = k % 2 == 0;
                    // Prefix 10, suffix value 1, sign: magnitude 3 in both grammars.
                    bits.push(0b10, 2);
                    bits.push(1, if k <= 5 { 2 } else { 1 });
                    bits.push_bit(negative);
                    let scaled = 3 * ac_step(k, maximum);
                    expected[ZIGZAG[k]] = if negative { -scaled } else { scaled };
                }
                if end < 64 {
                    bits.push(0b0010, 4);
                }
                bits.push(0b10101, 5);
                let bytes = bits.bytes();
                let mut reader = BitReader::new(&bytes);
                let mut planes = [0; 192];
                assert_eq!(
                    decode_new_coefficients(
                        &mut reader,
                        &mut planes,
                        &AcSteps::new(maximum),
                        &AcSteps::new(0)
                    ),
                    Ok(maximum)
                );
                assert_eq!(planes, expected);
                assert_eq!(reader.read(5), Ok(0b10101));
            }
        }
    }

    struct Bits {
        bits: Vec<u8>,
    }

    impl Bits {
        fn new() -> Self {
            Self { bits: Vec::new() }
        }

        fn push(&mut self, value: u32, count: u8) {
            for shift in (0..count).rev() {
                self.bits.push(((value >> shift) & 1) as u8);
            }
        }

        fn push_bit(&mut self, value: bool) {
            self.bits.push(u8::from(value));
        }

        fn bytes(&self) -> Vec<u8> {
            let mut out = vec![0u8; self.bits.len().div_ceil(8)];
            for (index, bit) in self.bits.iter().enumerate() {
                if *bit != 0 {
                    out[index >> 3] |= 1 << (7 - (index & 7));
                }
            }
            out
        }
    }

    fn push_command(bits: &mut Bits, command: u8, count: usize) {
        bits.push(u32::from(command), 3);
        if count == 1 {
            bits.push_bit(false);
        } else if count <= 16 {
            bits.push_bit(true);
            bits.push((count - 2) as u32, 4);
        } else {
            assert!(count <= 144);
            bits.push_bit(true);
            bits.push(0xF, 4);
            bits.push((count - 17) as u32, 8);
        }
    }

    fn push_dc_rice(bits: &mut Bits, magnitude: u32) {
        if magnitude == 0 {
            bits.push(0, 2);
            return;
        }
        assert!(magnitude > 0);
        let quotient = match magnitude {
            1 => 0,
            2..=3 => 1,
            4..=7 => 2,
            _ => 3 + (magnitude - 8) / 8,
        };
        for _ in 0..quotient {
            bits.push_bit(true);
        }
        bits.push_bit(false);
        match quotient {
            0 => bits.push_bit(true),
            1 => bits.push(magnitude - 2, 1),
            2 => bits.push(magnitude - 4, 2),
            _ => bits.push((magnitude - 8) % 8, 3),
        }
        bits.push_bit(false); // positive
    }

    fn push_dc_tile(bits: &mut Bits, y_magnitude: u32) {
        bits.push_bit(false); // not a duplicate
        bits.push_bit(false); // decode chroma DC
        bits.push_bit(false); // use threshold1
        push_dc_rice(bits, 0); // Cb
        push_dc_rice(bits, 0); // Cr
        push_dc_rice(bits, y_magnitude);
        bits.push_bit(false); // small / zero sub-code
        bits.push(1, 2); // end of block
        bits.push_bit(false);
    }

    fn push_skip_bit(bits: &mut Bits) {
        bits.push_bit(false);
    }

    fn make_type0(commands: &Bits, coefficients: &Bits) -> Vec<u8> {
        let command_bytes = commands.bytes();
        let command_bytes = if command_bytes.is_empty() {
            vec![0]
        } else {
            command_bytes
        };
        let offset = 6 + command_bytes.len();
        let mut message = vec![
            0,
            0x0f,
            0x19,
            ((offset >> 16) & 0xFF) as u8,
            ((offset >> 8) & 0xFF) as u8,
            (offset & 0xFF) as u8,
        ];
        message.extend_from_slice(&command_bytes);
        message.extend_from_slice(&coefficients.bytes());
        message
    }

    fn framed(message: &[u8]) -> Vec<u8> {
        let mut data = (message.len() as u32).to_be_bytes().to_vec();
        data.extend_from_slice(message);
        data
    }

    fn rect(width: u16, height: u16) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    fn type2_message(y: u8, cbcr: u8) -> Vec<u8> {
        let mut message = vec![2u8];
        message.extend_from_slice(&[y; 64]);
        message.extend_from_slice(&[cbcr; 64]);
        message
    }

    fn decode_dc_tile(width: u16, height: u16, y_magnitude: u32) -> Vec<u8> {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 5, 1);
        let mut coefficients = Bits::new();
        push_dc_tile(&mut coefficients, y_magnitude);
        let message = make_type0(&commands, &coefficients);
        decode_apple_dct_message(&message, width, height, &PixelFormat::bgra8888()).unwrap()
    }

    #[test]
    fn sparse_bases_overwrite_and_clear_across_page_boundaries() {
        let base = |cb| TileBase {
            y: [0; 64],
            cb,
            cr: 0,
            threshold: 0,
        };
        let mut bases = TileBases::default();
        for (index, cb) in [(63, 1), (64, 2), (2048, 3), (64, 4)] {
            bases.set(index, Some(base(cb)));
        }
        bases.set(63, None);
        bases.set(4096, None);
        assert!(bases.get(63).is_none());
        assert!(bases.get(65).is_none());
        assert_eq!(bases.get(64).unwrap().cb, 4);
        assert_eq!(bases.get(2048).unwrap().cb, 3);
        bases.clear();
        assert!(bases.get(64).is_none());
        assert!(bases.get(2048).is_none());
    }

    #[test]
    fn bit_reader_reads_msb_first() {
        let mut reader = BitReader::new(&[0b1011_0010, 0b0100_0001]);
        assert_eq!(reader.read(4).unwrap(), 0b1011);
        assert_eq!(reader.read(8).unwrap(), 0b0010_0100);
        assert_eq!(reader.read(4).unwrap(), 0b0001);
        assert!(reader.read(1).is_err());
    }

    #[test]
    fn reads_all_run_length_forms() {
        let mut bits = Bits::new();
        bits.push_bit(false);
        bits.push_bit(true);
        bits.push(0, 4);
        bits.push_bit(true);
        bits.push(0xE, 4);
        bits.push_bit(true);
        bits.push(0xF, 4);
        bits.push(0x05, 8);
        bits.push_bit(true);
        bits.push(0xF, 4);
        bits.push(0xBA, 8);
        bits.push(0x01, 8);
        bits.push_bit(true);
        bits.push(0xF, 4);
        bits.push(0x81, 8);
        bits.push(0x81, 8);
        bits.push(0x02, 8);

        let bytes = bits.bytes();
        let mut reader = BitReader::new(&bytes);
        assert_eq!(read_num_boxes(&mut reader).unwrap(), 1);
        assert_eq!(read_num_boxes(&mut reader).unwrap(), 2);
        assert_eq!(read_num_boxes(&mut reader).unwrap(), 16);
        assert_eq!(read_num_boxes(&mut reader).unwrap(), 22);
        assert_eq!(read_num_boxes(&mut reader).unwrap(), 203);
        assert_eq!(
            read_num_boxes(&mut reader).unwrap(),
            17 + 1 + 128 + (2 << 14)
        );
    }

    #[test]
    fn default_quant_tables_match_vnc_kit() {
        assert_eq!(DEFAULT_QUANT_Y[0], 0x10);
        assert_eq!(DEFAULT_QUANT_Y[63], 0x4b);
        assert_eq!(DEFAULT_QUANT_CBCR[0], 0x13);
        assert_eq!(DEFAULT_QUANT_CBCR[63], 0x63);
        assert_eq!(DEFAULT_QUANT_Y.len(), 64);
        assert_eq!(DEFAULT_QUANT_CBCR.len(), 64);
    }

    #[test]
    fn unaligned_repeats_do_not_propagate_stale_columns() {
        for (x, y) in [(2, 0), (2, 3), (7, 7)] {
            let mut d = AdaptiveDctDecoder::new(48, 24, PixelFormat::bgra8888());
            d.framebuffer.fill(0x65);
            let area = Rect {
                x,
                y,
                width: 40,
                height: 16,
            };
            let mut cmds = Bits::new();
            push_skip_bit(&mut cmds);
            push_command(&mut cmds, 0, 1);
            push_command(&mut cmds, 1, 4);
            push_command(&mut cmds, 2, 5);
            d.decode_message(&make_type0(&cmds, &Bits::new()), area)
                .unwrap();
            let stale: Vec<_> = (x..x + 40)
                .filter(|&col| d.framebuffer[usize::from(y * 48 + col) * 4] != 255)
                .collect();
            assert!(stale.is_empty(), "stale columns {stale:?}");
            for (i, pixel) in d.framebuffer.as_chunks::<4>().0.iter().enumerate() {
                let inside = (x..x + 40).contains(&(i as u16 % 48))
                    && (y..y + 16).contains(&(i as u16 / 48));
                assert_eq!(*pixel, [if inside { 255 } else { 0x65 }; 4]);
            }

            // Refine the first tile, then propagate it across and down.
            let first = usize::from(y * 48 + x) * 4;
            d.framebuffer[first] = 17;
            d.decode_message(&[1, 0, 0, 0x2a, 0xaa, 0xa0], area)
                .unwrap();
            assert_eq!(
                d.refinement_damage(),
                &[
                    Rect {
                        x: x + 8,
                        y,
                        width: 32,
                        height: 8
                    },
                    Rect {
                        x,
                        y: y + 8,
                        width: 40,
                        height: 8
                    }
                ]
            );
            for row in 0..2 {
                for col in 0..5 {
                    assert_eq!(d.framebuffer[first + (row * 48 + col) * 8 * 4], 17);
                }
            }
        }
    }

    #[test]
    fn bulk_runs_match_single_commands_for_text_and_clipped_edges() {
        for command in 0..=2 {
            for (x, y, width) in [
                (8, 8, 33),
                (8, 8, 39),
                (8, 8, 40),
                (10, 11, 40),
                (10, 11, 39),
            ] {
                for height in [17, 23, 24] {
                    let area = Rect {
                        x,
                        y,
                        width,
                        height,
                    };
                    let decode = |bulk| {
                        let mut d = AdaptiveDctDecoder::new(53, 35, PixelFormat::bgra8888());
                        for (i, b) in d.framebuffer.iter_mut().enumerate() {
                            *b = i as u8;
                        }
                        let mut cmds = Bits::new();
                        let mut data = Bits::new();
                        push_skip_bit(&mut cmds);
                        push_command(&mut cmds, 3, 5);
                        for i in 0..5 {
                            data.push(0x81, 8);
                            for row in 1..7 {
                                data.push(255 ^ (1 << ((row + i) % 8)), 8);
                            }
                        }
                        if bulk {
                            push_command(&mut cmds, command, 10);
                        } else {
                            for _ in 0..10 {
                                push_command(&mut cmds, command, 1);
                            }
                        }
                        d.decode_message(&make_type0(&cmds, &data), area).unwrap();
                        d
                    };
                    let mut bulk = decode(true);
                    let mut single = decode(false);
                    assert_eq!(bulk.framebuffer(), single.framebuffer());
                    assert_eq!(bulk.refinement_sources, single.refinement_sources);
                    assert_eq!(bulk.tile_generations, single.tile_generations);
                    for d in [&mut bulk, &mut single] {
                        d.decode_message(&[1, 0, 0, 0, 0x2a, 0xaa, 0xa8], area)
                            .unwrap();
                    }
                    assert_eq!(bulk.framebuffer(), single.framebuffer());
                }
            }
        }
    }

    #[test]
    fn sparse_refinement_preserves_gaps_and_detects_short_tails() {
        let mut d = AdaptiveDctDecoder::new(321, 16, PixelFormat::bgra8888());
        let area = rect(321, 16);
        d.framebuffer[..321 * 8 * 4].fill(255);
        d.set_source(41, (0, 0));
        d.set_source(81, (40, 0));
        let mut tags = Bits::new();
        for i in 0..82 {
            tags.push(if i == 41 || i == 81 { 2 } else { 0 }, 2);
        }
        let mut msg = vec![1, 0, 0];
        msg.extend(tags.bytes());
        assert_eq!(
            d.decode_message_damage(&msg, area).unwrap(),
            Some(Rect {
                x: 0,
                y: 8,
                width: 321,
                height: 8
            })
        );
        assert_eq!(
            d.refinement_damage(),
            &[
                Rect {
                    x: 0,
                    y: 8,
                    width: 8,
                    height: 8
                },
                Rect {
                    x: 320,
                    y: 8,
                    width: 1,
                    height: 8
                }
            ]
        );
        assert!(
            d.framebuffer[321 * 8 * 4 + 32..321 * 9 * 4 - 4]
                .iter()
                .all(|b| *b == 0)
        );
        msg.pop();
        assert!(d.decode_message(&msg, area).is_err());
    }

    #[test]
    fn sparse_refinement_reports_only_tiles_written() {
        let mut decoder = AdaptiveDctDecoder::new(16, 8, PixelFormat::bgra8888());
        let tile = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let whole = Rect { width: 16, ..tile };

        decoder
            .decode_message(&[0, 15, 25, 0, 0, 7, 0x50, 0, 0x10, 0, 0], tile)
            .unwrap();
        let damage = decoder
            .decode_message_damage(&[1, 1, 1, 0x41, 0x84, 0, 0, 0], whole)
            .unwrap();
        assert_eq!(damage, Some(tile));
        assert_eq!(&decoder.framebuffer()[..4], &[125, 129, 134, 255]);
        assert_eq!(
            decoder.decode_message_damage(&[1, 1, 1, 0], whole).unwrap(),
            None
        );
    }

    #[test]
    fn pure_dc_fast_path_matches_full_idct_for_all_values() {
        let mut block = [0i16; 64];
        for value in i16::MIN..=i16::MAX {
            block[0] = value;
            assert_eq!(reconstruct_plane(&block, &[1; 64]), idct_block(&block));
        }
    }

    #[test]
    fn constant_chroma_matches_scalar_for_every_y_cb_cr_triple() {
        for start in [0, 64, 128, 192] {
            let y = std::array::from_fn(|i| start + i as u8);
            for cb in 0..=255 {
                for cr in 0..=255 {
                    let tile = constant_chroma_tile(&y, cb, cr);
                    for (&luma, pixel) in y.iter().zip(tile.as_chunks::<4>().0) {
                        assert_eq!(*pixel, ycbcr_to_bgra(luma, cb, cr));
                    }
                }
            }
        }
    }

    #[test]
    fn type0_chroma_fast_path_matches_full_transform_with_ac_luma() {
        let decoder = AdaptiveDctDecoder::new(8, 8, PixelFormat::bgra8888());
        let mut planes: Planes = [0; 192];
        planes[0] = -20;
        planes[ZIGZAG[5]] = 12;
        planes[64] = -37;
        planes[128] = 51;

        let coefficients = planes.as_chunks::<64>().0;
        let [y, cb, cr] = std::array::from_fn(|plane| {
            let table = if plane == 0 {
                &decoder.quant_y
            } else {
                &decoder.quant_cbcr
            };
            let dequantised =
                std::array::from_fn(|i| coefficients[plane][i].wrapping_mul(table[i] as i16));
            idct_block(&dequantised)
        });
        let mut expected = [0; TILE_BYTES];
        for (i, pixel) in expected.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *pixel = ycbcr_to_bgra(y[i], cb[i], cr[i]);
        }

        assert_eq!(decoder.idct_tile(&planes, true), expected);
        assert_eq!(decoder.idct_tile(&planes, false), expected);
    }

    #[test]
    fn decodes_a_dc_only_tile() {
        let pixels = decode_dc_tile(8, 8, 4);
        assert_eq!(pixels.len(), 8 * 8 * 4);
        for pixel in pixels.as_chunks::<4>().0 {
            assert_eq!(*pixel, [120, 120, 120, 255]);
        }
    }

    #[test]
    fn backend_batches_match_software_even_if_a_later_submission_fails() {
        use crate::dct_backend::{DctBackend, DctJob};
        const WIDTH: u16 = 1025;
        const HEIGHT: u16 = 521;
        const COLUMNS: usize = (WIDTH as usize).div_ceil(8);
        const TILES: usize = COLUMNS * (HEIGHT as usize).div_ceil(8);
        struct Backend {
            frame: Vec<u8>,
            submitted: Vec<usize>,
            packed: bool,
            fail_last: bool,
            valid: Option<bool>,
        }
        impl DctBackend for Backend {
            fn begin(&mut self, w: u16, h: u16) -> bool {
                self.frame = vec![0x42; usize::from(w) * usize::from(h) * 4];
                true
            }
            fn supports_packed(&self) -> bool {
                self.packed
            }
            fn submit_packed(
                &mut self,
                jobs: &[crate::dct_backend::PackedDctJob],
                q: &[u8; 64],
            ) -> bool {
                assert!(self.packed);
                let decoded: Vec<_> = jobs
                    .iter()
                    .map(|j| {
                        let mut coeff = [0; 66];
                        for i in 0..64 {
                            let v = if i == 0 { j.dc } else { i16::from(j.ac[i]) };
                            coeff[i] = v.wrapping_mul(i16::from(q[i]));
                        }
                        coeff[64..].copy_from_slice(&j.chroma);
                        DctJob {
                            tile: j.tile,
                            coeff,
                        }
                    })
                    .collect();
                self.submit(&decoded)
            }
            fn submit(&mut self, jobs: &[DctJob]) -> bool {
                self.submitted.push(jobs.len());
                if self.fail_last && self.submitted.len() == 2 {
                    return false;
                }
                for job in jobs {
                    let c = &job.coeff;
                    let y = idct_block(c[..64].try_into().unwrap());
                    let pixels = constant_chroma_tile(&y, idct_dc(c[64]), idct_dc(c[65]));
                    let x = job.tile as usize % COLUMNS * 8;
                    let y = job.tile as usize / COLUMNS * 8;
                    for row in y..(y + 8).min(usize::from(HEIGHT)) {
                        let bytes = (usize::from(WIDTH) - x).min(8) * 4;
                        let offset = (row * usize::from(WIDTH) + x) * 4;
                        let from = (row - y) * 32;
                        self.frame[offset..offset + bytes]
                            .copy_from_slice(&pixels[from..from + bytes]);
                    }
                }
                true
            }
            fn finish(&mut self) -> Option<&mut [u8]> {
                Some(&mut self.frame)
            }
            fn end(&mut self, valid: bool) {
                self.valid = Some(valid);
            }
            fn publish(&mut self, _: u64) {}
        }
        for simple in [false, true] {
            let mut commands = Bits::new();
            let mut coefficients = Bits::new();
            push_skip_bit(&mut commands);
            let dct_tiles = TILES - 4;
            let mut remaining = dct_tiles;
            while remaining > 0 {
                let count = remaining.min(144);
                push_command(&mut commands, 5, count);
                remaining -= count;
            }
            // A clipped right edge may predict a full tile on the next row.
            // Include predictors outside i8 for late-failure reconstruction.
            for t in 0..dct_tiles {
                if t == 0 || simple && t % 7 == 0 {
                    push_dc_tile(&mut coefficients, 4);
                } else if simple || t == COLUMNS || t == COLUMNS + 1 {
                    coefficients.push_bit(true);
                } else {
                    coefficients.push(0, 3);
                    push_dc_rice(&mut coefficients, 1);
                    push_dc_rice(&mut coefficients, 2);
                    push_dc_rice(&mut coefficients, 1);
                    coefficients.push(0b010, 3);
                    coefficients.push(0b0010, 4);
                }
            }
            push_command(&mut commands, 1, 1);
            push_command(&mut commands, 0, 1);
            push_command(&mut commands, 1, 1);
            push_command(&mut commands, 2, 1);
            let message = make_type0(&commands, &coefficients);
            let bounds = rect(WIDTH, HEIGHT);
            let new_decoder = || AdaptiveDctDecoder::new(WIDTH, HEIGHT, PixelFormat::bgra8888());
            let mut reference = new_decoder();
            reference.decode_message(&message, bounds).unwrap();
            for (packed, fail_last) in [(true, false), (true, true), (false, false), (false, true)]
            {
                let mut backend = Backend {
                    frame: vec![],
                    submitted: vec![],
                    packed,
                    fail_last,
                    valid: None,
                };
                let mut decoder = new_decoder();
                let (_, native) = decoder
                    .decode_with_backend(&message, bounds, &mut backend)
                    .unwrap();
                if simple {
                    assert!(backend.submitted.is_empty());
                } else {
                    assert_eq!(backend.submitted, [8192, dct_tiles - 4 - 8192]);
                }
                assert_eq!(native, simple || !fail_last);
                assert_eq!(backend.valid, Some(native));
                assert!(decoder.framebuffer() == reference.framebuffer());
                if native {
                    assert!(backend.frame == reference.framebuffer());
                }
            }
        }
    }
    #[test]
    fn duplicate_command_copies_the_previous_tile() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 5, 2);
        let mut coefficients = Bits::new();
        push_dc_tile(&mut coefficients, 4);
        coefficients.push_bit(true); // duplicate the previous tile
        let message = make_type0(&commands, &coefficients);
        let pixels = decode_apple_dct_message(&message, 16, 8, &PixelFormat::bgra8888()).unwrap();
        assert_eq!(pixels[..4], [120, 120, 120, 255]);
        assert_eq!(pixels[8 * 4..8 * 4 + 4], [120, 120, 120, 255]);
    }

    #[test]
    fn repeated_coefficients_survive_literals_but_not_a_new_predictor() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 5, 1);
        push_command(&mut commands, 0, 1);
        push_command(&mut commands, 5, 3);
        let mut coefficients = Bits::new();
        push_dc_tile(&mut coefficients, 4);
        coefficients.push_bit(true);
        push_dc_tile(&mut coefficients, 4);
        coefficients.push_bit(true);
        let message = make_type0(&commands, &coefficients);
        let pixels = decode_apple_dct_message(&message, 40, 8, &PixelFormat::bgra8888()).unwrap();
        assert_eq!(
            [0, 1, 2, 3, 4].map(|i| pixels[i * 32]),
            [120, 255, 120, 112, 112]
        );
    }

    #[test]
    fn type2_updates_the_quantisation_tables() {
        let mut decoder = AdaptiveDctDecoder::new(8, 8, PixelFormat::bgra8888());
        decoder
            .decode_message(
                &type2_message(8, 8),
                Rect {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                },
            )
            .unwrap();
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 5, 1);
        let mut coefficients = Bits::new();
        push_dc_tile(&mut coefficients, 4);
        let message = make_type0(&commands, &coefficients);
        decoder.decode_message(&message, rect(8, 8)).unwrap();
        assert_eq!(&decoder.framebuffer()[..4], [124, 124, 124, 255]);
    }

    #[test]
    fn white_fill_command() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 0, 1);
        let message = make_type0(&commands, &Bits::new());
        let pixels = decode_apple_dct_message(&message, 8, 8, &PixelFormat::bgra8888()).unwrap();
        assert!(pixels.as_chunks::<4>().0.iter().all(|p| *p == [255; 4]));
    }

    #[test]
    fn solid_colour_fill_and_reuse() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 4, 2);
        let mut coefficients = Bits::new();
        coefficients.push(0, 2); // subtype 0, read one colour
        coefficients.push(128, 8); // Y
        coefficients.push(32, 6); // Cb
        coefficients.push(32, 6); // Cr
        coefficients.push(1, 2); // subtype 1, reuse the single colour
        let message = make_type0(&commands, &coefficients);
        let pixels = decode_apple_dct_message(&message, 16, 8, &PixelFormat::bgra8888()).unwrap();
        for pixel in pixels.as_chunks::<4>().0 {
            assert_eq!(*pixel, [128, 128, 128, 255]);
        }
    }

    #[test]
    fn one_bit_mask_fill() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 3, 1);
        let mut coefficients = Bits::new();
        coefficients.push(0, 8); // not all colour A
        coefficients.push(0xFF, 8);
        for _ in 1..8 {
            coefficients.push(0, 8);
        }
        let message = make_type0(&commands, &coefficients);
        let pixels = decode_apple_dct_message(&message, 8, 8, &PixelFormat::bgra8888()).unwrap();
        for column in 0..8 {
            assert_eq!(&pixels[column * 4..column * 4 + 4], [255, 255, 255, 255]);
        }
        for row in 1..8 {
            for column in 0..8 {
                let offset = (row * 8 + column) * 4;
                assert_eq!(&pixels[offset..offset + 4], [0, 0, 0, 255]);
            }
        }
    }

    #[test]
    fn two_colour_row_map_skips_masks_for_solid_rows() {
        // Command 3 uses colour A = white and colour B = black. The row map
        // 0x3F means rows 0 and 1 carry row masks, rows 2..7 are solid white;
        // only 16 mask bits follow the row map, not 64.
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 3, 1);
        let mut coefficients = Bits::new();
        coefficients.push(0x3F, 8);
        coefficients.push(0x00, 8); // row 0: all black
        coefficients.push(0x81, 8); // row 1: white at columns 0 and 7
        let message = make_type0(&commands, &coefficients);
        let pixels = decode_apple_dct_message(&message, 8, 8, &PixelFormat::bgra8888()).unwrap();
        for column in 0..8 {
            assert_eq!(&pixels[column * 4..column * 4 + 4], [0, 0, 0, 255]);
        }
        for column in 0..8 {
            let offset = 8 * 4 + column * 4;
            let expected = if column == 0 || column == 7 {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 255]
            };
            assert_eq!(&pixels[offset..offset + 4], expected);
        }
        for row in 2..8 {
            for column in 0..8 {
                let offset = (row * 8 + column) * 4;
                assert_eq!(&pixels[offset..offset + 4], [255, 255, 255, 255]);
            }
        }
    }

    #[test]
    fn two_colour_row_map_reads_masks_after_the_first_row() {
        // 0x80 fills only row 0 with colour A; rows 1..7 still read masks.
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 3, 1);
        let mut coefficients = Bits::new();
        coefficients.push(0x80, 8);
        for _ in 1..8 {
            coefficients.push(0x00, 8); // rows 1..7: all black
        }
        let message = make_type0(&commands, &coefficients);
        let pixels = decode_apple_dct_message(&message, 8, 8, &PixelFormat::bgra8888()).unwrap();
        for column in 0..8 {
            assert_eq!(&pixels[column * 4..column * 4 + 4], [255, 255, 255, 255]);
        }
        for row in 1..8 {
            for column in 0..8 {
                let offset = (row * 8 + column) * 4;
                assert_eq!(&pixels[offset..offset + 4], [0, 0, 0, 255]);
            }
        }
    }

    #[test]
    fn two_colour_command_reads_the_row_map_after_the_colours() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 4, 1);
        let mut coefficients = Bits::new();
        coefficients.push(2, 2); // subtype 2: read colours A and B
        coefficients.push(128, 8); // A: Y
        coefficients.push(32, 6); // A: Cb
        coefficients.push(32, 6); // A: Cr
        coefficients.push(64, 8); // B: Y
        coefficients.push(32, 6); // B: Cb
        coefficients.push(32, 6); // B: Cr
        coefficients.push(0x3F, 8); // rows 0..1 masked, rows 2..7 solid A
        coefficients.push(0x00, 8); // row 0: B
        coefficients.push(0xFF, 8); // row 1: A
        let message = make_type0(&commands, &coefficients);
        let pixels = decode_apple_dct_message(&message, 8, 8, &PixelFormat::bgra8888()).unwrap();
        for column in 0..8 {
            assert_eq!(&pixels[column * 4..column * 4 + 4], [64, 64, 64, 255]);
        }
        for row in 1..8 {
            for column in 0..8 {
                let offset = (row * 8 + column) * 4;
                assert_eq!(&pixels[offset..offset + 4], [128, 128, 128, 255]);
            }
        }
    }

    #[test]
    fn copies_the_previous_tile_in_raster_order() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 4, 1);
        push_command(&mut commands, 1, 1);
        let mut coefficients = Bits::new();
        coefficients.push(0, 2);
        coefficients.push(128, 8);
        coefficients.push(32, 6);
        coefficients.push(32, 6);
        let message = make_type0(&commands, &coefficients);
        let pixels = decode_apple_dct_message(&message, 16, 8, &PixelFormat::bgra8888()).unwrap();
        for pixel in pixels.as_chunks::<4>().0 {
            assert_eq!(*pixel, [128, 128, 128, 255]);
        }
    }

    #[test]
    fn copies_the_tile_above() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 4, 1);
        push_command(&mut commands, 2, 1);
        let mut coefficients = Bits::new();
        coefficients.push(0, 2);
        coefficients.push(128, 8);
        coefficients.push(32, 6);
        coefficients.push(32, 6);
        let message = make_type0(&commands, &coefficients);
        let pixels = decode_apple_dct_message(&message, 8, 16, &PixelFormat::bgra8888()).unwrap();
        for pixel in pixels.as_chunks::<4>().0 {
            assert_eq!(*pixel, [128, 128, 128, 255]);
        }
    }

    #[test]
    fn decodes_a_length_prefixed_rectangle() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 0, 1);
        let message = make_type0(&commands, &Bits::new());
        let data = framed(&message);
        let pixels = decode_apple_dct(&data, 8, 8, &PixelFormat::bgra8888()).unwrap();
        assert!(pixels.as_chunks::<4>().0.iter().all(|p| *p == [255; 4]));
    }

    #[test]
    fn refines_luma_and_chroma_then_replays_cache() {
        // Synthetic 8x8 messages decoded offline by Screens 5.9 VNCKit.
        // Each expected row repeats eight times in the reference framebuffer.
        let mut decoder = AdaptiveDctDecoder::new(8, 8, PixelFormat::bgra8888());
        let rect = rect(8, 8);
        let base = [0, 15, 25, 0, 0, 7, 0x50, 0, 0x10, 0, 0];
        decoder.decode_message(&base, rect).unwrap();
        let first = [1, 1, 1, 0x41, 0x84, 0, 0, 0];
        let second = [1, 2, 2, 0x41, 0xd4, 0xa0, 0, 0];
        let first_row = [
            0xff86817du32,
            0xff86817d,
            0xff84807d,
            0xff81807e,
            0xff7f8082,
            0xff7c8083,
            0xff7a7f83,
            0xff7a7f83,
        ]
        .map(u32::to_le_bytes)
        .concat();
        let second_row = [126, 126, 127, 128, 128, 129, 130, 130]
            .map(|y| [y, y, y, 255])
            .concat();
        for (message, row) in [
            (&first[..], &first_row),
            (&second[..], &second_row),
            (&[1, 0, 0, 0xc0, 0, 0x20], &first_row), // explicit slot 1
            (&[1, 0, 0, 0xe0], &second_row),         // next slot
            (&[1, 0, 0, 0], &second_row),            // skip
        ] {
            decoder.decode_message(message, rect).unwrap();
            assert_eq!(decoder.framebuffer(), row.repeat(8));
        }
        // Sequential refinement reads use the same one-based ring as base reads and writes.
        decoder.cache_last_read = MAX_CACHE_INDEX;
        decoder.decode_message(&[1, 0, 0, 0xe0], rect).unwrap();
        assert_eq!(decoder.cache_last_read, 1);
        assert_eq!(decoder.framebuffer(), first_row.repeat(8));
        decoder.invalidate_refinement_bases();
        assert!(decoder.decode_message(&first, rect).is_err());
    }

    #[test]
    fn replay_pixels_follow_quantisation_and_ring_overwrite() {
        let mut d = AdaptiveDctDecoder::new(8, 8, PixelFormat::bgra8888());
        let area = rect(8, 8);
        let mut planes = [0; 192];
        planes[0] = 16;
        d.store_refined(&planes);
        d.copy_from_cache(1, area, 0, 0).unwrap();
        let original = d.framebuffer.clone();
        d.framebuffer.fill(0);
        d.copy_from_cache(1, area, 0, 0).unwrap();
        assert_eq!(d.framebuffer, original);
        let mut tables = [1; 129];
        tables[0] = 2;
        tables[1] = 3;
        d.decode_type2(&tables).unwrap();
        d.copy_from_cache(1, area, 0, 0).unwrap();
        assert_eq!(d.framebuffer(), d.idct_tile(&planes, false));
        assert_ne!(d.framebuffer, original);
        d.cache_last_write = MAX_CACHE_INDEX;
        planes[0] = -16;
        d.store_refined(&planes);
        d.copy_from_cache(1, area, 0, 0).unwrap();
        assert_eq!(d.framebuffer(), d.idct_tile(&planes, false));
        assert!(d.copy_from_cache(2, area, 0, 0).is_err());
    }

    #[test]
    fn keeps_coefficient_cache_when_display_size_changes() {
        let mut decoder = AdaptiveDctDecoder::new(8, 8, PixelFormat::bgra8888());
        let base = [0, 15, 25, 0, 0, 7, 0x50, 0, 0x10, 0, 0];
        decoder.decode_message(&base, rect(8, 8)).unwrap();
        decoder
            .decode_message(&[1, 0, 0, 0x41, 0x84, 0, 0, 0], rect(8, 8))
            .unwrap();
        let cached = decoder.framebuffer().to_vec();

        decoder.resize(8, 16);
        let bottom = Rect {
            x: 0,
            y: 8,
            width: 8,
            height: 8,
        };
        assert!(
            decoder
                .decode_message(&[1, 0, 0, 0x40, 0, 0], rect(8, 8))
                .is_err()
        );
        decoder
            .decode_message(&[1, 0, 0, 0xc0, 0, 0x20], bottom)
            .unwrap();
        assert_eq!(&decoder.framebuffer()[8 * 8 * 4..], cached);
    }

    #[test]
    fn repeat_sources_follow_subrectangles_invalidation_and_resize() {
        let mut decoder = AdaptiveDctDecoder::new(32, 16, PixelFormat::bgra8888());
        let pair = Rect {
            x: 8,
            y: 8,
            width: 16,
            height: 8,
        };
        let repeat = [0, 15, 25, 0, 0, 8, 0x51, 0, 0, 0x10, 0, 0];
        decoder.decode_message(&repeat, pair).unwrap();
        assert_eq!(decoder.refinement_sources[6], (1, 1));
        decoder.invalidate_region(Rect {
            x: 16,
            width: 8,
            ..pair
        });
        assert_eq!(
            decoder
                .decode_message_damage(&[1, 0, 0, 0x20], pair)
                .unwrap(),
            None
        );
        decoder.decode_message(&repeat, pair).unwrap();
        decoder.resize(16, 8);
        assert_eq!(
            decoder
                .decode_message_damage(&[1, 0, 0, 0x20], rect(16, 8))
                .unwrap(),
            None
        );
        decoder.decode_message(&repeat, rect(16, 8)).unwrap();
        assert_eq!(decoder.refinement_sources[1], (0, 0));
        decoder
            .decode_message(&[0, 15, 25, 0, 0, 7, 0, 0], Rect { x: 8, ..rect(8, 8) })
            .unwrap();
        assert_eq!(decoder.refinement_sources[1], NO_SOURCE);
    }

    #[test]
    fn refreshes_a_horizontal_repeat_from_the_refined_source() {
        // The same two synthetic rectangles in Screens 5.9 produce a gray
        // 16x8 frame, then [132,126,131,255] across both halves.
        let mut decoder = AdaptiveDctDecoder::new(16, 8, PixelFormat::bgra8888());
        decoder
            .decode_message(&[0, 15, 25, 0, 0, 8, 0x51, 0, 0, 0x10, 0, 0], rect(16, 8))
            .unwrap();
        decoder
            .decode_message(&[1, 0, 0, 0x40, 0xa8, 0, 0], rect(16, 8))
            .unwrap();
        assert_eq!(decoder.framebuffer(), [132, 126, 131, 255].repeat(16 * 8));
        // A newer type-0 update invalidates the matched generation.
        decoder
            .decode_message(&[0, 15, 25, 0, 0, 7, 0x50, 0, 0x10, 0, 0], rect(8, 8))
            .unwrap();
        let before = decoder.framebuffer().to_vec();
        decoder
            .decode_message(&[1, 0, 0, 0x20], rect(16, 8))
            .unwrap();
        assert_eq!(decoder.framebuffer(), before);
    }

    #[test]
    fn refreshes_repeat_chains_and_vertical_copies_after_unrelated_base_updates() {
        let mut decoder = AdaptiveDctDecoder::new(16, 24, PixelFormat::bgra8888());
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 5, 1);
        push_command(&mut commands, 1, 2);
        push_command(&mut commands, 2, 1);
        let mut coefficients = Bits::new();
        for byte in [0, 0x10, 0, 0] {
            coefficients.push(byte, 8);
        }
        decoder
            .decode_message(&make_type0(&commands, &coefficients), rect(16, 16))
            .unwrap();
        decoder
            .decode_message(
                &[0, 15, 25, 0, 0, 7, 0, 0],
                Rect {
                    x: 0,
                    y: 16,
                    width: 8,
                    height: 8,
                },
            )
            .unwrap();
        decoder
            .decode_message(&[1, 0, 0, 0x40, 0xa8, 0, 0], rect(16, 8))
            .unwrap();
        decoder
            .decode_message(
                &[1, 0, 0, 0xa0],
                Rect {
                    x: 0,
                    y: 8,
                    width: 16,
                    height: 8,
                },
            )
            .unwrap();
        assert_eq!(
            &decoder.framebuffer()[..16 * 16 * 4],
            [132, 126, 131, 255].repeat(16 * 16)
        );
    }

    #[test]
    fn chroma_packing_matches_the_reference_at_the_last_ac() {
        let mut decoder = AdaptiveDctDecoder::new(8, 8, PixelFormat::bgra8888());
        decoder
            .decode_message(&[0, 15, 25, 0, 0, 7, 0x50, 0, 0x10, 0, 0], rect(8, 8))
            .unwrap();
        decoder
            .decode_message(&[1, 15, 0, 0x40, 0x7f, 0xf5, 0xc0, 0, 0], rect(8, 8))
            .unwrap();
        assert_eq!(decoder.framebuffer(), [128, 128, 128, 255].repeat(64));
    }

    #[test]
    fn reports_incomplete_and_unsupported_paths() {
        assert_eq!(
            decode_apple_dct(&[0, 0], 8, 8, &PixelFormat::bgra8888()).unwrap_err(),
            DecodeError::Incomplete
        );
        let mut decoder = AdaptiveDctDecoder::new(8, 8, PixelFormat::bgra8888());
        let before = decoder.framebuffer().to_vec();
        decoder
            .decode_message(&[1, 0, 0, 0x80], rect(8, 8))
            .unwrap();
        assert_eq!(decoder.framebuffer(), before);
        assert!(decode_apple_dct_message(&[], 8, 8, &PixelFormat::bgra8888()).is_err());
        assert!(decode_apple_dct_message(&[2; 128], 8, 8, &PixelFormat::bgra8888()).is_err());
        assert!(decode_apple_dct_message(&[9, 0, 0], 8, 8, &PixelFormat::bgra8888()).is_err());
    }

    #[test]
    fn rejects_non_32bpp_pixel_formats() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 0, 1);
        let message = make_type0(&commands, &Bits::new());
        assert!(decode_apple_dct_message(&message, 8, 8, &PixelFormat::rgb565()).is_err());
    }

    #[test]
    fn chroma_dc_rounds_previous_value_like_vnc_kit() {
        assert_eq!(chroma_dc(100, 0), 100);
        assert_eq!(chroma_dc(101, 0), 100);
        assert_eq!(chroma_dc(-100, 0), -100);
        assert_eq!(chroma_dc(-101, 0), -100);
        assert_eq!(chroma_dc(-3, 0), -2);
        assert_eq!(chroma_dc(0, 3), -6);
        assert_eq!(chroma_dc(i16::MIN, 0), i16::MIN);
    }

    #[test]
    fn next_tile_clears_ac_while_the_previous_tile_remains_refinable() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 5, 2);
        let mut coefficients = Bits::new();
        coefficients.push(0, 3); // New tile, new chroma, first threshold.
        push_dc_rice(&mut coefficients, 3);
        push_dc_rice(&mut coefficients, 2);
        push_dc_rice(&mut coefficients, 4);
        for code in [0b010, 0b011, 0b010] {
            coefficients.push(code, 3);
        }
        coefficients.push(0b0010, 4); // End of first block.
        coefficients.push(0b010, 3); // New tile, copy chroma, first threshold.
        push_dc_rice(&mut coefficients, 0);
        coefficients.push(0b0010, 4); // No AC in second block.

        let mut decoder = AdaptiveDctDecoder::new(16, 8, PixelFormat::bgra8888());
        decoder
            .decode_message(&make_type0(&commands, &coefficients), rect(16, 8))
            .unwrap();
        // Preserve the first three AC values unchanged during refinement.
        // Zigzag positions 1, 2 and 3 map to natural indices 1, 8 and 16.
        let mut refinement = Bits::new();
        refinement.push(3, 6);
        refinement.push(0, 5);
        let bytes = refinement.bytes();
        let first = decoder
            .bases
            .get(0)
            .unwrap()
            .refine(&mut BitReader::new(&bytes), 0, 0)
            .unwrap();
        let second = decoder
            .bases
            .get(1)
            .unwrap()
            .refine(&mut BitReader::new(&bytes), 0, 0)
            .unwrap();
        let mut expected = [0i16; 192];
        expected[0] = -4;
        expected[64] = -6;
        expected[128] = -4;
        assert_eq!(second, expected);
        expected[1] = 2;
        expected[8] = -2;
        expected[16] = 2;
        assert_eq!(first, expected);
    }

    #[test]
    fn new_tiles_predict_from_the_previous_tile() {
        let mut commands = Bits::new();
        push_skip_bit(&mut commands);
        push_command(&mut commands, 5, 2);
        let mut coefficients = Bits::new();
        push_dc_tile(&mut coefficients, 4);
        // Second tile sends a zero Y difference, so it must inherit Y = -4.
        coefficients.push_bit(false);
        coefficients.push_bit(false);
        coefficients.push_bit(false);
        push_dc_rice(&mut coefficients, 0);
        push_dc_rice(&mut coefficients, 0);
        push_dc_rice(&mut coefficients, 0);
        coefficients.push_bit(false);
        coefficients.push(1, 2);
        coefficients.push_bit(false);
        let message = make_type0(&commands, &coefficients);
        let pixels = decode_apple_dct_message(&message, 16, 8, &PixelFormat::bgra8888()).unwrap();
        assert_eq!(pixels[..4], [120, 120, 120, 255]);
        assert_eq!(pixels[8 * 4..8 * 4 + 4], [120, 120, 120, 255]);
    }

    #[test]
    #[ignore = "requires captured 1011 samples; set ADAPTIVE_DCT_SAMPLE_DIR"]
    fn decodes_captured_samples() {
        let directory =
            std::env::var("ADAPTIVE_DCT_SAMPLE_DIR").unwrap_or_else(|_| "/tmp/adaptive".into());
        let type2 = match std::fs::read(format!("{directory}/0_0_0x0.bin")) {
            Ok(data) => data,
            Err(_) => {
                eprintln!("sample not found in {directory}, skipping");
                return;
            }
        };
        let type0 = match std::fs::read(format!("{directory}/1_0_144x144.bin")) {
            Ok(data) => data,
            Err(_) => {
                eprintln!("type 0 sample not found in {directory}, skipping");
                return;
            }
        };
        assert_eq!(type2.len(), 129);
        assert_eq!(type0.len(), 841);

        let mut decoder = AdaptiveDctDecoder::new(144, 144, PixelFormat::bgra8888());
        decoder
            .decode_message(
                &type2,
                Rect {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                },
            )
            .expect("type 2");
        decoder
            .decode_message(&type0, rect(144, 144))
            .expect("type 0");

        let pixels = decoder.framebuffer();
        assert_eq!(pixels.len(), 144 * 144 * 4);
        // The sample covers all 324 tiles (315 new coefficient tiles, 7
        // two-colour fills, 1 repeat and 1 copy); a wrong command or
        // coefficient layout fails before this point. The checksum matches
        // VNCKit's own decode of this sample byte for byte, so it also locks
        // the fill row-map semantics.
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for byte in pixels {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        assert_eq!(hash, 0x366e_5ff4_4c07_f4f6);
        assert_eq!(&pixels[..4], &[95, 55, 83, 255]);
    }

    #[test]
    #[ignore = "requires the captured 4192x2624 stream sample; set ADAPTIVE_DCT_FAIL_SAMPLE"]
    fn decodes_captured_large_type0_sample() {
        let path = std::env::var("ADAPTIVE_DCT_FAIL_SAMPLE")
            .unwrap_or_else(|_| "/tmp/dct-fail.bin".into());
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(_) => {
                eprintln!("sample not found at {path}, skipping");
                return;
            }
        };
        // The rect is 4192x2624 at +6320+336; the minimal framebuffer is
        // 10512x2960. The message has 171,872 tiles and must consume the whole
        // length-prefixed payload.
        let mut decoder = AdaptiveDctDecoder::new(10_512, 2_960, PixelFormat::bgra8888());
        let consumed = decoder
            .decode_rect(
                &data,
                Rect {
                    x: 6320,
                    y: 336,
                    width: 4192,
                    height: 2624,
                },
            )
            .expect("large type 0 sample");
        assert_eq!(consumed, data.len());

        let stride = 10_512 * 4;
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for row in 0..2624usize {
            let start = (336 + row) * stride + 6320 * 4;
            for byte in &decoder.framebuffer()[start..start + 4192 * 4] {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(0x100_0000_01b3);
            }
        }
        // Byte-exact match with VNCKit's decoder output for the same sample.
        assert_eq!(hash, 0x83ae_a03d_e560_9a22);
    }
}
