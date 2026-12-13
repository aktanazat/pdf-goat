//! JBIG2Decode: embedded PDF streams (plus `/JBIG2Globals`) and standalone
//! `.jb2` files through the locally bounded hayro-jbig2 decoder.

use crate::error::{CodecError, Result, check_dimensions};
use crate::image::BilevelImage;

const CODEC: &str = "jbig2";

/// Collects the decoder's pixels into packed rows with 1 = white, the
/// convention of the JBIG2Decode filter output (ISO 32000-1 7.4.7: JBIG2
/// encodes 1 for black, the filter delivers the image with 0 for black so it
/// draws correctly as 1-bit DeviceGray).
struct Sink {
    width: u32,
    stride: usize,
    row: usize,
    x: u32,
    rows: usize,
    data: Vec<u8>,
}

impl pdf_codec_jbig2::Decoder for Sink {
    fn push_pixel(&mut self, black: bool) {
        if self.row >= self.rows || self.x >= self.width {
            return;
        }
        if !black {
            let i = self.row * self.stride + (self.x / 8) as usize;
            self.data[i] |= 0x80 >> (self.x % 8);
        }
        self.x += 1;
    }

    fn push_pixel_chunk(&mut self, black: bool, chunk_count: u32) {
        if self.row >= self.rows {
            return;
        }
        let start = (self.x / 8) as usize;
        let count = (chunk_count as usize).min(self.stride.saturating_sub(start));
        if !black {
            let base = self.row * self.stride;
            self.data[base + start..base + start + count].fill(0xFF);
        }
        self.x = self
            .x
            .saturating_add(chunk_count.saturating_mul(8))
            .min(self.width);
    }

    fn next_line(&mut self) {
        self.row += 1;
        self.x = 0;
    }
}

fn map_error(err: pdf_codec_jbig2::DecodeError) -> CodecError {
    use pdf_codec_jbig2::{DecodeError, OverflowError};
    match err {
        DecodeError::Overflow(OverflowError::Memory(_)) => {
            CodecError::limit(CODEC, err.to_string())
        }
        _ => CodecError::malformed(CODEC, format!("{err:?}")),
    }
}

fn run(image: &pdf_codec_jbig2::Image<'_>) -> Result<BilevelImage> {
    let (width, height) = (image.width(), image.height());
    check_dimensions(CODEC, width, height, 1)?;
    let stride = (width as usize).div_ceil(8);
    let mut sink = Sink {
        width,
        stride,
        row: 0,
        x: 0,
        rows: height as usize,
        data: vec![0u8; stride * height as usize],
    };
    image.decode(&mut sink).map_err(map_error)?;
    let mut out = BilevelImage {
        width,
        height,
        data: sink.data,
    };
    out.clear_padding();
    Ok(out)
}

/// Decodes the embedded-stream organisation used by PDF (segment headers
/// without a file header), with the optional `/JBIG2Globals` stream first.
/// Generic (arithmetic and MMR), refinement, symbol dictionary and text
/// (arithmetic and Huffman), pattern and halftone regions, end-of-stripe,
/// and unknown-length regions are all handled by the decoder.
pub fn decode_jbig2(data: &[u8], globals: Option<&[u8]>) -> Result<BilevelImage> {
    let image = pdf_codec_jbig2::Image::new_embedded(data, globals).map_err(map_error)?;
    run(&image)
}

/// Decodes a standalone JBIG2 file (sequential or random-access
/// organisation with the `97 4A 42 32 0D 0A 1A 0A` file header).
pub fn decode_jbig2_file(data: &[u8]) -> Result<BilevelImage> {
    let image = pdf_codec_jbig2::Image::new(data).map_err(map_error)?;
    run(&image)
}

