use std::ops::Range;

use pdf_codec::{DctParams, JpegColor, JpegRounding};
use pdf_core::filters::flate_encode;
use pdf_core::{Dict, Matrix, Object, Point, Rect, Stream};
use pdf_interp::{ImageCoding, PdfImage};

use crate::EditError;

pub(crate) fn redact(
    image: &PdfImage,
    ctm: Matrix,
    rects: &[Rect],
) -> Result<Option<Stream>, EditError> {
    let corners = [
        Point::new(0.0, 0.0),
        Point::new(1.0, 0.0),
        Point::new(0.0, 1.0),
        Point::new(1.0, 1.0),
    ]
    .map(|p| p.transform(&ctm));
    if rects.iter().any(|r| {
        corners
            .iter()
            .all(|p| p.x >= r.x0 && p.x <= r.x1 && p.y >= r.y0 && p.y <= r.y1)
    }) {
        return Ok(None);
    }
    let inverse = ctm
        .invert()
        .ok_or_else(|| EditError::Message("cannot redact a singular image transform".into()))?;
    let intersecting = rects
        .iter()
        .copied()
        .filter(|rect| intersects(ctm, *rect))
        .collect::<Vec<_>>();
    let rects = intersecting.as_slice();
    if image.is_mask() {
        let mut pixels = image.decode_stencil()?;
        blank(
            &mut pixels.data,
            pixels.width,
            pixels.height,
            1,
            0,
            inverse,
            rects,
        )?;
        let mut dict = dictionary(pixels.width, pixels.height);
        // A stencil paints where its bit is 0.
        let bits = bilevel(&mut dict, pixels.width, &pixels.data, |c| c < 128)?;
        dict.insert("ImageMask", true);
        if image.interpolate() {
            dict.insert("Interpolate", true);
        }
        return Ok(Some(Stream::new(dict, bits)));
    }
    let mut pixels = image.decode_rgb()?;
    blank(
        &mut pixels.rgb,
        pixels.width,
        pixels.height,
        3,
        255,
        inverse,
        rects,
    )?;
    let cut = Cut { inverse, rects };
    let own = own_tables(image, &pixels.rgb, &cut)?;
    // The mask is cut before anything is read from it: what it held inside a rectangle must not
    // decide what becomes of the colour outside.
    if let Some(alpha) = &mut pixels.alpha {
        blank(
            &mut alpha.data,
            alpha.width,
            alpha.height,
            1,
            255,
            inverse,
            rects,
        )?;
        if *image.coding() != ImageCoding::Exact
            && (alpha.width, alpha.height) == (pixels.width, pixels.height)
        {
            settle(&mut pixels.rgb, &alpha.data, pixels.width as usize);
        }
    }
    let mut colour = colour(
        *image.coding() != ImageCoding::Exact,
        own,
        pixels.width,
        pixels.height,
        pixels.rgb,
        &cut,
    )?;
    if image.interpolate() {
        colour.dict.insert("Interpolate", true);
    }
    if let Some(alpha) = pixels.alpha {
        let mask = exact(alpha.width, alpha.height, 1, &alpha.data)?;
        colour.dict.insert("SMask", mask);
    }
    Ok(Some(colour))
}

/// Where an image is cut: the way back from the page to its unit square, and the rectangles.
struct Cut<'a> {
    inverse: Matrix,
    rects: &'a [Rect],
}

/// The tables `image`, a JPEG, was rounded by, when `rgb`, its colours after the cut, are the
/// numbers it rounded. Turned into another colour space they are not, and rounding them as
/// coarsely again would lose as much again. Read from what the cut leaves alone.
fn own_tables<'a>(
    image: &'a PdfImage,
    rgb: &[u8],
    cut: &Cut<'_>,
) -> Result<Option<&'a [[u16; 64]]>, EditError> {
    let ImageCoding::Jpeg { tables, .. } = image.coding() else {
        return Ok(None);
    };
    let mut held = image.decode_samples()?;
    let components = usize::from(held.components);
    if tables.len() != components || !matches!(components, 1 | 3) {
        return Ok(None);
    }
    blank(
        &mut held.data,
        held.width,
        held.height,
        components,
        255,
        cut.inverse,
        cut.rects,
    )?;
    let off = if components == 1 {
        let gray: Vec<u8> = held.data.iter().flat_map(|&sample| [sample; 3]).collect();
        mean_square(rgb, &gray)
    } else {
        mean_square(rgb, &held.data)
    };
    Ok((off <= NEAR).then_some(tables.as_slice()))
}

