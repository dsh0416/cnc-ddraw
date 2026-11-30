use super::{blit, BltOptions, Format, SurfaceData};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::{DirectDraw::DDCOLORKEY, Gdi::PALETTEENTRY};

const FORMATS: [Format; 4] = [
    Format::Indexed,
    Format::Rgb555,
    Format::Rgb565,
    Format::Xrgb,
];

fn rect(left: i32, top: i32, width: i32, height: i32) -> RECT {
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

fn key(lo: u32, hi: u32) -> DDCOLORKEY {
    DDCOLORKEY {
        dwColorSpaceLowValue: lo,
        dwColorSpaceHighValue: hi,
    }
}

fn key_contains(pixel: &[u8], range: Option<DDCOLORKEY>) -> bool {
    let mut word = [0; 4];
    word[..pixel.len()].copy_from_slice(pixel);
    range.is_some_and(|range| {
        (range.dwColorSpaceLowValue..=range.dwColorSpaceHighValue)
            .contains(&u32::from_le_bytes(word))
    })
}

fn assert_conversion(
    src: &SurfaceData,
    source: RECT,
    dst: &mut SurfaceData,
    dest: RECT,
    palette: Option<&[PALETTEENTRY; 256]>,
    options: BltOptions,
) {
    let mut expected = dst.pixel_slice().to_vec();
    let src_bytes = src.format.bytes();
    let dst_bytes = dst.format.bytes();
    let (sw, sh) = (
        (source.right - source.left) as u64,
        (source.bottom - source.top) as u64,
    );
    let (dw, dh) = (
        (dest.right - dest.left) as u64,
        (dest.bottom - dest.top) as u64,
    );
    let x_step = (sw << 16) / dw;
    let y_step = (sh << 16) / dh;
    let default_palette = [PALETTEENTRY::default(); 256];
    for y in 0..dh {
        let sy = (y * y_step) >> 16;
        let sy = if options.mirror_ud { sh - 1 - sy } else { sy };
        let src_row = (source.top as usize + sy as usize) * src.storage.pitch;
        let dst_row = (dest.top as usize + y as usize) * dst.storage.pitch;
        for x in 0..dw {
            let sx = (x * x_step) >> 16;
            let sx = if options.mirror_lr { sw - 1 - sx } else { sx };
            let si = src_row + (source.left as usize + sx as usize) * src_bytes;
            let di = dst_row + (dest.left as usize + x as usize) * dst_bytes;
            let input = &src.pixel_slice()[si..si + src_bytes];
            let output = &mut expected[di..di + dst_bytes];
            if !key_contains(input, options.src_key)
                && (options.dst_key.is_none() || key_contains(output, options.dst_key))
            {
                let color = src
                    .format
                    .decode_rgb(input, palette.unwrap_or(&default_palette));
                dst.format.encode_rgb(color, output);
            }
        }
    }

    blit(
        dst,
        dest,
        src.pixel_slice(),
        src.storage.pitch,
        src.format,
        palette,
        source,
        options,
    );
    let first_difference = dst
        .pixel_slice()
        .iter()
        .zip(&expected)
        .position(|(actual, expected)| actual != expected);
    assert_eq!(
        first_difference,
        None,
        "{:?} → {:?}, {source:?} → {dest:?}, mirror=({}, {}), key=({:?}, {:?})",
        src.format,
        dst.format,
        options.mirror_lr,
        options.mirror_ud,
        options
            .src_key
            .map(|k| (k.dwColorSpaceLowValue, k.dwColorSpaceHighValue)),
        options
            .dst_key
            .map(|k| (k.dwColorSpaceLowValue, k.dwColorSpaceHighValue)),
    );
}

fn sample_surface(area: RECT, format: Format, padding: u32, offset: usize) -> SurfaceData {
    let width = area.right as u32 + 2;
    let height = area.bottom as u32 + 1;
    let bytes = format.bytes();
    let pitch = width as usize * bytes + padding as usize;
    let mut surface =
        SurfaceData::with_pitch(width, height, format, 0, Some(pitch as i32)).unwrap();
    surface.pixel_slice_mut().fill(0xa5);
    let edges: [u32; 6] = match format {
        Format::Indexed => [0, 1, 0x7f, 0x80, 0xfe, 0xff],
        Format::Rgb555 | Format::Rgb565 => [0, 0x7fff, 0x8000, 0x801f, 0xfffe, 0xffff],
        Format::Xrgb => [
            0,
            0x0000_00ff,
            0x00ff_00ff,
            0x8000_00ff,
            0xffff_0000,
            0xffff_ffff,
        ],
    };
    for (y, row) in surface
        .pixel_slice_mut()
        .chunks_exact_mut(pitch)
        .enumerate()
    {
        for (x, pixel) in row[..width as usize * bytes]
            .chunks_exact_mut(bytes)
            .enumerate()
        {
            let index = x + y * (width as usize + 2) + offset;
            let pattern = edges
                .get(index % 10)
                .copied()
                .unwrap_or_else(|| (index as u32).wrapping_mul(0x9e37_79b9));
            pixel.copy_from_slice(&pattern.to_le_bytes()[..bytes]);
        }
    }
    surface
}

fn sample_palette() -> [PALETTEENTRY; 256] {
    std::array::from_fn(|i| PALETTEENTRY {
        peRed: (i as u8).wrapping_mul(3),
        peGreen: (i as u8).wrapping_mul(53).wrapping_add(19),
        peBlue: 255 - i as u8,
        peFlags: (i as u8).wrapping_mul(128),
    })
}

fn sample_key(format: Format) -> DDCOLORKEY {
    match format {
        Format::Indexed => key(0x80, 0xfe),
        Format::Rgb555 | Format::Rgb565 => key(0x7fff, 0x801f),
        Format::Xrgb => key(0x8000_00ff, 0xffff_0000),
    }
}

#[test]
fn cross_format_blt_matches_scalar_with_keys_scaling_mirrors_and_custom_pitch() {
    let palette = sample_palette();
    for src_format in FORMATS {
        for dst_format in FORMATS.into_iter().filter(|&format| format != src_format) {
            // Rounding the fixed-point step first changes some samples at these ratios.
            for (sw, sh, dw, dh) in [
                (5, 3, 7, 5),
                (131, 9, 131, 9),
                (82, 8, 136, 12),
                (136, 12, 82, 8),
            ] {
                let source = rect(1, 2, sw, sh);
                let dest = rect(3, 1, dw, dh);
                let src = sample_surface(source, src_format, 3, 0);
                let mut dst = sample_surface(dest, dst_format, 5, 3);
                let initial = dst.pixel_slice().to_vec();
                for (mirror_lr, mirror_ud) in
                    [(false, false), (true, false), (false, true), (true, true)]
                {
                    for src_key in [None, Some(sample_key(src_format))] {
                        for dst_key in [None, Some(sample_key(dst_format))] {
                            dst.pixel_slice_mut().copy_from_slice(&initial);
                            let options = BltOptions {
                                src_key,
                                dst_key,
                                mirror_lr,
                                mirror_ud,
                            };
                            assert_conversion(
                                &src,
                                source,
                                &mut dst,
                                dest,
                                Some(&palette),
                                options,
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn cross_format_blt_preserves_full_key_ranges_with_default_palette() {
    let area = rect(1, 1, 131, 2);
    for (format, max) in [
        (Format::Indexed, 0xff),
        (Format::Rgb555, 0xffff),
        (Format::Rgb565, 0xffff),
    ] {
        for (src_format, dst_format) in [(format, Format::Xrgb), (Format::Xrgb, format)] {
            let src = sample_surface(area, src_format, 3, 0);
            let mut dst = sample_surface(area, dst_format, 5, 3);
            let initial = dst.pixel_slice().to_vec();
            for range in [
                key(max, max),
                key(max, max + 1),
                key(max + 1, max + 130),
                key(max, 0),
            ] {
                let (src_key, dst_key) = if src_format == format {
                    (Some(range), None)
                } else {
                    (None, Some(range))
                };
                let options = BltOptions {
                    src_key,
                    dst_key,
                    ..Default::default()
                };
                dst.pixel_slice_mut().copy_from_slice(&initial);
                assert_conversion(&src, area, &mut dst, area, None, options);
            }
        }
    }
}

#[test]
fn cross_format_blt_matches_scalar_for_every_indexed_and_16_bit_pixel() {
    let palette = sample_palette();
    for src_format in [Format::Indexed, Format::Rgb555, Format::Rgb565] {
        let height = if src_format == Format::Indexed {
            1
        } else {
            256
        };
        let area = rect(0, 0, 257, height as i32);
        let bytes = src_format.bytes();
        let mut src =
            SurfaceData::with_pitch(257, height, src_format, 0, Some((257 * bytes) as i32))
                .unwrap();
        for (i, pixel) in src.pixel_slice_mut().chunks_exact_mut(bytes).enumerate() {
            let word = (i as u16).wrapping_mul(40503).to_le_bytes();
            pixel.copy_from_slice(&word[..bytes]);
        }
        for dst_format in FORMATS.into_iter().filter(|&format| format != src_format) {
            let mut dst = SurfaceData::new(257, height, dst_format, 0).unwrap();
            assert_conversion(
                &src,
                area,
                &mut dst,
                area,
                Some(&palette),
                BltOptions::default(),
            );
        }
    }
}
