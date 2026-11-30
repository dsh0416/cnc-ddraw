//! Vector conversions between RGB555, RGB565, and XRGB.
#![forbid(unsafe_code)]

use fearless_simd::{prelude::*, Simd};
use windows::Win32::Graphics::Gdi::PALETTEENTRY;

use super::Format;

const RGB555: u32 = Format::Rgb555 as u32;
const RGB565: u32 = Format::Rgb565 as u32;
const XRGB: u32 = Format::Xrgb as u32;

#[inline(always)]
pub(super) fn row<S: Simd, const SRC: u32, const DST: u32>(simd: S, src: &[u8], dst: &mut [u8]) {
    match (SRC, DST) {
        (RGB555, XRGB) => expand_row::<S, false>(simd, src, dst),
        (RGB565, XRGB) => expand_row::<S, true>(simd, src, dst),
        (XRGB, RGB555) => pack_row::<S, false>(simd, src, dst),
        (XRGB, RGB565) => pack_row::<S, true>(simd, src, dst),
        (RGB555, RGB565) => convert_16_row::<S, true>(simd, src, dst),
        (RGB565, RGB555) => convert_16_row::<S, false>(simd, src, dst),
        _ => unreachable!("expected two distinct true-color formats"),
    }
}

#[inline(always)]
pub(super) fn channels_16<S: Simd, const GREEN6: bool>(
    values: S::u16s,
) -> (S::u16s, S::u16s, S::u16s) {
    // Exact truncating expansion for all 5-bit and 6-bit channel values, respectively.
    let expand5 = |value: S::u16s| (value * 1053) >> 7;
    let red = if GREEN6 {
        expand5(values >> 11)
    } else {
        expand5((values >> 10) & 31)
    };
    let green = if GREEN6 {
        ((((values >> 5) & 63) * 259) + 3) >> 6
    } else {
        expand5((values >> 5) & 31)
    };
    let blue = expand5(values & 31);
    (red, green, blue)
}

#[inline(always)]
fn expand_row<S: Simd, const GREEN6: bool>(simd: S, src: &[u8], dst: &mut [u8]) {
    let lane_bytes = S::u8s::LEN;
    let mut inputs = src.chunks_exact(lane_bytes);
    let mut outputs = dst.chunks_exact_mut(lane_bytes * 2);
    for (input, output) in (&mut inputs).zip(&mut outputs) {
        let values = S::u8s::from_slice(simd, input).bitcast();
        let (red, green, blue) = channels_16::<S, GREEN6>(values);
        let (low, high) = (blue | (green << 8)).interleave(red);
        let (left, right) = output.split_at_mut(lane_bytes);
        low.to_bytes().store_slice(left);
        high.to_bytes().store_slice(right);
    }
    scalar_row(
        format_16::<GREEN6>(),
        Format::Xrgb,
        inputs.remainder(),
        outputs.into_remainder(),
    );
}

#[inline(always)]
fn pack_xrgb<S: Simd, const GREEN6: bool>(simd: S, src: &[u8]) -> S::u32s {
    let values: S::u32s = S::u8s::from_slice(simd, src).bitcast();
    let blue = (values >> 3) & 0x1f;
    if GREEN6 {
        ((values >> 8) & 0xf800) | ((values >> 5) & 0x07e0) | blue
    } else {
        ((values >> 9) & 0x7c00) | ((values >> 6) & 0x03e0) | blue
    }
}

#[inline(always)]
fn pack_row<S: Simd, const GREEN6: bool>(simd: S, src: &[u8], dst: &mut [u8]) {
    let lane_bytes = S::u8s::LEN;
    let mut inputs = src.chunks_exact(lane_bytes * 2);
    let mut outputs = dst.chunks_exact_mut(lane_bytes);
    for (input, output) in (&mut inputs).zip(&mut outputs) {
        let (left, right) = input.split_at(lane_bytes);
        let low = pack_xrgb::<S, GREEN6>(simd, left);
        let high = pack_xrgb::<S, GREEN6>(simd, right);
        low.narrow(high).to_bytes().store_slice(output);
    }
    scalar_row(
        Format::Xrgb,
        format_16::<GREEN6>(),
        inputs.remainder(),
        outputs.into_remainder(),
    );
}

#[inline(always)]
fn convert_16_row<S: Simd, const TO_GREEN6: bool>(simd: S, src: &[u8], dst: &mut [u8]) {
    let lane_bytes = S::u8s::LEN;
    let mut inputs = src.chunks_exact(lane_bytes);
    let mut outputs = dst.chunks_exact_mut(lane_bytes);
    for (input, output) in (&mut inputs).zip(&mut outputs) {
        let values: S::u16s = S::u8s::from_slice(simd, input).bitcast();
        let blue = values & 31;
        let packed = if TO_GREEN6 {
            // After the existing 5→8→6-bit conversion, green is doubled, with one
            // extra bit set for input levels 18 through 31.
            let extra = (values & 0x03e0)
                .simd_ge(18 << 5)
                .select(S::u16s::splat(simd, 1 << 5), S::u16s::splat(simd, 0));
            ((values & 0x7fe0) << 1) | extra | blue
        } else {
            ((values >> 1) & 0x7fe0) | blue
        };
        packed.to_bytes().store_slice(output);
    }
    scalar_row(
        if TO_GREEN6 {
            Format::Rgb555
        } else {
            Format::Rgb565
        },
        format_16::<TO_GREEN6>(),
        inputs.remainder(),
        outputs.into_remainder(),
    );
}

const fn format_16<const GREEN6: bool>() -> Format {
    if GREEN6 {
        Format::Rgb565
    } else {
        Format::Rgb555
    }
}

#[inline(always)]
fn scalar_row(src_format: Format, dst_format: Format, src: &[u8], dst: &mut [u8]) {
    let unused_palette = [PALETTEENTRY::default(); 256];
    for (pixel, out) in src
        .chunks_exact(src_format.bytes())
        .zip(dst.chunks_exact_mut(dst_format.bytes()))
    {
        dst_format.encode_rgb(src_format.decode_rgb(pixel, &unused_palette), out);
    }
}