/// An image of the samples `rgb`, cut already, coded no closer than its file was, which rounded
/// them (`rounded`), by its `own` tables if it has any: a book of scans kept to the last bit of
/// what its JPEGs decode to is fifty times the size.
fn colour(
    rounded: bool,
    own: Option<&[[u16; 64]]>,
    width: u32,
    height: u32,
    rgb: Vec<u8>,
    cut: &Cut<'_>,
) -> Result<Stream, EditError> {
    let gray = rgb
        .as_chunks::<3>()
        .0
        .iter()
        .all(|[r, g, b]| r == g && g == b);
    let (components, color, samples) = if gray {
        let samples = rgb.iter().step_by(3).copied().collect();
        (1, JpegColor::Gray, samples)
    } else {
        (3, JpegColor::Rgb, rgb)
    };
    // As coarse as the file was, which loses the least, or as little finer as keeps the cut
    // clean; or the coarsest that is close enough, and the finest whether it is or not.
    let own: Vec<_> = own
        .into_iter()
        .flat_map(|tables| [1, 2, 4].map(|part| finer(tables, part)))
        .collect();
    let mut roundings: Vec<_> = own
        .iter()
        .map(|tables| (JpegRounding::Like(tables), true))
        .collect();
    if rounded {
        let ladder = [(50, false), (75, false), (90, false), (95, true)];
        roundings.extend(ladder.map(|(quality, enough)| (JpegRounding::Quality(quality), enough)));
    }
    // Without a whole block inside a region no JPEG would pass.
    if !holds_block(width, height, cut) {
        roundings.clear();
    }
    for (rounding, enough) in roundings {
        if !crops_clean(&samples, width, height, components, color, rounding, cut)? {
            continue;
        }
        // An image larger than a JPEG can be, or tables it cannot hold.
        let Ok(jpeg) = pdf_codec::encode_jpeg_blocks(&samples, width, height, color, rounding)
        else {
            continue;
        };
        if enough {
            return Ok(jpeg_image(width, height, components, jpeg));
        }
        let shown = pdf_codec::decode_dct(&jpeg, &DctParams::default())
            .map_err(|error| EditError::Message(error.to_string()))?
            .data;
        if mean_square(&samples, &shown) <= NEAR {
            return Ok(jpeg_image(width, height, components, jpeg));
        }
    }
    exact(width, height, components, &samples)
}

/// Gives each 8 by 8 block of `rgb` that `alpha` hides, with every block around it, the mean
/// colour of the block before it. A colour layer under a mask of letters is mostly noise that
/// never shows, and costs as much to code as what does.
fn settle(rgb: &mut [u8], alpha: &[u8], width: usize) {
    let across = width.div_ceil(8);
    let mut shown = vec![false; across * (alpha.len() / width).div_ceil(8)];
    for (y, row) in alpha.chunks(width).enumerate() {
        for (x, eight) in row.chunks(8).enumerate() {
            shown[y / 8 * across + x] |= eight.iter().any(|&alpha| alpha > 0);
        }
    }
    let near = |at: usize| {
        let (x, y) = (at % across, at / across);
        let columns = x.saturating_sub(1)..(x + 2).min(across);
        (y.saturating_sub(1)..y + 2).any(|y| {
            let row = y * across;
            shown
                .get(row + columns.start..row + columns.end)
                .is_some_and(|row| row.contains(&true))
        })
    };
    let mut last = [u8::MAX; 3];
    for at in 0..shown.len() {
        let (x, y) = (at % across * 8, at / across * 8);
        let rows = (y..(y + 8).min(alpha.len() / width))
            .map(|y| (y * width + x) * 3..(y * width + (x + 8).min(width)) * 3);
        if near(at) {
            let mut sums = [0u32; 3];
            let mut count = 0;
            for row in rows {
                for pixel in rgb[row].as_chunks::<3>().0 {
                    count += 1;
                    for (sum, &sample) in sums.iter_mut().zip(pixel) {
                        *sum += u32::from(sample);
                    }
                }
            }
            last = sums.map(|sum| (sum / count) as u8);
        } else {
            for row in rows {
                rgb[row].as_chunks_mut::<3>().0.fill(last);
            }
        }
    }
}

