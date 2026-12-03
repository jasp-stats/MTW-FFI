//! MTW `Compressed/Data` LZH decoder (LHA-new-style).
//!
//! Tail rule: after the END symbol 510 only the token/end boundary is
//! meaningful — the writer pads the final word with arbitrary bits, so any
//! tail of ≤ 15 bits is accepted regardless of its values
//! (`remaining > 15` → error).
//!
//! Algorithm (MSB-first bits, LHA new-style family, sym 510 = END):
//!   per block: 16-bit token count; temp tree (19 sym, 5-bit count, 3-bit
//!   lengths, 7 = extend with 1-bits, 2-bit zero-run inserted after the 3rd
//!   length); literal tree (9-bit count; escapes 0/1/2 -> 1 / read(4)+3 /
//!   read(9)+20 zeroes, other symbol = length symbol-2; zero count = single
//!   symbol in 9 bits); distance tree (5-bit count, no escapes); canonical
//!   Huffman ordered by (length, symbol). Symbols 0..255 literal; 256..509
//!   match len = sym-253, dist = 2^(d-1) + read(d-1) + 1 (d=0 -> 1), bytewise
//!   overlapping copy; 510 = END of the last block; the final partial byte is
//!   flushed with the [1-run][0-run] tail.

use crate::error::{MtwError, Result};

/// MTW numeric missing value sentinel (see SF30/FORMAT.md).
pub const MISSING_SENTINEL: f64 = 1.23456e30;

/// Default decompressed-size guard.
pub const DEFAULT_MAX_OUTPUT: usize = 256 * 1024 * 1024;

/// MSB-first bit reader over a byte slice.
struct Bits<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Bits { data, position: 0 }
    }

    #[inline]
    fn total_bits(&self) -> usize {
        self.data.len() * 8
    }

    fn read(&mut self, count: usize) -> Result<u32> {
        if self.position + count > self.total_bits() {
            return Err(MtwError::Lzh("Truncated compressed bitstream".into()));
        }
        let mut value: u32 = 0;
        for _ in 0..count {
            let byte = self.data[self.position / 8];
            value = (value << 1) | ((byte >> (7 - self.position % 8)) & 1) as u32;
            self.position += 1;
        }
        Ok(value)
    }

    #[inline]
    fn read_bit(&mut self) -> Result<u32> {
        if self.position >= self.total_bits() {
            return Err(MtwError::Lzh("Truncated compressed bitstream".into()));
        }
        let byte = self.data[self.position / 8];
        let bit = (byte >> (7 - self.position % 8)) & 1;
        self.position += 1;
        Ok(bit as u32)
    }
}

/// Canonical Huffman decoder.
///
/// Codes are assigned in (length, symbol) order; decoding walks widths 1..=16
/// and accepts the first match, which is equivalent for prefix-free canonical
/// codes. A `single` tree returns its symbol WITHOUT consuming bits
/// (load-bearing: single-symbol distance trees appear in real streams).
struct Huffman {
    /// counts per width (1..=16); counts[w] = number of codes of length w.
    counts: [u16; 17],
    /// symbols in canonical (width, symbol) order.
    symbols: Vec<u16>,
    single: Option<u16>,
}

impl Huffman {
    fn from_lengths(lengths: &[u8]) -> Result<Self> {
        if lengths.is_empty() || lengths.iter().any(|&l| l > 16) {
            return Err(MtwError::Lzh("Invalid Huffman code lengths".into()));
        }
        let mut counts = [0u16; 17];
        for &l in lengths {
            if l > 0 {
                counts[l as usize] += 1;
            }
        }
        let mut symbols = Vec::with_capacity(lengths.len());
        let mut code: u32 = 0;
        for width in 1..=16usize {
            for (symbol, &length) in lengths.iter().enumerate() {
                if length == width as u8 {
                    if code >= 1u32 << width {
                        return Err(MtwError::Lzh("Oversubscribed Huffman tree".into()));
                    }
                    symbols.push(symbol as u16);
                    code += 1;
                }
            }
            code <<= 1;
        }
        if code != 1 << 17 {
            return Err(MtwError::Lzh("Incomplete Huffman tree".into()));
        }
        Ok(Huffman { counts, symbols, single: None })
    }

    fn single(symbol: u16) -> Self {
        Huffman {
            counts: [0; 17],
            symbols: vec![symbol],
            single: Some(symbol),
        }
    }

