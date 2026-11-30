//! Palette lookup and luminance conversion for indexed surfaces.
#![forbid(unsafe_code)]

use super::{true_color::channels_16, Format};
use fearless_simd::{prelude::*, Simd};
use windows::Win32::Graphics::Gdi::PALETTEENTRY;

const INDEXED: u32 = Format::Indexed as u32;
const RGB555: u32 = Format::Rgb555 as u32;
const RGB565: u32 = Format::Rgb565 as u32;
const XRGB: u32 = Format::Xrgb as u32;
const EMPTY_PALETTE: [PALETTEENTRY; 256] = [PALETTEENTRY {
    peRed: 0,
    peGreen: 0,
    peBlue: 0,
    peFlags: 0,
}; 256];

#[derive(Clone, Copy)]
pub(super) enum Palette<'a> {
    Packed(&'a [u32; 256]),
    Entries(&'a [PALETTEENTRY; 256]),
    Black,
}

pub(super) fn build_palette(dst: Format, entries: &[PALETTEENTRY; 256]) -> [u32; 256] {
    entries.map(|entry| {
        let mut packed = [0; 4];
        dst.encode_rgb([entry.peRed, entry.peGreen, entry.peBlue], &mut packed);
        u32::from_le_bytes(packed)
    })
}

#[inline(always)]
pub(super) fn row<S: Simd, const SRC: u32, const DST: u32>(
    simd: S,
    src: &[u8],
    dst: &mut [u8],
    palette: Palette<'_>,
) {
    if SRC == INDEXED {
        let (format, bytes) = match DST {
            RGB555 => (Format::Rgb555, 2),
            RGB565 => (Format::Rgb565, 2),
            XRGB => (Format::Xrgb, 4),
            _ => unreachable!(),
        };
        match palette {
            Palette::Packed(colors) if DST == XRGB => palette_row::<S, 4>(simd, src, dst, colors),
            Palette::Packed(colors) => palette_row::<S, 2>(simd, src, dst, colors),
            Palette::Entries(entries) => {
                for (&index, pixel) in src.iter().zip(dst.chunks_exact_mut(bytes)) {
                    let entry = entries[usize::from(index)];
                    format.encode_rgb([entry.peRed, entry.peGreen, entry.peBlue], pixel);
                }
            }
            Palette::Black => dst.fill(0),
        }
    } else {
        luminance_row::<S, SRC>(simd, src, dst);
    }
}

#[inline(always)]
fn palette_row<S: Simd, const BYTES: usize>(
    simd: S,
    src: &[u8],
    dst: &mut [u8],
    palette: &[u32; 256],
) {
    let vector_bytes = S::u8s::LEN;
    let mut source = src.chunks_exact(vector_bytes / BYTES);
    let mut output = dst.chunks_exact_mut(vector_bytes);
    for (indices, target) in (&mut source).zip(&mut output) {
        let colors = if BYTES == 4 {
            gather::<S, S::u32s>(simd, indices, palette, |color| color)
        } else {
            gather::<S, S::u16s>(simd, indices, palette, |color| color as u16)
        };
        colors.store_slice(target);
    }
    lookup::<BYTES>(source.remainder(), output.into_remainder(), palette);
}

#[inline(always)]
fn gather<S: Simd, V: SimdBase<S, ByteVector = S::u8s>>(
    simd: S,
    indices: &[u8],
    palette: &[u32; 256],
    packed: impl Fn(u32) -> V::Element,
) -> S::u8s {
    // The palette is prepacked so each scalar lookup supplies one complete SIMD lane.
    let mut colors = V::splat(simd, packed(0));
    for (color, &index) in colors.as_mut_slice().iter_mut().zip(indices) {
        *color = packed(palette[usize::from(index)]);
    }
    colors.to_bytes()
}

#[inline(always)]
fn lookup<const BYTES: usize>(src: &[u8], dst: &mut [u8], palette: &[u32; 256]) {
    for (&index, pixel) in src.iter().zip(dst.as_chunks_mut::<BYTES>().0) {
        pixel.copy_from_slice(&palette[usize::from(index)].to_le_bytes()[..BYTES]);
    }
}

#[inline(always)]
fn luminance_row<S: Simd, const SRC: u32>(simd: S, src: &[u8], dst: &mut [u8]) {
    let (format, pixel_bytes) = match SRC {
        RGB555 => (Format::Rgb555, 2),
        RGB565 => (Format::Rgb565, 2),
        XRGB => (Format::Xrgb, 4),
        _ => unreachable!(),
    };
    let batch = S::u16s::LEN * pixel_bytes;
    let mut source = src.chunks_exact(batch * 2);
    let mut output = dst.chunks_exact_mut(S::u8s::LEN);
    for (pixels, target) in (&mut source).zip(&mut output) {
        let (low, high) = pixels.split_at(batch);
        let low = luminance::<S, SRC>(simd, low);
        let high = luminance::<S, SRC>(simd, high);
        // The weighted sum fits in a u16 and shifting leaves at most 255.
        low.relaxed_narrow(high).store_slice(target);
    }
    for (pixel, target) in source
        .remainder()
        .chunks_exact(pixel_bytes)
        .zip(output.into_remainder())
    {
        let rgb = format.decode_rgb(pixel, &EMPTY_PALETTE);
        Format::Indexed.encode_rgb(rgb, std::slice::from_mut(target));
    }
}

#[inline(always)]
fn luminance<S: Simd, const SRC: u32>(simd: S, pixels: &[u8]) -> S::u16s {
    let (red, green, blue) = if SRC == XRGB {
        let (low, high) = pixels.split_at(S::u8s::LEN);
        let low: S::u16s = S::u8s::from_slice(simd, low).bitcast();
        let high: S::u16s = S::u8s::from_slice(simd, high).bitcast();
        let (bg, rx) = low.deinterleave(high);
        (rx & 255, bg >> 8, bg & 255)
    } else {
        let values = S::u8s::from_slice(simd, pixels).bitcast();
        if SRC == RGB565 {
            channels_16::<S, true>(values)
        } else {
            channels_16::<S, false>(values)
        }
    };
    ((red * 77) + (green * 150) + (blue * 29)) >> 8
}