/// `tables` with every step divided by `part`, and the first of them, which holds a block's mean,
/// at most as large as lets a white block come out white.
fn finer(tables: &[[u16; 64]], part: u16) -> Vec<[u16; 64]> {
    let white = |step: u16| {
        // A white block's mean is 127 of 8ths above the middle; it reads back rounded to a step.
        let step = u32::from(step);
        (127 * 8 + step / 2) / step * step >= 127 * 8 - 4
    };
    let mut tables: Vec<[u16; 64]> = tables
        .iter()
        .map(|table| table.map(|step| (step / part).max(1)))
        .collect();
    if let Some([mean, ..]) = tables.first_mut() {
        *mean = (1..=*mean).rev().find(|&step| white(step)).unwrap_or(1);
    }
    tables
}

/// The mean square a sample may be off for a coarser JPEG to do: 1.4 levels of 255, far less
/// than an eye tells apart.
const NEAR: f64 = 2.0;

fn mean_square(a: &[u8], b: &[u8]) -> f64 {
    let sum: u64 = a
        .iter()
        .zip(b)
        .map(|(a, b)| u64::from(a.abs_diff(*b)).pow(2))
        .sum();
    sum as f64 / a.len().max(1) as f64
}

fn jpeg_image(width: u32, height: u32, components: usize, jpeg: Vec<u8>) -> Stream {
    let mut dict = dictionary(width, height);
    dict.insert("ColorSpace", device_space(components));
    // The even parts of a page repeat in a JPEG as they do in anything else.
    let packed = flate_encode(&jpeg);
    if packed.len() < jpeg.len() / 10 * 9 {
        let filters = [Object::name("FlateDecode"), Object::name("DCTDecode")];
        dict.insert("Filter", filters.to_vec());
        Stream::new(dict, packed)
    } else {
        dict.insert("Filter", Object::name("DCTDecode"));
        Stream::new(dict, jpeg)
    }
}

/// An image of `samples` to the last bit.
fn exact(width: u32, height: u32, components: usize, samples: &[u8]) -> Result<Stream, EditError> {
    let mut dict = dictionary(width, height);
    dict.insert("ColorSpace", device_space(components));
    if components == 1 && samples.iter().all(|sample| matches!(sample, 0 | 255)) {
        let bits = bilevel(&mut dict, width, samples, |c| c == 255)?;
        return Ok(Stream::new(dict, bits));
    }
    Ok(packed(dict, width, components, samples))
}

fn device_space(components: usize) -> Object {
    Object::name(if components == 1 {
        "DeviceGray"
    } else {
        "DeviceRGB"
    })
}

/// The samples of a two-level image, `one` telling which are 1, as the smaller of a fax code
/// and deflated bits: a halftone's dots are longer as runs. Sets what `dict` says of it.
fn bilevel(
    dict: &mut Dict,
    width: u32,
    samples: &[u8],
    one: impl Fn(u8) -> bool,
) -> Result<Vec<u8>, EditError> {
    let row = width.max(1) as usize;
    let mut bits = Vec::with_capacity(samples.len().div_ceil(8));
    for samples in samples.chunks(row) {
        bits.extend(samples.chunks(8).map(|eight| {
            let ones = eight.iter().zip(0..).filter(|(sample, _)| one(**sample));
            ones.fold(0u8, |byte, (_, at)| byte | 0x80 >> at)
        }));
    }
    dict.insert("BitsPerComponent", 1);
    let height = samples.len() / row;
    let fax = pdf_codec::encode_ccitt_g4(&bits, width, height as u32, false)
        .map_err(|error| EditError::Message(error.to_string()))?;
    let deflated = flate_encode(&bits);
    if deflated.len() < fax.len() {
        dict.insert("Filter", Object::name("FlateDecode"));
        return Ok(deflated);
    }
    let mut parms = Dict::new();
    parms.insert("K", -1);
    parms.insert("Columns", i64::from(width));
    parms.insert("Rows", height as i64);
    dict.insert("Filter", Object::name("CCITTFaxDecode"));
    dict.insert("DecodeParms", parms);
    Ok(fax)
}

