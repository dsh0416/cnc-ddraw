//! Cross-format CPU blits. Sampling and color conversion use the original pixel layout for keys.

use fearless_simd::{dispatch, Level, Simd};
use windows::Win32::{Foundation::RECT, Graphics::Gdi::PALETTEENTRY};

use super::{indexed, indexed::Palette, keys, true_color, BltOptions, Format, SurfaceData};
use crate::simd_blit::KeyRange;

const INDEXED: u32 = Format::Indexed as u32;
const RGB555: u32 = Format::Rgb555 as u32;
const RGB565: u32 = Format::Rgb565 as u32;
const XRGB: u32 = Format::Xrgb as u32;
// A block holds a full byte vector even at AVX-512, with room for four bytes per pixel.
const BLOCK_PIXELS: usize = 64;

#[allow(clippy::too_many_arguments)]
pub(super) fn blit(
    dst: &mut SurfaceData,
    dest: RECT,
    source: &[u8],
    pitch: usize,
    src_format: Format,
    src_palette: Option<&[PALETTEENTRY; 256]>,
    src: RECT,
    opts: BltOptions,
) {
    let dst_format = dst.format;
    let src_key = opts.src_key.and_then(|key| keys::bounded(key, src_format));
    let dst_key = match opts.dst_key {
        Some(key) => {
            let Some(key) = keys::bounded(key, dst_format) else {
                return;
            };
            Some(key)
        }
        None => None,
    };
    let src_width = (src.right - src.left) as usize;
    let dst_width = (dest.right - dest.left) as usize;
    let src_height = (src.bottom - src.top) as usize;
    let dst_height = (dest.bottom - dest.top) as usize;
    let dst_pitch = dst.storage.pitch;
    let src_start = src.top as usize * pitch + src.left as usize * src_format.bytes();
    let dst_start = dest.top as usize * dst_pitch + dest.left as usize * dst_format.bytes();
    let mut blit = Conversion {
        source: &source[src_start..],
        dest: &mut dst.pixel_slice_mut()[dst_start..],
        src_pitch: pitch,
        dst_pitch,
        src_width,
        dst_width,
        src_height,
        dst_height,
        mirror_lr: opts.mirror_lr,
        mirror_ud: opts.mirror_ud,
        src_key,
        dst_key,
    };
    // Small blits touch too few entries to pay for repacking the entire palette.
    let packed = src_palette
        .filter(|_| src_format == Format::Indexed && dst_width * dst_height >= 64)
        .map(|entries| indexed::build_palette(dst_format, entries));
    let palette = match (packed.as_ref(), src_palette) {
        (Some(colors), _) => Palette::Packed(colors),
        (None, Some(entries)) => Palette::Entries(entries),
        (None, None) => Palette::Black,
    };
    let level = Level::new();
    dispatch!(level, simd => {
        match (src_format as u32, dst_format as u32) {
            (INDEXED, RGB555) => blit.run::<_, INDEXED, RGB555>(simd, palette),
            (INDEXED, RGB565) => blit.run::<_, INDEXED, RGB565>(simd, palette),
            (INDEXED, XRGB) => blit.run::<_, INDEXED, XRGB>(simd, palette),
            (RGB555, INDEXED) => blit.run::<_, RGB555, INDEXED>(simd, palette),
            (RGB555, RGB565) => blit.run::<_, RGB555, RGB565>(simd, palette),
            (RGB555, XRGB) => blit.run::<_, RGB555, XRGB>(simd, palette),
            (RGB565, INDEXED) => blit.run::<_, RGB565, INDEXED>(simd, palette),
            (RGB565, RGB555) => blit.run::<_, RGB565, RGB555>(simd, palette),
            (RGB565, XRGB) => blit.run::<_, RGB565, XRGB>(simd, palette),
            (XRGB, INDEXED) => blit.run::<_, XRGB, INDEXED>(simd, palette),
            (XRGB, RGB555) => blit.run::<_, XRGB, RGB555>(simd, palette),
            (XRGB, RGB565) => blit.run::<_, XRGB, RGB565>(simd, palette),
            _ => unreachable!("expected two distinct pixel formats"),
        }
    });
}

