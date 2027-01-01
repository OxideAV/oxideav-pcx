//! Native image conversions preserve raster order, transparency and row boundaries.
use oxideav_pcx::{Palette, PcxImage, PixelFormat, Plane};

#[test]
fn first_seen_indices_for_every_palette_size() {
    for len in 1..=256 {
        let samples: Vec<_> = (0..len).map(|i| (i as u8).wrapping_mul(177)).collect();
        let mut input = samples.clone();
        input.extend(samples.iter().rev());
        let expected: Vec<_> = (0..len).chain((0..len).rev()).map(|i| i as u8).collect();
        let gray = PcxImage::from_gray8(len, 2, input.clone()).unwrap();
        let rgb = PcxImage::from_rgb8(
            len,
            2,
            input
                .iter()
                .flat_map(|&x| [x, !x, x.wrapping_mul(37)])
                .collect(),
        )
        .unwrap();
        let rgba = PcxImage::from_rgba8(
            len,
            2,
            input
                .iter()
                .enumerate()
                .flat_map(|(i, &x)| [x, !x, x.wrapping_mul(37), i as u8])
                .collect(),
        )
        .unwrap();
        for source in [gray, rgb, rgba] {
            let image = source.with_dpi((150, 300));
            let indexed = image.to_indexed().unwrap();
            assert_eq!(indexed.data(), expected);
            assert_eq!(indexed.dpi, image.dpi);
            assert_eq!(
                indexed.palette.as_ref().unwrap().entries.len(),
                len as usize
            );
            assert_eq!(indexed.to_rgb8(), image.to_rgb8());
        }
    }
}

#[test]
fn collisions_and_repeated_runs_match_raster_order() {
    // Force a cluster that wraps around the end of the colour table.
    let colors: Vec<_> = (0..(1u32 << 24))
        .filter(|key| key.wrapping_mul(0x9E37_79B9) >> 22 == 1023)
        .take(257)
        .map(|key| {
            let [_, r, g, b] = key.to_be_bytes();
            [r, g, b]
        })
        .collect();
    let data = colors[..256]
        .iter()
        .chain(colors[..256].iter().rev())
        .flat_map(|&rgb| rgb.repeat(3))
        .collect();
    let image = PcxImage::from_rgb8(768, 2, data).unwrap();
    let indexed = image.to_indexed().unwrap();
    assert_eq!(indexed.to_rgb8(), image.data());
    assert_eq!(
        indexed.palette,
        Some(Palette::from_rgb_triples(&colors[..256]))
    );
    let wide = PcxImage::from_rgb8(257, 1, colors.concat()).unwrap();
    assert!(wide.to_indexed().is_err());
}

#[test]
fn indexed_input_retains_duplicates_and_alpha() {
    let palette = Palette::new(vec![[1, 2, 3, 0], [1, 2, 3, 255], [1, 2, 3, 0]]);
    let image = PcxImage::new_indexed(2, 1, vec![2, 1], palette).unwrap();
    assert_eq!(image.to_indexed().unwrap(), image);
    assert_eq!(image.to_rgba8(), [1, 2, 3, 0, 1, 2, 3, 255]);
}

#[test]
fn padded_or_missing_rows_use_only_visible_samples() {
    let mut image = PcxImage::new(
        2,
        2,
        PixelFormat::Gray8,
        vec![Plane::new(3, vec![50, 40, 255, 40, 30])],
    )
    .unwrap();
    assert_eq!(image.to_indexed().unwrap().data(), [0, 1, 1, 2]);
    assert_eq!(
        image.to_rgb8(),
        [50, 50, 50, 40, 40, 40, 40, 40, 40, 30, 30, 30]
    );
    image.planes[0] = Plane::new(2, vec![50, 40, 30]);
    assert!(image.try_to_rgba8().is_err());
    assert_eq!(
        image.to_rgba8(),
        [50, 50, 50, 255, 40, 40, 40, 255, 0, 0, 0, 255, 0, 0, 0, 255]
    );
    assert_eq!(image.to_indexed().unwrap().data(), [0, 1, 2, 2]);
}