/// Whether `image`, drawn through `ctm`, still paints a sample that
/// [`redact`] would blank for `rects`: a colour or alpha sample other than
/// white and opaque, or a painted stencil sample. See [`painted`] for a JPEG.
pub(crate) fn residue(image: &PdfImage, ctm: Matrix, rects: &[Rect]) -> Result<bool, EditError> {
    let rects = rects
        .iter()
        .copied()
        .filter(|rect| intersects(ctm, *rect))
        .collect::<Vec<_>>();
    if rects.is_empty() {
        return Ok(false);
    }
    let inverse = ctm
        .invert()
        .ok_or_else(|| EditError::Message("cannot read a singular image transform".into()))?;
    let cut = Cut {
        inverse,
        rects: &rects,
    };
    if image.is_mask() {
        let pixels = image.decode_stencil()?;
        return painted(
            &pixels.data,
            pixels.width,
            pixels.height,
            1,
            &cut,
            false,
            |c| c >= 128,
        );
    }
    let pixels = image.decode_rgb()?;
    if painted(
        &pixels.rgb,
        pixels.width,
        pixels.height,
        3,
        &cut,
        matches!(
            image.coding(),
            ImageCoding::Jpeg {
                subsampled: false,
                ..
            }
        ),
        |c| c != 255,
    )? {
        return Ok(true);
    }
    match pixels.alpha {
        Some(alpha) => painted(
            &alpha.data,
            alpha.width,
            alpha.height,
            1,
            &cut,
            false,
            |c| c != 255,
        ),
        None => Ok(false),
    }
}

/// Separating-axis test of a transformed image square and an axis-aligned area.
pub(crate) fn intersects(ctm: Matrix, rect: Rect) -> bool {
    let image = [
        Point::new(0.0, 0.0),
        Point::new(1.0, 0.0),
        Point::new(0.0, 1.0),
        Point::new(1.0, 1.0),
    ]
    .map(|p| p.transform(&ctm));
    let area = [
        Point::new(rect.x0, rect.y0),
        Point::new(rect.x1, rect.y0),
        Point::new(rect.x0, rect.y1),
        Point::new(rect.x1, rect.y1),
    ];
    let axes = [
        Point::new(1.0, 0.0),
        Point::new(0.0, 1.0),
        Point::new(-ctm.b, ctm.a),
        Point::new(-ctm.d, ctm.c),
    ];
    axes.iter().all(|axis| {
        let interval = |points: &[Point; 4]| {
            points
                .iter()
                .map(|p| p.x * axis.x + p.y * axis.y)
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                    (lo.min(v), hi.max(v))
                })
        };
        let (a0, a1) = interval(&image);
        let (b0, b1) = interval(&area);
        a0 <= b1 && b0 <= a1
    })
}

/// An image of `data`, 8-bit samples `channels` to a pixel, packed as it is made: a scanned
/// book cut on every page would hold gigabytes of samples until it is saved.
fn packed(mut dict: Dict, width: u32, channels: usize, data: &[u8]) -> Stream {
    let mut parms = Dict::new();
    parms.insert("Predictor", 15);
    parms.insert("Colors", channels as i64);
    parms.insert("BitsPerComponent", 8);
    parms.insert("Columns", i64::from(width));
    dict.insert("Filter", Object::name("FlateDecode"));
    dict.insert("DecodeParms", parms);
    Stream::new(dict, pdf_codec::encode_predicted(data, width, channels))
}

fn dictionary(width: u32, height: u32) -> Dict {
    let mut dict = Dict::new();
    dict.insert("Type", Object::name("XObject"));
    dict.insert("Subtype", Object::name("Image"));
    dict.insert("Width", i64::from(width));
    dict.insert("Height", i64::from(height));
    dict.insert("BitsPerComponent", 8);
    dict
}