    fn read(&self, bits: &mut Bits<'_>) -> Result<u16> {
        if let Some(s) = self.single {
            return Ok(s);
        }
        let mut code: u32 = 0;
        let mut index: usize = 0;
        let mut first: u32 = 0;
        for width in 1..=16usize {
            code = (code << 1) | bits.read_bit()?;
            let count = self.counts[width] as u32;
            if code - first < count {
                // (code - first) is in range by construction
                return Ok(self.symbols[index + (code - first) as usize]);
            }
            index += count as usize;
            first = (first + count) << 1;
        }
        Err(MtwError::Lzh("Invalid Huffman code".into()))
    }
}

/// The length-code tree (used for both the temp tree, special=true, and the
/// distance tree, special=false).
fn length_tree(bits: &mut Bits<'_>, alphabet_size: usize, special: bool) -> Result<Huffman> {
    let count = bits.read(5)? as usize;
    if count == 0 {
        let symbol = bits.read(5)? as u16;
        if symbol as usize >= alphabet_size {
            return Err(MtwError::Lzh("Invalid single-symbol Huffman tree".into()));
        }
        return Ok(Huffman::single(symbol));
    }
    if count > alphabet_size {
        return Err(MtwError::Lzh("Too many Huffman lengths".into()));
    }
    let mut lengths: Vec<u8> = Vec::with_capacity(count);
    while lengths.len() < count {
        let mut length = bits.read(3)? as u8;
        if length == 7 {
            while bits.read_bit()? == 1 {
                length += 1;
                if length > 16 {
                    return Err(MtwError::Lzh("Huffman code exceeds 16 bits".into()));
                }
            }
        }
        lengths.push(length);
        if special && lengths.len() == 3 {
            let run = bits.read(2)? as usize;
            lengths.extend(std::iter::repeat(0u8).take(run));
        }
    }
    if lengths.len() != count {
        return Err(MtwError::Lzh("Huffman zero run exceeds the table".into()));
    }
    Huffman::from_lengths(&lengths)
}

/// The literal tree.
fn literal_tree(bits: &mut Bits<'_>, lengths_tree: &Huffman) -> Result<Huffman> {
    let count = bits.read(9)? as usize;
    if count == 0 {
        let symbol = bits.read(9)? as u16;
        if symbol > 510 {
            return Err(MtwError::Lzh("Invalid literal/length symbol".into()));
        }
        return Ok(Huffman::single(symbol));
    }
    if count > 511 {
        return Err(MtwError::Lzh("Too many literal/length codes".into()));
    }
    let mut lengths: Vec<u8> = Vec::with_capacity(count);
    while lengths.len() < count {
        let code = lengths_tree.read(bits)?;
        if code <= 2 {
            let run: usize = if code == 0 {
                1
            } else if code == 1 {
                bits.read(4)? as usize + 3
            } else {
                bits.read(9)? as usize + 20
            };
            if lengths.len() + run > count {
                return Err(MtwError::Lzh("Literal-tree zero run exceeds the table".into()));
            }
            lengths.extend(std::iter::repeat(0u8).take(run));
        } else {
            lengths.push((code - 2) as u8);
        }
    }
    Huffman::from_lengths(&lengths)
}

/// Per-stream LZH decode statistics (provenance/debug surface).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LzhStats {
    /// Number of LZH blocks decoded (each block = 16-bit token count + three
    /// trees). A stream always has >= 1 block on success.
    pub blocks: u64,
    /// Total symbol tokens decoded across all blocks (literals + matches;
    /// the END symbol included).
    pub tokens: u64,
}

/// Decode up to and including the END symbol.
fn decode_strict(data: &[u8], max_output: usize) -> Result<Vec<u8>> {
    decode_strict_stats(data, max_output).map(|(out, _)| out)
}