struct Conversion<'a> {
    source: &'a [u8],
    dest: &'a mut [u8],
    src_pitch: usize,
    dst_pitch: usize,
    src_width: usize,
    dst_width: usize,
    src_height: usize,
    dst_height: usize,
    mirror_lr: bool,
    mirror_ud: bool,
    src_key: Option<KeyRange>,
    dst_key: Option<KeyRange>,
}

impl Conversion<'_> {
    #[inline(always)]
    fn run<S: Simd, const SRC: u32, const DST: u32>(&mut self, simd: S, palette: Palette<'_>) {
        let src_bytes = pixel_bytes(SRC);
        let dst_bytes = pixel_bytes(DST);
        let src_row_bytes = self.src_width * src_bytes;
        let dst_row_bytes = self.dst_width * dst_bytes;
        let x_step = ((self.src_width as u64) << 16) / self.dst_width as u64;
        let y_step = ((self.src_height as u64) << 16) / self.dst_height as u64;
        let contiguous = self.src_width == self.dst_width && !self.mirror_lr;
        let keyed = self.src_key.is_some() || self.dst_key.is_some();
        let mut sampled = [0; BLOCK_PIXELS * 4];
        let mut converted = [0; BLOCK_PIXELS * 4];
        let mut y_offset = 0u64;

        for y in 0..self.dst_height {
            let src_y = (y_offset >> 16) as usize;
            y_offset += y_step;
            let src_y = if self.mirror_ud {
                self.src_height - 1 - src_y
            } else {
                src_y
            };
            let start = src_y * self.src_pitch;
            let src_row = &self.source[start..start + src_row_bytes];
            let start = y * self.dst_pitch;
            let dst_row = &mut self.dest[start..start + dst_row_bytes];

            if contiguous && !keyed {
                convert_row::<S, SRC, DST>(simd, src_row, dst_row, palette);
                continue;
            }

            let mut x_offset = 0;
            for (block, out) in dst_row.chunks_mut(BLOCK_PIXELS * dst_bytes).enumerate() {
                let input_bytes = out.len() / dst_bytes * src_bytes;
                let pixels = if contiguous {
                    let start = block * BLOCK_PIXELS * src_bytes;
                    &src_row[start..start + input_bytes]
                } else {
                    let input = &mut sampled[..input_bytes];
                    match src_bytes {
                        1 => sample::<1>(src_row, input, &mut x_offset, x_step, self.mirror_lr),
                        2 => sample::<2>(src_row, input, &mut x_offset, x_step, self.mirror_lr),
                        _ => sample::<4>(src_row, input, &mut x_offset, x_step, self.mirror_lr),
                    }
                    input
                };
                if keyed {
                    let new = &mut converted[..out.len()];
                    convert_row::<S, SRC, DST>(simd, pixels, new, palette);
                    keys::merge(
                        simd,
                        pixels,
                        out,
                        new,
                        src_bytes,
                        dst_bytes,
                        self.src_key,
                        self.dst_key,
                    );
                } else {
                    convert_row::<S, SRC, DST>(simd, pixels, out, palette);
                }
            }
        }
    }
}

const fn pixel_bytes(format: u32) -> usize {
    match format {
        INDEXED => 1,
        XRGB => 4,
        _ => 2,
    }
}

#[inline(always)]
fn convert_row<S: Simd, const SRC: u32, const DST: u32>(
    simd: S,
    src: &[u8],
    dst: &mut [u8],
    palette: Palette<'_>,
) {
    if SRC == INDEXED || DST == INDEXED {
        indexed::row::<S, SRC, DST>(simd, src, dst, palette);
    } else {
        true_color::row::<S, SRC, DST>(simd, src, dst);
    }
}

#[inline(always)]
fn sample<const N: usize>(src: &[u8], dst: &mut [u8], offset: &mut u64, step: u64, mirror: bool) {
    let src = src.as_chunks::<N>().0;
    for pixel in dst.as_chunks_mut::<N>().0 {
        let x = (*offset >> 16) as usize;
        *offset += step;
        *pixel = src[if mirror { src.len() - 1 - x } else { x }];
    }
}
