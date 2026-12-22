//! JPEG encoding through `jpeg-encoder` (baseline, 4:2:0 chroma
//! subsampling for colour, JFIF header with resolution).

use jpeg_encoder::{
    ColorType, Encoder, PixelDensity, PixelDensityUnit, QuantizationTableType, SamplingFactor,
};

use crate::error::{CodecError, Result, check_dimensions};
use crate::image::check_len;

const CODEC: &str = "jpeg";

/// Sample layout accepted by [`encode_jpeg`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JpegColor {
    /// 8-bit gray.
    Gray,
    /// 8-bit RGB, stored as YCbCr.
    Rgb,
    /// 8-bit DeviceCMYK (0 = no ink). Stored the way Adobe writers do:
    /// samples inverted with an APP14 marker, so a PDF embedding the result
    /// needs `/Decode [1 0 1 0 1 0 1 0]` (see
    /// [`crate::JpegInfo::adobe_inverted_cmyk`]).
    Cmyk,
}

/// How coarsely [`encode_jpeg_blocks`] rounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JpegRounding<'a> {
    /// `1..=100`, as encoders number it.
    Quality(u8),
    /// By these tables, one for each component in rows, of a file the samples came from
    /// ([`crate::JpegInfo::quantization`]): what it had rounded already then stays as it is.
    Like(&'a [[u16; 64]]),
}

/// Encodes gray or RGB samples as a baseline JPEG that stores every component at full size, so
/// each 8 by 8 block of the image depends on its own samples alone.
pub fn encode_jpeg_blocks(
    data: &[u8],
    width: u32,
    height: u32,
    color: JpegColor,
    rounding: JpegRounding<'_>,
) -> Result<Vec<u8>> {
    let quality = match rounding {
        JpegRounding::Quality(quality) => quality,
        JpegRounding::Like(_) => 100,
    };
    encode(data, width, height, color, quality, |encoder| {
        encoder.set_sampling_factor(SamplingFactor::F_1_1);
        encoder.set_optimized_huffman_tables(true);
        if let JpegRounding::Like(tables) = rounding {
            let (Some(first), Some(last)) = (tables.first(), tables.last()) else {
                return Err(CodecError::invalid(CODEC, "no quantization table"));
            };
            if tables
                .iter()
                .flatten()
                .any(|step| !(1..=255).contains(step))
            {
                return Err(CodecError::unsupported(CODEC, "16-bit quantization"));
            }
            encoder.set_quantization_tables(
                QuantizationTableType::Custom(Box::new(*first)),
                QuantizationTableType::Custom(Box::new(*last)),
            );
        }
        Ok(())
    })
}

/// Encodes interleaved 8-bit samples as a baseline JPEG. `quality` is
/// clamped to `1..=100`; `dpi`, when given, is written to the JFIF header
/// (rounded to whole dots per inch).
pub fn encode_jpeg(
    data: &[u8],
    width: u32,
    height: u32,
    color: JpegColor,
    quality: u8,
    dpi: Option<(f64, f64)>,
) -> Result<Vec<u8>> {
    encode(data, width, height, color, quality, |encoder| {
        if let Some((x, y)) = dpi {
            let clamp = |v: f64| v.round().clamp(1.0, f64::from(u16::MAX)) as u16;
            encoder.set_density(PixelDensity {
                density: (clamp(x), clamp(y)),
                unit: PixelDensityUnit::Inches,
            });
        }
        Ok(())
    })
}

fn encode(
    data: &[u8],
    width: u32,
    height: u32,
    color: JpegColor,
    quality: u8,
    set: impl FnOnce(&mut Encoder<&mut Vec<u8>>) -> Result<()>,
) -> Result<Vec<u8>> {
    check_dimensions(CODEC, width, height, 32)?;
    let (w, h) = match (u16::try_from(width), u16::try_from(height)) {
        (Ok(w), Ok(h)) => (w, h),
        _ => {
            return Err(CodecError::limit(
                CODEC,
                format!("{width}x{height} exceeds the JPEG limit of 65535"),
            ));
        }
    };
    let (channels, color_type) = match color {
        JpegColor::Gray => (1, ColorType::Luma),
        JpegColor::Rgb => (3, ColorType::Rgb),
        JpegColor::Cmyk => (4, ColorType::Cmyk),
    };
    check_len(CODEC, data, width, height, channels, 8)?;
    let mut out = Vec::with_capacity(data.len() / 4 + 1024);
    let mut encoder = Encoder::new(&mut out, quality.clamp(1, 100));
    set(&mut encoder)?;
    encoder
        .encode(data, w, h, color_type)
        .map_err(|e| CodecError::invalid(CODEC, e.to_string()))?;
    Ok(out)
}