/// The samples each rectangle covers, as `(x0..x1, y0..y1)` sample ranges of a
/// `width` by `height` image whose unit square `inverse` maps device space to.
fn spans(
    width: u32,
    height: u32,
    inverse: Matrix,
    rects: &[Rect],
) -> impl Iterator<Item = (Range<usize>, Range<usize>)> {
    let transform = inverse.concat(&Matrix::scale(f64::from(width), f64::from(height)));
    rects.iter().filter_map(move |rect| {
        let r = rect.transform(&transform);
        let x0 = (r.x0 + 0.001).floor().clamp(0.0, f64::from(width)) as usize;
        let x1 = (r.x1 - 0.001).ceil().clamp(0.0, f64::from(width)) as usize;
        // ImageEvent.ctm already maps top-down image rows, unlike a raw Do CTM.
        let y0 = (r.y0 + 0.001).floor().clamp(0.0, f64::from(height)) as usize;
        let y1 = (r.y1 - 0.001).ceil().clamp(0.0, f64::from(height)) as usize;
        (x0 < x1 && y0 < y1).then_some((x0..x1, y0..y1))
    })
}

fn check_dimensions(
    data: &[u8],
    width: u32,
    height: u32,
    components: usize,
) -> Result<(), EditError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(components));
    if width == 0 || height == 0 || expected != Some(data.len()) {
        return Err(EditError::Message(
            "decoded image samples have invalid dimensions".into(),
        ));
    }
    Ok(())
}

fn blank(
    data: &mut [u8],
    width: u32,
    height: u32,
    components: usize,
    white: u8,
    inverse: Matrix,
    rects: &[Rect],
) -> Result<(), EditError> {
    check_dimensions(data, width, height, components)?;
    for (columns, rows) in spans(width, height, inverse, rects) {
        for y in rows {
            let begin = (y * width as usize + columns.start) * components;
            let end = (y * width as usize + columns.end) * components;
            data[begin..end].fill(white);
        }
    }
    Ok(())
}

/// The most a sample beside the edge of a cut may be off white in a JPEG, whose every 8 by 8
/// block spreads a little of what it shows over itself.
const SMEAR: u8 = 64;

/// The part of `range` made of whole blocks. The last block ends with the image, `length` long.
fn whole(range: &Range<usize>, length: u32) -> Range<usize> {
    let end = if range.end == length as usize {
        range.end
    } else {
        range.end / 8 * 8
    };
    range.start.next_multiple_of(8)..end
}

/// Whether some rectangle of the cut holds a whole 8 by 8 block of the image.
fn holds_block(width: u32, height: u32, cut: &Cut<'_>) -> bool {
    spans(width, height, cut.inverse, cut.rects).any(|(columns, rows)| {
        !whole(&columns, width).is_empty() && !whole(&rows, height).is_empty()
    })
}

