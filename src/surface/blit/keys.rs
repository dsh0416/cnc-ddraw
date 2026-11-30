//! Merge converted pixels using keys in the source and destination's original formats.

use fearless_simd::{prelude::*, Simd};
use windows::Win32::Graphics::DirectDraw::DDCOLORKEY;

use super::Format;
use crate::simd_blit::KeyRange;

pub(super) fn bounded(key: DDCOLORKEY, format: Format) -> Option<KeyRange> {
    let max = match format {
        Format::Indexed => u8::MAX as u32,
        Format::Rgb555 | Format::Rgb565 => u16::MAX as u32,
        Format::Xrgb => u32::MAX,
    };
    let lo = key.dwColorSpaceLowValue;
    let hi = key.dwColorSpaceHighValue.min(max);
    (lo <= hi).then_some(KeyRange { lo, hi })
}

type Mask32<S> = <<S as Simd>::u32s as SimdBase<S>>::Mask;

#[inline(always)]
fn in_range<S: Simd, V: SimdBase<S>>(value: V, lo: V::Element, hi: V::Element) -> V::Mask {
    if lo == hi {
        value.simd_eq(lo)
    } else {
        value.simd_ge(lo) & value.simd_le(hi)
    }
}

#[inline(always)]
fn source_masks<S: Simd>(
    simd: S,
    src: &[u8],
    bytes: usize,
    key: Option<KeyRange>,
) -> [Mask32<S>; 4] {
    let Some(key) = key else {
        return [S::u32s::splat(simd, 0).simd_eq(0); 4];
    };
    let n = S::u8s::LEN;
    match bytes {
        1 => {
            let pixels = S::u8s::from_slice(simd, src);
            let keep = !in_range::<S, _>(pixels, key.lo as u8, key.hi as u8);
            let (lo, hi) = keep.widen();
            let (a, b) = lo.widen();
            let (c, d) = hi.widen();
            [a, b, c, d]
        }
        2 => {
            let keep = |start| {
                let pixels: S::u16s = S::u8s::from_slice(simd, &src[start..start + n]).bitcast();
                (!in_range::<S, _>(pixels, key.lo as u16, key.hi as u16)).widen()
            };
            let (a, b) = keep(0);
            let (c, d) = keep(n);
            [a, b, c, d]
        }
        _ => std::array::from_fn(|i| {
            let pixels: S::u32s = S::u8s::from_slice(simd, &src[i * n..(i + 1) * n]).bitcast();
            !in_range::<S, _>(pixels, key.lo, key.hi)
        }),
    }
}

#[inline(always)]
fn merge_vector<S: Simd, V: SimdBase<S>>(
    simd: S,
    keep: V::Mask,
    dst: &mut [u8],
    new: &[u8],
    key: Option<(V::Element, V::Element)>,
) {
    let old = V::from_bytes(V::ByteVector::from_slice(simd, dst));
    let new = V::from_bytes(V::ByteVector::from_slice(simd, new));
    let write = if let Some((lo, hi)) = key {
        keep & in_range::<S, V>(old, lo, hi)
    } else {
        keep
    };
    write.select(new, old).to_bytes().store_slice(dst);
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub(super) fn merge<S: Simd>(
    simd: S,
    src: &[u8],
    dst: &mut [u8],
    new: &[u8],
    src_bytes: usize,
    dst_bytes: usize,
    src_key: Option<KeyRange>,
    dst_key: Option<KeyRange>,
) {
    // Four u32 masks cover one group of pixels regardless of the original pixel widths.
    let n = S::u8s::LEN;
    let mut inputs = src.chunks_exact(n * src_bytes);
    let mut outputs = dst.chunks_exact_mut(n * dst_bytes);
    let mut converted = new.chunks_exact(n * dst_bytes);
    for ((src, dst), new) in (&mut inputs).zip(&mut outputs).zip(&mut converted) {
        let [a, b, c, d] = source_masks(simd, src, src_bytes, src_key);
        match dst_bytes {
            1 => {
                let key = dst_key.map(|k| (k.lo as u8, k.hi as u8));
                merge_vector::<S, S::u8s>(simd, a.narrow(b).narrow(c.narrow(d)), dst, new, key);
            }
            2 => {
                let key = dst_key.map(|k| (k.lo as u16, k.hi as u16));
                let (dst_lo, dst_hi) = dst.split_at_mut(n);
                let (new_lo, new_hi) = new.split_at(n);
                merge_vector::<S, S::u16s>(simd, a.narrow(b), dst_lo, new_lo, key);
                merge_vector::<S, S::u16s>(simd, c.narrow(d), dst_hi, new_hi, key);
            }
            _ => {
                let key = dst_key.map(|k| (k.lo, k.hi));
                for ((dst, new), mask) in dst
                    .chunks_exact_mut(n)
                    .zip(new.chunks_exact(n))
                    .zip([a, b, c, d])
                {
                    merge_vector::<S, S::u32s>(simd, mask, dst, new, key);
                }
            }
        }
    }
    for ((src, dst), new) in inputs
        .remainder()
        .chunks_exact(src_bytes)
        .zip(outputs.into_remainder().chunks_exact_mut(dst_bytes))
        .zip(converted.remainder().chunks_exact(dst_bytes))
    {
        if !src_key.is_some_and(|key| scalar_match(src, key))
            && dst_key.is_none_or(|key| scalar_match(dst, key))
        {
            dst.copy_from_slice(new);
        }
    }
}

fn scalar_match(pixel: &[u8], key: KeyRange) -> bool {
    let mut word = [0; 4];
    word[..pixel.len()].copy_from_slice(pixel);
    (key.lo..=key.hi).contains(&u32::from_le_bytes(word))
}