/// [`decode_strict`] that also returns the LZH block/token statistics.
fn decode_strict_stats(data: &[u8], max_output: usize) -> Result<(Vec<u8>, LzhStats)> {
    let mut bits = Bits::new(data);
    let mut output: Vec<u8> = Vec::new();
    let mut stats = LzhStats::default();
    loop {
        let count = bits.read(16)? as usize;
        if count == 0 {
            return Err(MtwError::Lzh("Zero-sized LZH block is not supported".into()));
        }
        stats.blocks += 1;
        stats.tokens += count as u64;
        let lengths = length_tree(&mut bits, 19, true)?;
        let literals = literal_tree(&mut bits, &lengths)?;
        let distances = length_tree(&mut bits, 31, false)?;
        for index in 0..count {
            let symbol = literals.read(&mut bits)?;
            if symbol == 510 {
                if index != count - 1 {
                    return Err(MtwError::Lzh(
                        "End marker precedes the end of its block".into(),
                    ));
                }
                let remaining = bits.total_bits() - bits.position;
                // Minitab 17 leaves nonzero bits in the final padded word.
                // Only the token/end boundary is meaningful, not their values.
                if remaining > 15 {
                    return Err(MtwError::Lzh(
                        "Unexpected data after the LZH end marker".into(),
                    ));
                }
                return Ok((output, stats));
            }
            if symbol < 256 {
                if output.len() >= max_output {
                    return Err(MtwError::Lzh(
                        "Decompressed data exceeds the output limit".into(),
                    ));
                }
                output.push(symbol as u8);
                continue;
            }
            let length = (symbol - 253) as usize;
            let distance_code = distances.read(&mut bits)? as u32;
            let mut distance: usize = if distance_code == 0 {
                0
            } else {
                (1u32 << (distance_code - 1)) as usize + bits.read((distance_code - 1) as usize)? as usize
            };
            distance += 1;
            if distance > output.len() {
                return Err(MtwError::Lzh("LZH back reference precedes the output".into()));
            }
            if output.len() + length > max_output {
                return Err(MtwError::Lzh(
                    "Decompressed data exceeds the output limit".into(),
                ));
            }
            // Deliberate bytewise copy: LZ matches can overlap their source.
            for _ in 0..length {
                let b = output[output.len() - distance];
                output.push(b);
            }
        }
    }
}

/// Decode an LZH payload (the bytes AFTER the 8-byte `[u32 4][u32 len]`
/// framing header).
///
/// Tail policy: after the END symbol 510 the final partial byte is
/// flushed with a per-file `[1-run][0-run]` tail (4-12 nonzero bits observed);
/// only the token/end boundary is meaningful, so any tail of ≤ 15 bits is
/// accepted regardless of its values.
pub fn decompress(data: &[u8]) -> Result<Vec<u8>> {
    decompress_with_limit(data, DEFAULT_MAX_OUTPUT)
}

/// [`decompress`] with an explicit output-size guard.
pub fn decompress_with_limit(data: &[u8], max_output: usize) -> Result<Vec<u8>> {
    decode_strict(data, max_output)
}

/// [`decompress_with_limit`] that also returns the LZH block/token statistics
/// (provenance surface for the FFI metadata JSON).
pub fn decompress_with_stats(data: &[u8], max_output: usize) -> Result<(Vec<u8>, LzhStats)> {
    decode_strict_stats(data, max_output)
}

/// Validate `[u32 version=4][u32 payload_len][payload]`; return the payload.
///
/// `payload_len` must equal the remaining stream size (the exact-length
/// law, observed on all real streams).
pub fn parse_framing(stream: &[u8]) -> Result<&[u8]> {
    if stream.len() < 8 {
        return Err(MtwError::Lzh(
            "Compressed/Data stream shorter than the 8-byte framing".into(),
        ));
    }
    let version = u32::from_le_bytes(stream[0..4].try_into().unwrap());
    let n = u32::from_le_bytes(stream[4..8].try_into().unwrap());
    if version != 4 {
        return Err(MtwError::Lzh(format!(
            "Unsupported compression framing version {version} != 4"
        )));
    }
    let payload = &stream[8..];
    if n as usize != payload.len() {
        return Err(MtwError::Lzh(format!(
            "Framing length {n} != remaining {}",
            payload.len()
        )));
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_rejects_short_stream() {
        assert!(parse_framing(&[0u8; 4]).is_err());
    }

    #[test]
    fn framing_rejects_wrong_version() {
        let mut v = vec![5, 0, 0, 0, 0, 0, 0, 0];
        v.extend_from_slice(&[1, 2, 3]);
        assert!(parse_framing(&v).is_err());
    }

    #[test]
    fn framing_rejects_length_mismatch() {
        let mut v = vec![4, 0, 0, 0, 9, 0, 0, 0];
        v.extend_from_slice(&[1, 2, 3]);
        assert!(parse_framing(&v).is_err());
    }

    #[test]
    fn framing_ok() {
        let mut v = vec![4, 0, 0, 0, 3, 0, 0, 0];
        v.extend_from_slice(&[1, 2, 3]);
        assert_eq!(parse_framing(&v).unwrap(), &[1, 2, 3]);
    }
}