/// Tests `rounding` on only the 8 by 8 block-aligned crops covering each cut rectangle. Because
/// [`pdf_codec::encode_jpeg_blocks`] uses 1x1 sampling, every 8 by 8 block encodes and decodes
/// identically to the full page, rejecting smearing tables in microseconds instead of encoding
/// and decoding a 25-megapixel scan repeatedly.
fn crops_clean(
    samples: &[u8],
    width: u32,
    height: u32,
    components: usize,
    color: JpegColor,
    rounding: JpegRounding<'_>,
    cut: &Cut<'_>,
) -> Result<bool, EditError> {
    check_dimensions(samples, width, height, components)?;
    let exact = !holds_block(width, height, cut);
    let (w, h) = (width as usize, height as usize);
    let mut crop = Vec::new();
    for (columns, rows) in spans(width, height, cut.inverse, cut.rects) {
        let x0 = columns.start / 8 * 8;
        let x1 = if columns.end == w {
            w
        } else {
            columns.end.next_multiple_of(8).min(w)
        };
        let y0 = rows.start / 8 * 8;
        let y1 = if rows.end == h {
            h
        } else {
            rows.end.next_multiple_of(8).min(h)
        };
        let (crop_w, crop_h) = (x1 - x0, y1 - y0);
        crop.clear();
        crop.reserve(crop_w * crop_h * components);
        for y in y0..y1 {
            let begin = (y * w + x0) * components;
            let end = (y * w + x1) * components;
            crop.extend_from_slice(&samples[begin..end]);
        }
        let Ok(jpeg) =
            pdf_codec::encode_jpeg_blocks(&crop, crop_w as u32, crop_h as u32, color, rounding)
        else {
            return Ok(false);
        };
        let shown = pdf_codec::decode_dct(&jpeg, &DctParams::default())
            .map_err(|error| EditError::Message(error.to_string()))?
            .data;
        let (inner_columns, inner_rows) = (whole(&columns, width), whole(&rows, height));
        for y in rows {
            for x in columns.clone() {
                let at = ((y - y0) * crop_w + (x - x0)) * components;
                let inside = inner_columns.contains(&x) && inner_rows.contains(&y);
                if shown[at..at + components]
                    .iter()
                    .any(|&c| c != 255 && (exact || inside || c < u8::MAX - SMEAR))
                {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Whether a sample inside the cut `shows`. In a JPEG of whole blocks (`blocks`), the ones that
/// lie inside a rectangle must be clean to the last sample, and some rectangle must hold one:
/// that is what tells a cut image from one that is not. A block across an edge may smear.
fn painted(
    data: &[u8],
    width: u32,
    height: u32,
    components: usize,
    cut: &Cut<'_>,
    blocks: bool,
    shows: impl Fn(u8) -> bool,
) -> Result<bool, EditError> {
    check_dimensions(data, width, height, components)?;
    let exact = !blocks || !holds_block(width, height, cut);
    for (columns, rows) in spans(width, height, cut.inverse, cut.rects) {
        let (inner_columns, inner_rows) = (whole(&columns, width), whole(&rows, height));
        for y in rows {
            for x in columns.clone() {
                let at = (y * width as usize + x) * components;
                let mut samples = data[at..at + components].iter();
                let inside = inner_columns.contains(&x) && inner_rows.contains(&y);
                if samples.any(|&c| shows(c) && (exact || inside || c < u8::MAX - SMEAR)) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A white 32 by 32 image cut from 4 to 28 each way, with one sample off white.
    fn shows(x: usize, y: usize, sample: u8, blocks: bool) -> bool {
        let mut data = vec![255; 32 * 32];
        data[y * 32 + x] = sample;
        let cut = Cut {
            inverse: Matrix::scale(1.0 / 32.0, 1.0 / 32.0),
            rects: &[Rect::new(4.0, 4.0, 28.0, 28.0)],
        };
        painted(&data, 32, 32, 1, &cut, blocks, |c| c != 255).expect("samples of its size")
    }

    #[test]
    fn a_jpeg_may_smear_across_the_edge_of_a_cut_and_nowhere_else() {
        assert!(shows(10, 10, 254, true), "a whole block inside is white");
        assert!(
            !shows(5, 10, 200, true),
            "a block across the edge smears a little"
        );
        assert!(shows(5, 10, 150, true), "and shows no ink");
        assert!(shows(5, 10, 254, false), "other images smear nowhere");
        assert!(!shows(2, 10, 0, true), "outside is not looked at");
    }

    #[test]
    fn block_aligned_crop_preflight_matches_full_image_jpeg_residue() {
        let (w, h) = (53u32, 37u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                rgb.extend_from_slice(&[
                    ((x * 19 + y * 7) % 200) as u8,
                    ((x * 11 + y * 23) % 200) as u8,
                    ((x * 5 + y * 29) % 200) as u8,
                ]);
            }
        }
        let rects = [
            Rect::new(7.0, 6.0, 34.0, 27.0),
            Rect::new(38.0, 8.0, 53.0, 37.0),
        ];
        let inverse = Matrix::scale(1.0 / f64::from(w), 1.0 / f64::from(h));
        blank(&mut rgb, w, h, 3, 255, inverse, &rects).unwrap();
        let cut = Cut {
            inverse,
            rects: &rects,
        };
        for quality in [30u8, 60, 85, 95] {
            let rounding = JpegRounding::Quality(quality);
            let crop_ok = crops_clean(&rgb, w, h, 3, JpegColor::Rgb, rounding, &cut).unwrap();
            let jpeg = pdf_codec::encode_jpeg_blocks(&rgb, w, h, JpegColor::Rgb, rounding).unwrap();
            let shown = pdf_codec::decode_dct(&jpeg, &DctParams::default())
                .unwrap()
                .data;
            let full_ok = !painted(&shown, w, h, 3, &cut, true, |c| c != 255).unwrap();
            assert_eq!(crop_ok, full_ok, "mismatch at quality {quality}");
        }
    }
}