/// True when the bytes start with the JBIG2 file header signature.
pub fn is_jbig2_file(data: &[u8]) -> bool {
    data.starts_with(b"\x97JB2\r\n\x1a\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ccitt::encode_ccitt_g4;
    use crate::error::CodecError;

    /// An embedded JBIG2 stream (PDF form): a page info segment and one
    /// immediate lossless generic region coded with MMR (T.6), whose
    /// 1 bits are black.
    fn embedded_mmr_stream(bits_black: &[u8], w: u32, h: u32) -> Vec<u8> {
        let mmr = encode_ccitt_g4(bits_black, w, h, true).unwrap();
        let mut out = Vec::new();
        let segment = |out: &mut Vec<u8>, number: u32, kind: u8, body: &[u8]| {
            out.extend_from_slice(&number.to_be_bytes());
            out.push(kind);
            out.push(0); // no referred-to segments
            out.push(1); // page 1
            out.extend_from_slice(&(body.len() as u32).to_be_bytes());
            out.extend_from_slice(body);
        };
        let mut page = Vec::new();
        page.extend_from_slice(&w.to_be_bytes());
        page.extend_from_slice(&h.to_be_bytes());
        page.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]); // resolution unknown
        page.push(0); // flags: default pixel 0, combination OR
        page.extend_from_slice(&[0, 0]); // not striped
        segment(&mut out, 0, 48, &page);
        let mut region = Vec::new();
        region.extend_from_slice(&w.to_be_bytes());
        region.extend_from_slice(&h.to_be_bytes());
        region.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]); // x, y
        region.push(0); // combination OR
        region.push(1); // MMR = 1, template 0, no TPGDON
        region.extend_from_slice(&mmr);
        segment(&mut out, 1, 38, &region);
        out
    }

    #[test]
    fn generic_region_mmr_known_answer_is_one_for_white() {
        let (w, h) = (37u32, 9u32);
        let stride = (w as usize).div_ceil(8);
        let mut black = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            for x in (y..w as usize).step_by(5) {
                black[y * stride + x / 8] |= 0x80 >> (x % 8);
            }
        }
        black[3 * stride..4 * stride].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0xF8]);
        let stream = embedded_mmr_stream(&black, w, h);
        let img = decode_jbig2(&stream, None).unwrap();
        assert_eq!((img.width, img.height), (w, h));
        let mut expected = BilevelImage {
            width: w,
            height: h,
            data: black.iter().map(|b| !b).collect(),
        };
        expected.clear_padding();
        assert_eq!(img.data, expected.data);
    }

    #[test]
    fn region_larger_than_page_is_clipped_to_the_page() {
        let mut stream = embedded_mmr_stream(&[0xAA, 0x55].repeat(16), 16, 16);
        // The page-info body starts after the eleven-byte segment header.
        stream[11..15].copy_from_slice(&8u32.to_be_bytes());
        stream[15..19].copy_from_slice(&8u32.to_be_bytes());
        let image = decode_jbig2(&stream, None).unwrap();
        assert_eq!((image.width, image.height), (8, 8));
        assert_eq!(image.data, [0x55; 8]);
    }

    #[test]
    fn a_region_far_bigger_than_its_page_is_read_while_memory_holds_it() {
        let mut stream = embedded_mmr_stream(&[0xFF; 32], 16, 16);
        // A small page and a region of nearly four billion pixels, half a gibibyte as a
        // bitmap: more than the page's own budget allowed it, well within memory.
        stream[41..45].copy_from_slice(&65535u32.to_be_bytes());
        stream[45..49].copy_from_slice(&65535u32.to_be_bytes());
        let result = decode_jbig2(&stream, None);
        assert!(
            !matches!(result, Err(CodecError::Limit { .. })),
            "{:?}",
            result.err()
        );
        let valid = embedded_mmr_stream(&[0x0F; 10], 16, 5);
        assert_eq!(decode_jbig2(&valid, None).unwrap().data, [0xF0; 10]);
    }

    #[test]
    fn truncated_region_is_an_error_not_a_panic() {
        let stream = embedded_mmr_stream(&[0x0F; 10], 16, 5);
        let cut = &stream[..stream.len() - 12];
        assert!(matches!(
            decode_jbig2(cut, None),
            Err(CodecError::Malformed { .. })
        ));
        assert!(matches!(
            decode_jbig2_file(b"\x97JB2\r\n\x1a\n\x01"),
            Err(CodecError::Malformed { .. })
        ));
    }

    /// The MQ coder's probability states (T.88 table E.1): Qe, next state after the more
    /// probable symbol, after the less probable one, and whether the less probable one swaps
    /// which symbol is more probable.
    const QE: [(u32, usize, usize, bool); 47] = [
        (0x5601, 1, 1, true),
        (0x3401, 2, 6, false),
        (0x1801, 3, 9, false),
        (0x0AC1, 4, 12, false),
        (0x0521, 5, 29, false),
        (0x0221, 38, 33, false),
        (0x5601, 7, 6, true),
        (0x5401, 8, 14, false),
        (0x4801, 9, 14, false),
        (0x3801, 10, 14, false),
        (0x3001, 11, 17, false),
        (0x2401, 12, 18, false),
        (0x1C01, 13, 20, false),
        (0x1601, 29, 21, false),
        (0x5601, 15, 14, true),
        (0x5401, 16, 14, false),
        (0x5101, 17, 15, false),
        (0x4801, 18, 16, false),
        (0x3801, 19, 17, false),
        (0x3401, 20, 18, false),
        (0x3001, 21, 19, false),
        (0x2801, 22, 19, false),
        (0x2401, 23, 20, false),
        (0x2201, 24, 21, false),
        (0x1C01, 25, 22, false),
        (0x1801, 26, 23, false),
        (0x1601, 27, 24, false),
        (0x1401, 28, 25, false),
        (0x1201, 29, 26, false),
        (0x1101, 30, 27, false),
        (0x0AC1, 31, 28, false),
        (0x09C1, 32, 29, false),
        (0x08A1, 33, 30, false),
        (0x0521, 34, 31, false),
        (0x0441, 35, 32, false),
        (0x02A1, 36, 33, false),
        (0x0221, 37, 34, false),
        (0x0141, 38, 35, false),
        (0x0111, 39, 36, false),
        (0x0085, 40, 37, false),
        (0x0049, 41, 38, false),
        (0x0025, 42, 39, false),
        (0x0015, 43, 40, false),
        (0x0009, 44, 41, false),
        (0x0005, 45, 42, false),
        (0x0001, 45, 43, false),
        (0x5601, 46, 46, false),
    ];

    /// The MQ arithmetic encoder of T.88 annex E.2. `out[0]` stands for the byte before
    /// the data, which `finish` drops.
    struct Encoder {
        a: u32,
        c: u32,
        ct: u32,
        out: Vec<u8>,
    }

    impl Encoder {
        fn new() -> Self {
            Encoder {
                a: 0x8000,
                c: 0,
                ct: 12,
                out: vec![0],
            }
        }

        /// Codes `bit` in the context `(state, more probable symbol)`.
        fn encode(&mut self, context: &mut (usize, u8), bit: u8) {
            let (qe, nmps, nlps, switch) = QE[context.0];
            self.a -= qe;
            if bit == context.1 {
                if self.a & 0x8000 != 0 {
                    self.c += qe;
                    return;
                }
                if self.a < qe {
                    self.a = qe;
                } else {
                    self.c += qe;
                }
                context.0 = nmps;
            } else {
                if self.a < qe {
                    self.c += qe;
                } else {
                    self.a = qe;
                }
                if switch {
                    context.1 = 1 - context.1;
                }
                context.0 = nlps;
            }
            while self.a & 0x8000 == 0 {
                self.a <<= 1;
                self.c <<= 1;
                self.ct -= 1;
                if self.ct == 0 {
                    self.byte_out();
                }
            }
        }

        fn byte_out(&mut self) {
            let last = self.out.len() - 1;
            if self.out[last] == 0xFF {
                self.out.push((self.c >> 20) as u8);
                self.c &= 0xFFFFF;
                self.ct = 7;
            } else if self.c < 0x800_0000 {
                self.out.push((self.c >> 19) as u8);
                self.c &= 0x7FFFF;
                self.ct = 8;
            } else {
                self.out[last] += 1;
                if self.out[last] == 0xFF {
                    self.c &= 0x7FF_FFFF;
                    self.out.push((self.c >> 20) as u8);
                    self.c &= 0xFFFFF;
                    self.ct = 7;
                } else {
                    self.out.push((self.c >> 19) as u8);
                    self.c &= 0x7FFFF;
                    self.ct = 8;
                }
            }
        }

        fn finish(mut self) -> Vec<u8> {
            let top = self.c + self.a;
            self.c |= 0xFFFF;
            if self.c >= top {
                self.c -= 0x8000;
            }
            self.c <<= self.ct;
            self.byte_out();
            self.c <<= self.ct;
            self.byte_out();
            self.out.extend_from_slice(&[0xFF, 0xAC]);
            self.out.remove(0);
            self.out
        }
    }

    /// T.88 annex A.2: `value` (`None` for OOB) in an integer coder's 512 contexts.
    fn encode_integer(encoder: &mut Encoder, contexts: &mut [(usize, u8)], value: Option<i32>) {
        let mut prev = 1usize;
        let mut bit = |encoder: &mut Encoder, bit: u8| {
            encoder.encode(&mut contexts[prev], bit);
            prev = if prev < 256 {
                (prev << 1) | usize::from(bit)
            } else {
                (((prev << 1) | usize::from(bit)) & 511) | 256
            };
        };
        let (sign, magnitude) = match value {
            None => (1, 0),
            Some(value) => (u8::from(value < 0), value.unsigned_abs()),
        };
        bit(encoder, sign);
        let (prefix, offset, bits): (&[u8], u32, u32) = match magnitude {
            0..=3 => (&[0], 0, 2),
            4..=19 => (&[1, 0], 4, 4),
            20..=83 => (&[1, 1, 0], 20, 6),
            84..=339 => (&[1, 1, 1, 0], 84, 8),
            340..=4435 => (&[1, 1, 1, 1, 0], 340, 12),
            _ => (&[1, 1, 1, 1, 1], 4436, 32),
        };
        for &b in prefix {
            bit(encoder, b);
        }
        let rest = magnitude - offset;
        for shift in (0..bits).rev() {
            bit(encoder, ((rest >> shift) & 1) as u8);
        }
    }

    #[test]
    fn a_text_region_of_ten_thousand_and_one_instances_is_drawn() {
        // A one-pixel symbol placed 10,001 times along one strip: past the 10,000 instances
        // a text region was refused at.
        let segment = |out: &mut Vec<u8>, number: u32, kind: u8, refers: &[u8], body: &[u8]| {
            out.extend_from_slice(&number.to_be_bytes());
            out.push(kind);
            out.push(u8::try_from(refers.len()).expect("few") << 5);
            out.extend_from_slice(refers);
            out.push(1); // page 1
            out.extend_from_slice(&u32::try_from(body.len()).expect("small").to_be_bytes());
            out.extend_from_slice(body);
        };
        let mut stream = Vec::new();
        let mut page = Vec::new();
        page.extend_from_slice(&64u32.to_be_bytes());
        page.extend_from_slice(&64u32.to_be_bytes());
        page.extend_from_slice(&[0; 8]);
        page.push(0);
        page.extend_from_slice(&[0, 0]);
        segment(&mut stream, 0, 48, &[], &page);
        // Symbol dictionary, Huffman coded with the standard tables: a height class of
        // height 1 (B.4 "0"), one symbol of width 1 (B.2 "10"), the end of the class (B.2 OOB
        // "111111"), an uncompressed bitmap (B.1 "0" "0000"), the bitmap's byte, and the export
        // runs 0 and 1 (B.1 "0" "0000", "0" "0001").
        let mut dictionary = vec![0, 1];
        dictionary.extend_from_slice(&1u32.to_be_bytes());
        dictionary.extend_from_slice(&1u32.to_be_bytes());
        dictionary.extend_from_slice(&[0b0101_1111, 0b1000_0000, 0x80, 0b0000_0000, 0b0100_0000]);
        segment(&mut stream, 1, 0, &[], &dictionary);
        // The text region, arithmetic coded: the strip starts at 0, its first symbol at 0,
        // each next one 0 further on, and an OOB ends the strip after 10,001. One symbol
        // takes no bits to name.
        let mut encoder = Encoder::new();
        let mut delta_t = vec![(0, 0); 512];
        let mut first_s = vec![(0, 0); 512];
        let mut delta_s = vec![(0, 0); 512];
        encode_integer(&mut encoder, &mut delta_t, Some(0));
        encode_integer(&mut encoder, &mut delta_t, Some(0));
        encode_integer(&mut encoder, &mut first_s, Some(0));
        for _ in 1..10_001 {
            encode_integer(&mut encoder, &mut delta_s, Some(0));
        }
        encode_integer(&mut encoder, &mut delta_s, None);
        let mut region = Vec::new();
        region.extend_from_slice(&64u32.to_be_bytes());
        region.extend_from_slice(&64u32.to_be_bytes());
        region.extend_from_slice(&[0; 8]);
        region.push(0);
        region.extend_from_slice(&[0x00, 0x10]); // arithmetic coding, top-left corner
        region.extend_from_slice(&10_001u32.to_be_bytes());
        region.extend_from_slice(&encoder.finish());
        segment(&mut stream, 2, 6, &[1], &region);
        let image = decode_jbig2(&stream, None).expect("decodes");
        // 1 is white: the symbol blackens the top-left pixel and nothing else.
        assert_eq!(image.data[0], 0x7F);
        assert!(image.data[1..].iter().all(|&byte| byte == 0xFF));
    }

    #[test]
    fn a_text_region_asking_for_more_instances_than_its_data_holds_fails() {
        // A 98-byte stream: a one-pixel symbol, then a text region that asks for 4,294,967,295
        // instances and encodes 100. Fed only the 0xFF bytes the coder is extended with, the
        // decoder went on placing the symbol for minutes.
        let segment = |out: &mut Vec<u8>, number: u32, kind: u8, refers: &[u8], body: &[u8]| {
            out.extend_from_slice(&number.to_be_bytes());
            out.push(kind);
            out.push(u8::try_from(refers.len()).expect("few") << 5);
            out.extend_from_slice(refers);
            out.push(1); // page 1
            out.extend_from_slice(&u32::try_from(body.len()).expect("small").to_be_bytes());
            out.extend_from_slice(body);
        };
        let mut stream = Vec::new();
        let mut page = Vec::new();
        page.extend_from_slice(&64u32.to_be_bytes());
        page.extend_from_slice(&64u32.to_be_bytes());
        page.extend_from_slice(&[0; 8]);
        page.push(0);
        page.extend_from_slice(&[0, 0]);
        segment(&mut stream, 0, 48, &[], &page);
        let mut dictionary = vec![0, 1];
        dictionary.extend_from_slice(&1u32.to_be_bytes());
        dictionary.extend_from_slice(&1u32.to_be_bytes());
        dictionary.extend_from_slice(&[0b0101_1111, 0b1000_0000, 0x80, 0b0000_0000, 0b0100_0000]);
        segment(&mut stream, 1, 0, &[], &dictionary);
        let mut encoder = Encoder::new();
        let mut delta_t = vec![(0, 0); 512];
        let mut first_s = vec![(0, 0); 512];
        let mut delta_s = vec![(0, 0); 512];
        encode_integer(&mut encoder, &mut delta_t, Some(0));
        encode_integer(&mut encoder, &mut delta_t, Some(0));
        encode_integer(&mut encoder, &mut first_s, Some(0));
        for _ in 0..100 {
            encode_integer(&mut encoder, &mut delta_s, Some(0));
        }
        let mut region = Vec::new();
        region.extend_from_slice(&64u32.to_be_bytes());
        region.extend_from_slice(&64u32.to_be_bytes());
        region.extend_from_slice(&[0; 8]);
        region.push(0);
        region.extend_from_slice(&[0x00, 0x10]); // arithmetic coding, top-left corner
        region.extend_from_slice(&u32::MAX.to_be_bytes());
        region.extend_from_slice(&encoder.finish());
        segment(&mut stream, 2, 6, &[1], &region);
        assert!(decode_jbig2(&stream, None).is_err());
    }
}
