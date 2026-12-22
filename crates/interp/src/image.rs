//! Image XObjects and inline images, with their PDF decoding and masks.

use crate::InterpError;
use crate::colorspace::{
    ColorParams, ColorSpace, ColorSpaceCache, DefaultSpaces, MAX_COLORANTS, PixmapConversion,
};
use crate::icc::Intent;
use pdf_codec::{CcittParams, DctParams, pixels};
use pdf_core::{Dict, Document, ObjRef, Object, Stream};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColorFamily {
    Gray,
    Rgb,
    Cmyk,
    Lab,
    Indexed,
    Separation,
    DeviceN,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImagePixels {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub alpha: Option<AlphaChannel>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlphaChannel {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StencilPixels {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageSamples {
    pub width: u32,
    pub height: u32,
    pub components: u8,
    pub family: ColorFamily,
    pub data: Vec<u8>,
}

/// How the file coded an image's samples, for whoever codes them again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageCoding {
    /// To the last bit, or by JPEG 2000's whole-number wavelet, which can be.
    Exact,
    /// As a JPEG that rounds by these tables, one for each component.
    Jpeg {
        tables: Vec<[u16; 64]>,
        /// Some component is stored at less than full size.
        subsampled: bool,
    },
    /// As a JPEG 2000 file that rounds.
    Jpx,
}

#[derive(Debug)]
pub struct PdfImage {
    xobject: Option<ObjRef>,
    stream: Stream,
    width: u32,
    height: u32,
    bits_per_component: u8,
    sample_bits: u8,
    is_mask: bool,
    interpolate: bool,
    components: u8,
    color_space: Arc<ColorSpace>,
    filter: Option<Vec<u8>>,
    coding: ImageCoding,
    samples: Vec<u16>,
    decode: Vec<[f64; 2]>,
    alpha: Option<AlphaChannel>,
    color_key: Vec<[u16; 2]>,
    matte: Vec<f32>,
    /// The rendering intent and black point compensation the image is
    /// converted with: the fill's at the `Do`, or the image's own /Intent.
    params: ColorParams,
    /// The page's or form's default colour spaces at the `Do`.
    defaults: Arc<DefaultSpaces>,
}

/// The size the image `dict` describes is decoded at to show `columns` by `rows` pixels: the
/// smallest of a half, a quarter and so on that has them, which JPEG and JPEG 2000 can decode
/// straight to. `None` is all of it. Every size drawn is a copy to hold, so there are few.
pub(crate) fn reduced(
    doc: &Document,
    dict: &Dict,
    columns: u32,
    rows: u32,
) -> Result<Option<(u32, u32)>, InterpError> {
    let filter = doc.resolve_key(dict, b"Filter")?;
    let filter = filter.as_array().map_or(Some(&filter), <[Object]>::last);
    let scales = filter
        .and_then(Object::as_name)
        .is_some_and(|name| matches!(name, b"DCTDecode" | b"JPXDecode"));
    if !scales {
        return Ok(None);
    }
    let length = |key: &[u8]| -> Result<u32, InterpError> {
        let length = doc.resolve_key(dict, key)?.as_i64();
        Ok(length
            .and_then(|length| u32::try_from(length).ok())
            .unwrap_or(0))
    };
    let (width, height) = (length(b"Width")?, length(b"Height")?);
    Ok([32, 16, 8, 4, 2]
        .into_iter()
        .map(|part| (width.div_ceil(part), height.div_ceil(part)))
        .find(|&(width, height)| width >= columns && height >= rows))
}

/// The image dictionary's /Intent when it names one of the four intents
/// (`pdf_load_image_imp`: any other name leaves the fill's intent).
pub(crate) fn image_intent(dict: &Dict) -> Option<Intent> {
    match dict.get_name(b"Intent")? {
        b"Perceptual" => Some(Intent::Perceptual),
        b"RelativeColorimetric" => Some(Intent::RelativeColorimetric),
        b"Saturation" => Some(Intent::Saturation),
        b"AbsoluteColorimetric" => Some(Intent::AbsoluteColorimetric),
        _ => None,
    }
}

/// How many of the colours last converted an image keeps, and the shift that picks one's place.
const MET: usize = 1 << 12;
const MET_SHIFT: u32 = u64::BITS - MET.ilog2();

impl PdfImage {
    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn bits_per_component(&self) -> u8 {
        self.bits_per_component
    }
    pub fn is_mask(&self) -> bool {
        self.is_mask
    }
    pub fn interpolate(&self) -> bool {
        self.interpolate
    }
    /// Whether an intrinsic alpha channel, soft/stencil mask, or colour-key
    /// mask can make this image transparent. Does not convert or copy pixels.
    pub fn has_alpha(&self) -> bool {
        self.alpha.is_some() || !self.color_key.is_empty()
    }
    pub fn xobject(&self) -> Option<ObjRef> {
        self.xobject
    }
    pub fn stream(&self) -> &Stream {
        &self.stream
    }
    pub fn components(&self) -> u8 {
        self.components
    }
    pub fn color_space_name(&self) -> String {
        self.color_space.name.into()
    }
    pub fn filter(&self) -> Option<&[u8]> {
        self.filter.as_deref()
    }
    pub fn coding(&self) -> &ImageCoding {
        &self.coding
    }

    /// RGB8 display pixels after /Decode, colour conversion, and matte
    /// removal, converted as MuPDF converts an 8-bit pixmap: samples
    /// quantised to bytes, then through the 8-bit link for the image's
    /// colour parameters, with the page defaults standing in for device
    /// spaces.
    pub fn decode_rgb(&self) -> Result<ImagePixels, InterpError> {
        let space = self.defaults.substitute(&self.color_space);
        if space.is_page_rgb()
            && self.sample_bits == 8
            && self.components == 3
            && self.decode.iter().all(|range| *range == [0.0, 1.0])
            && self.matte.is_empty()
            && self.color_key.is_empty()
        {
            return Ok(ImagePixels {
                width: self.width,
                height: self.height,
                rgb: self.samples.iter().map(|&s| s as u8).collect(),
                alpha: self.alpha.clone(),
            });
        }
        let mut pixmap = PixmapConversion::new(&self.defaults);
        let (rgb, alpha) = self.convert(3, |bytes| {
            let [r, g, b] = pixmap.rgb(space, bytes, self.params);
            [r, g, b, 0]
        });
        Ok(ImagePixels {
            width: self.width,
            height: self.height,
            rgb,
            alpha,
        })
    }

    /// Each pixel after /Decode and matte removal, as the bytes of an 8-bit
    /// pixmap in the image's space, through `convert`, keeping the first
    /// `n_out` bytes it returns, with the alpha the pixels carry. A
    /// one-component image without a matte converts each sample value once
    /// (`fz_convert_pixmap_samples` looks single-channel colours up in a
    /// table), so a grey or 1-bit page scan costs one lookup per pixel.
    fn convert(
        &self,
        n_out: usize,
        mut convert: impl FnMut(&[u8]) -> [u8; 4],
    ) -> (Vec<u8>, Option<AlphaChannel>) {
        let n = usize::from(self.components);
        let count = self.width as usize * self.height as usize;
        let max = (1u32 << self.sample_bits) - 1;
        let mut out = Vec::with_capacity(count * n_out);
        let mut color_alpha = (!self.color_key.is_empty()).then(|| Vec::with_capacity(count));
        let alpha_of = |i: usize| {
            self.alpha.as_ref().map_or(1.0, |a| {
                f32::from(alpha_at(a, self.width, self.height, i)) / 255.0
            })
        };
        let mut v = [0.0f32; MAX_COLORANTS];
        let mut bytes = [0u8; MAX_COLORANTS];
        let mut pixel = |samples: &[u16], alpha: f32| {
            for (c, (&s, value)) in samples.iter().zip(v.iter_mut()).enumerate() {
                let [lo, hi] = self.decode[c];
                *value = (lo + f64::from(s) / f64::from(max) * (hi - lo)) as f32;
                if let Some(matte) = self.matte.get(c) {
                    *value = if alpha > 0.0 {
                        ((*value - *matte) / alpha + *matte).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                }
            }
            let m = self.color_space.sample_bytes(&v[..n], &mut bytes);
            convert(&bytes[..m])
        };
        let table: Vec<[u8; 4]> = if n == 1 && self.matte.is_empty() && self.sample_bits <= 8 {
            (0..=max as u16).map(|s| pixel(&[s], 1.0)).collect()
        } else {
            Vec::new()
        };
        // Neighbouring pixels repeat a few colours, and a colour takes a profile's table to
        // convert: each is converted once while it stays among the last ones met.
        let repeats = self.matte.is_empty() && self.sample_bits <= 8 && (2..=4).contains(&n);
        let mut met = vec![(u64::MAX, [0u8; 4]); if repeats { MET } else { 0 }];
        for (i, samples) in self.samples.chunks_exact(n).enumerate() {
            let converted = if repeats {
                let key = samples.iter().fold(0, |key, &s| key << 8 | u64::from(s));
                let slot =
                    &mut met[(key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> MET_SHIFT) as usize];
                if slot.0 != key {
                    *slot = (key, pixel(samples, 1.0));
                }
                slot.1
            } else {
                table
                    .get(usize::from(samples[0]))
                    .copied()
                    .unwrap_or_else(|| pixel(samples, alpha_of(i)))
            };
            out.extend_from_slice(&converted[..n_out]);
            if let Some(a) = &mut color_alpha {
                let transparent = samples
                    .iter()
                    .zip(&self.color_key)
                    .all(|(s, [lo, hi])| s >= lo && s <= hi);
                a.push(if transparent { 0 } else { byte(alpha_of(i)) });
            }
        }
        let alpha = color_alpha
            .map(|data| AlphaChannel {
                width: self.width,
                height: self.height,
                data,
            })
            .or_else(|| self.alpha.clone());
        (out, alpha)
    }

    /// Stencil coverage: 255 paints, 0 leaves the destination unchanged.
    pub fn decode_stencil(&self) -> Result<StencilPixels, InterpError> {
        let max = f64::from((1u32 << self.sample_bits) - 1);
        let [lo, hi] = self.decode.first().copied().unwrap_or([0.0, 1.0]);
        let data = self
            .samples
            .iter()
            .step_by(usize::from(self.components))
            .map(|s| byte((1.0 - lo - f64::from(*s) / max * (hi - lo)) as f32))
            .collect();
        Ok(StencilPixels {
            width: self.width,
            height: self.height,
            data,
        })
    }

    /// Samples in the original colour family, reduced to 8 bits without /Decode.
    pub fn decode_samples(&self) -> Result<ImageSamples, InterpError> {
        let data = if self.color_space.is_indexed() {
            self.samples.iter().map(|s| (*s).min(255) as u8).collect()
        } else {
            pixels::samples_to_u8(
                &self.samples,
                self.sample_bits,
                usize::from(self.components),
                None,
            )
        };
        Ok(ImageSamples {
            width: self.width,
            height: self.height,
            components: self.components,
            family: self.color_space.family(),
            data,
        })
    }

    pub(crate) fn load(
        context: ImageContext<'_>,
        object: Option<ObjRef>,
        stream: Stream,
    ) -> Result<PdfImage, InterpError> {
        load(context, object, stream, &[])
    }
}

/// What an image is loaded against: the document, the resources its colour
/// space names resolve in, and the colour conversion of the `Do`.
#[derive(Clone, Copy)]
pub(crate) struct ImageContext<'a> {
    pub(crate) doc: &'a Document,
    pub(crate) resources: &'a Dict,
    pub(crate) cache: &'a ColorSpaceCache,
    pub(crate) params: ColorParams,
    pub(crate) defaults: &'a Arc<DefaultSpaces>,
    /// The columns and rows it is drawn over, when that many samples will do.
    pub(crate) shown: Option<(u32, u32)>,
}

/// `masking`: the images this one is loaded as a mask of, nearest last.
fn load(
    context: ImageContext<'_>,
    object: Option<ObjRef>,
    stream: Stream,
    masking: &[ObjRef],
) -> Result<PdfImage, InterpError> {
    let ImageContext {
        doc,
        resources,
        cache,
        params,
        defaults,
        shown,
    } = context;
    if object.is_some_and(|id| masking.contains(&id)) {
        return Err(InterpError::invalid(
            "an image's masks come back to the image",
        ));
    }
    pdf_host::stack::check()
        .map_err(|_| InterpError::Limit("image masks nested deeper than the stack holds".into()))?;
    let masked: Vec<ObjRef> = masking.iter().copied().chain(object).collect();
    let d = &stream.dict;
    let get = |long: &[u8], short: &[u8]| {
        d.get(long)
            .or_else(|| d.get(short))
            .map(|o| doc.resolve(o))
            .transpose()
    };
    let mut width = get(b"Width", b"W")?
        .and_then(|o| o.as_i64())
        .unwrap_or(0)
        .max(0) as u32;
    let mut height = get(b"Height", b"H")?
        .and_then(|o| o.as_i64())
        .unwrap_or(0)
        .max(0) as u32;
    let is_mask = get(b"ImageMask", b"IM")?
        .and_then(|o| o.as_bool())
        .unwrap_or(false);
    let interpolate = get(b"Interpolate", b"I")?
        .and_then(|o| o.as_bool())
        .unwrap_or(false);
    let color_object = get(b"ColorSpace", b"CS")?;
    let mut color_space = color_object
        .as_ref()
        .and_then(|o| ColorSpace::load(doc, o, Some(resources), cache))
        .unwrap_or_else(ColorSpace::gray);
    let mut bpc = get(b"BitsPerComponent", b"BPC")?
        .and_then(|o| o.as_i64())
        .unwrap_or(if is_mask { 1 } else { 8 }) as u8;
    if is_mask {
        bpc = 1;
        color_space = ColorSpace::gray();
    }
    let filters = get(b"Filter", b"F")?;
    let parms = get(b"DecodeParms", b"DP")?;
    let chain = pdf_core::filters::filter_chain(filters.as_ref(), parms.as_ref());
    let filter = chain
        .last()
        .map(|(n, _)| pdf_core::filters::canonical_filter_name(n.as_bytes()).to_vec());
    let mask = doc.resolve_key(d, b"Mask")?;
    // A colour key names exact samples, which a smaller image does not keep.
    let at_least = shown.filter(|_| mask.as_array().is_none());
    let decoded = pdf_core::filters::decode(stream.raw(), &chain)?;
    let mut data = decoded.data;
    let mut sample_bits = bpc;
    let mut alpha = None;
    let mut coding = ImageCoding::Exact;
    let mut components = color_space.components();
    if let Some(stop) = decoded.stopped {
        let parms = stop.parms.unwrap_or_default();
        match stop.filter.as_bytes() {
            b"DCTDecode" => {
                let image = pdf_codec::decode_dct(
                    &data,
                    &DctParams {
                        color_transform: parms.get_i64(b"ColorTransform").map(|v| v as u32),
                        at_least,
                    },
                )
                .map_err(codec)?;
                width = image.width;
                height = image.height;
                sample_bits = 8;
                if color_object.is_none() {
                    color_space = match image.components {
                        4 => ColorSpace::cmyk(),
                        3 => ColorSpace::rgb(),
                        _ => ColorSpace::gray(),
                    };
                }
                components = usize::from(image.components);
                coding = ImageCoding::Jpeg {
                    tables: image.info.quantization,
                    subsampled: image.info.subsampled,
                };
                data = image.data;
            }
            b"JPXDecode" => {
                let image = pdf_codec::decode_jpx(&data, at_least).map_err(codec)?;
                if !pdf_codec::jpx_is_reversible(&data) {
                    coding = ImageCoding::Jpx;
                }
                width = image.info.width;
                height = image.info.height;
                bpc = image.info.bit_depth;
                sample_bits = 8;
                components = usize::from(image.info.channels - u8::from(image.info.has_alpha));
                if color_object.is_none() {
                    color_space = match components {
                        4 => ColorSpace::cmyk(),
                        3 => ColorSpace::rgb(),
                        _ => ColorSpace::gray(),
                    };
                }
                if image.info.has_alpha {
                    let mut colors =
                        Vec::with_capacity(width as usize * height as usize * components);
                    let mut opacity = Vec::with_capacity(width as usize * height as usize);
                    for p in image.data.chunks_exact(components + 1) {
                        colors.extend_from_slice(&p[..components]);
                        opacity.push(p[components]);
                    }
                    data = colors;
                    alpha = Some(AlphaChannel {
                        width,
                        height,
                        data: opacity,
                    });
                } else {
                    data = image.data;
                }
            }
            b"CCITTFaxDecode" => {
                let params = CcittParams {
                    k: parms.get_i64(b"K").unwrap_or(0) as i32,
                    columns: parms.get_i64(b"Columns").unwrap_or(1728).max(0) as u32,
                    rows: parms.get_i64(b"Rows").unwrap_or(i64::from(height)).max(0) as u32,
                    encoded_byte_align: parms.get_bool(b"EncodedByteAlign").unwrap_or(false),
                    end_of_line: parms.get_bool(b"EndOfLine").unwrap_or(false),
                    end_of_block: parms.get_bool(b"EndOfBlock").unwrap_or(true),
                    black_is_1: parms.get_bool(b"BlackIs1").unwrap_or(false),
                    damaged_rows_before_error: parms
                        .get_i64(b"DamagedRowsBeforeError")
                        .unwrap_or(0)
                        .max(0) as u32,
                };
                let image = pdf_codec::decode_ccitt(&data, &params)
                    .map_err(codec)?
                    .image;
                width = image.width;
                height = image.height;
                data = image.data;
                sample_bits = 1;
                components = 1;
            }
            b"JBIG2Decode" => {
                let globals = parms
                    .get(b"JBIG2Globals")
                    .map(|o| doc.resolve_stream(o))
                    .transpose()?
                    .flatten()
                    .map(|s| doc.decode_stream(&s))
                    .transpose()?
                    .map(|s| s.data);
                let image = pdf_codec::decode_jbig2(&data, globals.as_deref()).map_err(codec)?;
                width = image.width;
                height = image.height;
                data = image.data;
                sample_bits = 1;
                components = 1;
            }
            _ => return Err(InterpError::unsupported("unsupported image filter")),
        }
    }
    // How many samples there may be is up to the memory available: unpacking checks it.
    if width == 0
        || height == 0
        || !matches!(sample_bits, 1 | 2 | 4 | 8 | 16)
        || components == 0
        || components > MAX_COLORANTS
    {
        return Err(InterpError::invalid(
            "image dimensions or samples are invalid",
        ));
    }
    let samples =
        pixels::unpack_samples(&data, width, height, sample_bits, components).map_err(codec)?;
    let decode_object = get(b"Decode", b"D")?;
    let mut decode = color_space.default_decode(sample_bits);
    decode.resize(components, [0.0, 1.0]);
    if let Some(a) = decode_object.as_ref().and_then(Object::as_array) {
        for (slot, pair) in decode.iter_mut().zip(a.as_chunks::<2>().0) {
            if let (Some(lo), Some(hi)) = (pair[0].as_f64(), pair[1].as_f64()) {
                *slot = [lo, hi];
            }
        }
    }
    let smask = doc.resolve_key(d, b"SMask")?;
    let mut matte = Vec::new();
    if let Some(s) = smask.as_stream() {
        let image = load(context, d.get_ref(b"SMask"), s.clone(), &masked)?;
        let max = f64::from((1u32 << image.sample_bits) - 1);
        let [lo, hi] = image.decode[0];
        alpha = Some(AlphaChannel {
            width: image.width,
            height: image.height,
            data: image
                .samples
                .iter()
                .step_by(usize::from(image.components))
                .map(|s| byte((lo + f64::from(*s) / max * (hi - lo)) as f32))
                .collect(),
        });
        if let Some(a) = s.dict.get_array(b"Matte") {
            matte = a.iter().map(|o| o.as_f64().unwrap_or(0.0) as f32).collect();
        }
    } else if let Some(s) = mask.as_stream() {
        let image = load(context, d.get_ref(b"Mask"), s.clone(), &masked)?.decode_stencil()?;
        alpha = Some(AlphaChannel {
            width: image.width,
            height: image.height,
            data: image.data,
        });
    }
    let color_key = mask
        .as_array()
        .map(|a| {
            a.as_chunks::<2>()
                .0
                .iter()
                .take(components)
                .map(|p| {
                    [
                        p[0].as_i64().unwrap_or(0) as u16,
                        p[1].as_i64().unwrap_or(0) as u16,
                    ]
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(PdfImage {
        xobject: object,
        stream,
        width,
        height,
        bits_per_component: bpc,
        sample_bits,
        is_mask,
        interpolate,
        components: components as u8,
        color_space,
        filter,
        coding,
        samples,
        decode,
        alpha,
        color_key,
        matte,
        params,
        defaults: defaults.clone(),
    })
}
fn codec(e: pdf_codec::CodecError) -> InterpError {
    match e {
        pdf_codec::CodecError::Limit { .. } => InterpError::Limit(e.to_string()),
        _ => InterpError::invalid(e.to_string()),
    }
}
fn byte(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}
fn alpha_at(a: &AlphaChannel, w: u32, h: u32, i: usize) -> u8 {
    let x = i % w as usize;
    let y = i / w as usize;
    let mx = x * a.width as usize / w as usize;
    let my = y * a.height as usize / h as usize;
    a.data.get(my * a.width as usize + mx).copied().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icc;

    fn gray_image(bits: u8, width: u32, height: u32, data: Vec<u8>) -> PdfImage {
        let mut dict = Dict::new();
        dict.insert("Width", i64::from(width));
        dict.insert("Height", i64::from(height));
        dict.insert("BitsPerComponent", i64::from(bits));
        dict.insert("ColorSpace", Object::name("DeviceGray"));
        let doc = Document::new();
        let resources = Dict::new();
        let cache = ColorSpaceCache::default();
        let defaults = DefaultSpaces::none();
        let context = ImageContext {
            doc: &doc,
            resources: &resources,
            cache: &cache,
            params: ColorParams::DEFAULT,
            defaults: &defaults,
            shown: None,
        };
        PdfImage::load(context, None, Stream::new(dict, data)).expect("image loads")
    }

    /// Link evaluations while `image` converts to RGB.
    fn evaluations(image: &PdfImage) -> usize {
        let before = icc::evaluations();
        image.decode_rgb().expect("image decodes");
        icc::evaluations() - before
    }

    /// A one-component image converts each sample value once, as
    /// `fz_convert_pixmap_samples` does with its lookup table, never once
    /// per pixel: grey and 1-bit page scans stay as cheap as a copy.
    #[test]
    fn grey_images_convert_each_sample_value_once() {
        let bilevel = gray_image(1, 64, 64, (0..64 * 8).map(|i| (i * 37) as u8).collect());
        let n = evaluations(&bilevel);
        assert!(n <= 2, "{n} evaluations for a 64x64 1-bit image");
        let grey = gray_image(8, 64, 64, (0..64 * 64).map(|i| i as u8).collect());
        let n = evaluations(&grey);
        assert!(n <= 256, "{n} evaluations for a 64x64 8-bit image");
        // The table holds what the per-pixel conversion gives.
        let pixels = grey.decode_rgb().expect("image decodes");
        let defaults = DefaultSpaces::none();
        let mut pixmap = PixmapConversion::new(&defaults);
        let gray = ColorSpace::gray();
        for (sample, rgb) in pixels.rgb.as_chunks::<3>().0.iter().take(256).enumerate() {
            let want = pixmap.rgb(&gray, &[sample as u8], ColorParams::DEFAULT);
            assert_eq!(*rgb, want, "sample {sample}");
        }
    }
}
