//! Pure Rust SBC decoder (Bluetooth A2DP sub-band codec, A2DP specification appendix B).
//!
//! Decodes one frame at a time into interleaved 16-bit PCM. Floating point
//! throughout: on an ARM1176 (VFPv2) this is cheaper than libsbc's 64-bit
//! fixed-point accumulators, and the cost is ~26 multiply-adds per output sample.

mod tables;

use std::fmt;

/// Synchronisation byte that starts every SBC frame.
pub const SYNCWORD: u8 = 0x9C;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelMode {
    Mono,
    DualChannel,
    Stereo,
    JointStereo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allocation {
    Loudness,
    Snr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Not enough bytes for a complete frame.
    TooShort,
    /// The first byte is not [`SYNCWORD`].
    BadSync,
    /// Bitpool outside the range allowed for the channel mode.
    BadBitpool,
    /// Header CRC mismatch (corrupted frame).
    BadCrc,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::TooShort => "truncated SBC frame",
            Error::BadSync => "missing SBC syncword",
            Error::BadBitpool => "invalid SBC bitpool",
            Error::BadCrc => "SBC CRC mismatch",
        })
    }
}

impl std::error::Error for Error {}

/// Parsed SBC frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    freq_index: usize,
    pub blocks: usize,
    pub mode: ChannelMode,
    pub allocation: Allocation,
    pub subbands: usize,
    pub bitpool: usize,
}

impl Header {
    /// Parse the 4 header bytes at the start of `data`. Does not check the CRC.
    pub fn parse(data: &[u8]) -> Result<Header, Error> {
        if data.len() < 4 {
            return Err(Error::TooShort);
        }
        if data[0] != SYNCWORD {
            return Err(Error::BadSync);
        }
        let b = data[1];
        let h = Header {
            freq_index: (b >> 6) as usize,
            blocks: 4 * (((b >> 4) & 3) as usize + 1),
            mode: match (b >> 2) & 3 {
                0 => ChannelMode::Mono,
                1 => ChannelMode::DualChannel,
                2 => ChannelMode::Stereo,
                _ => ChannelMode::JointStereo,
            },
            allocation: if b & 2 != 0 { Allocation::Snr } else { Allocation::Loudness },
            subbands: if b & 1 != 0 { 8 } else { 4 },
            bitpool: data[2] as usize,
        };
        let max = match h.mode {
            ChannelMode::Mono | ChannelMode::DualChannel => 16 * h.subbands,
            _ => 32 * h.subbands,
        };
        if h.bitpool < 2 || h.bitpool > max {
            return Err(Error::BadBitpool);
        }
        Ok(h)
    }

    pub fn sample_rate(&self) -> u32 {
        [16000, 32000, 44100, 48000][self.freq_index]
    }

    pub fn channels(&self) -> usize {
        if self.mode == ChannelMode::Mono { 1 } else { 2 }
    }

    /// PCM samples per channel produced by one frame.
    pub fn samples_per_channel(&self) -> usize {
        self.blocks * self.subbands
    }

    /// Total frame length in bytes, header included.
    pub fn frame_len(&self) -> usize {
        let (nsb, nch, blk, bp) = (self.subbands, self.channels(), self.blocks, self.bitpool);
        4 + (4 * nsb * nch) / 8
            + match self.mode {
                ChannelMode::Mono | ChannelMode::DualChannel => (blk * nch * bp).div_ceil(8),
                ChannelMode::Stereo => (blk * bp).div_ceil(8),
                ChannelMode::JointStereo => (nsb + blk * bp).div_ceil(8),
            }
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    /// Read `n` (<= 16) bits MSB first. The caller guarantees the length.
    #[inline]
    fn read(&mut self, n: usize) -> u32 {
        let mut v = 0u32;
        for _ in 0..n {
            let bit = (self.data[self.pos >> 3] >> (7 - (self.pos & 7))) & 1;
            v = (v << 1) | bit as u32;
            self.pos += 1;
        }
        v
    }
}

/// CRC-8 (x^8 + x^4 + x^3 + x^2 + 1, init 0x0F) over `bits` bits of a bit stream.
fn crc8(mut crc: u8, data: &[u8], bits: usize) -> u8 {
    for i in 0..bits {
        let bit = (data[i >> 3] >> (7 - (i & 7))) & 1;
        let fb = (crc >> 7) ^ bit;
        crc <<= 1;
        if fb != 0 {
            crc ^= 0x1D;
        }
    }
    crc
}

fn allocate_bits(h: &Header, sf: &[[u8; 8]; 2], bits: &mut [[u8; 8]; 2]) {
    let nsb = h.subbands;
    let bitpool = h.bitpool as i32;
    let offset: &[i32] = if nsb == 4 { &tables::OFFSET4[h.freq_index] } else { &tables::OFFSET8[h.freq_index] };
    let bitneed_of = |s: u8, sb: usize| -> i32 {
        match h.allocation {
            Allocation::Snr => s as i32,
            Allocation::Loudness => {
                if s == 0 {
                    -5
                } else {
                    let loudness = s as i32 - offset[sb];
                    if loudness > 0 { loudness / 2 } else { loudness }
                }
            }
        }
    };

    // Mono/dual channel allocate each channel on its own; stereo modes share
    // the bitpool between both channels, interleaving them subband by subband.
    let groups: &[&[usize]] = match h.mode {
        ChannelMode::Mono => &[&[0]],
        ChannelMode::DualChannel => &[&[0], &[1]],
        _ => &[&[0, 1]],
    };
    for chans in groups {
        let mut bitneed = [[0i32; 8]; 2];
        let mut max_bitneed = 0;
        for &ch in chans.iter() {
            for sb in 0..nsb {
                let n = bitneed_of(sf[ch][sb], sb);
                bitneed[ch][sb] = n;
                max_bitneed = max_bitneed.max(n);
            }
        }

        let mut bitcount = 0;
        let mut slicecount = 0;
        let mut bitslice = max_bitneed + 1;
        loop {
            bitslice -= 1;
            bitcount += slicecount;
            slicecount = 0;
            for &ch in chans.iter() {
                for &n in &bitneed[ch][..nsb] {
                    if n > bitslice + 1 && n < bitslice + 16 {
                        slicecount += 1;
                    } else if n == bitslice + 1 {
                        slicecount += 2;
                    }
                }
            }
            if bitcount + slicecount >= bitpool {
                break;
            }
        }
        if bitcount + slicecount == bitpool {
            bitcount += slicecount;
            bitslice -= 1;
        }

        for &ch in chans.iter() {
            for sb in 0..nsb {
                let n = bitneed[ch][sb];
                bits[ch][sb] = if n < bitslice + 2 { 0 } else { (n - bitslice).min(16) as u8 };
            }
        }

        // Distribute the remaining bits: subband by subband, channels interleaved.
        let order = chans.len();
        let mut i = 0;
        while bitcount < bitpool && i < nsb * order {
            let (ch, sb) = (chans[i % order], i / order);
            if bits[ch][sb] >= 2 && bits[ch][sb] < 16 {
                bits[ch][sb] += 1;
                bitcount += 1;
            } else if bitneed[ch][sb] == bitslice + 1 && bitpool > bitcount + 1 {
                bits[ch][sb] = 2;
                bitcount += 2;
            }
            i += 1;
        }
        let mut i = 0;
        while bitcount < bitpool && i < nsb * order {
            let (ch, sb) = (chans[i % order], i / order);
            if bits[ch][sb] < 16 {
                bits[ch][sb] += 1;
                bitcount += 1;
            }
            i += 1;
        }
    }
}

/// Synthesis filter bank state of one channel.
#[derive(Clone)]
struct Synth {
    /// History V of the specification, stored in a sliding window over `buf`:
    /// V[i] == buf[pos + i] for i in 0..10*2M. New values are prepended.
    buf: [f32; BUF_LEN],
    pos: usize,
}

const BUF_LEN: usize = 640;
const V_LEN_8: usize = 160;

impl Synth {
    fn new() -> Self {
        Synth { buf: [0.0; BUF_LEN], pos: BUF_LEN - V_LEN_8 }
    }

    /// Prepend `n` new values; returns the slice where they must be written.
    #[inline]
    fn shift(&mut self, n: usize, vlen: usize) -> &mut [f32] {
        if self.pos < n {
            // Move the part of the history still needed to the top of the buffer.
            let keep = vlen - n;
            let dst = BUF_LEN - vlen + n;
            self.buf.copy_within(self.pos..self.pos + keep, dst);
            self.pos = dst;
        }
        self.pos -= n;
        &mut self.buf[self.pos..self.pos + n]
    }

    fn v(&self) -> &[f32] {
        &self.buf[self.pos..]
    }
}

/// Matrixing coefficients N[k][i] = cos((i + 0.5)(k + M/2)π/M), k in 0..2M.
struct Matrix<const M: usize, const M2: usize> {
    n: [[f32; M]; M2],
}

impl<const M: usize, const M2: usize> Matrix<M, M2> {
    fn new() -> Self {
        let mut n = [[0.0; M]; M2];
        for (k, row) in n.iter_mut().enumerate() {
            for (i, c) in row.iter_mut().enumerate() {
                let m = M as f64;
                *c = ((i as f64 + 0.5) * (k as f64 + m / 2.0) * std::f64::consts::PI / m).cos() as f32;
            }
        }
        Matrix { n }
    }
}

/// The synthesis window is D = -M × C (C: prototype table); verified against libsbc.
const SYNTH_GAIN_4: f32 = -4.0;
const SYNTH_GAIN_8: f32 = -8.0;

pub struct Decoder {
    synth: [Synth; 2],
    m4: Matrix<4, 8>,
    m8: Matrix<8, 16>,
    d4: [f32; 40],
    d8: [f32; 80],
    last: Option<(usize, usize)>,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder").finish_non_exhaustive()
    }
}

impl Decoder {
    pub fn new() -> Self {
        let mut d4 = tables::PROTO_4_40;
        let mut d8 = tables::PROTO_8_80;
        d4.iter_mut().for_each(|c| *c *= SYNTH_GAIN_4);
        d8.iter_mut().for_each(|c| *c *= SYNTH_GAIN_8);
        Decoder { synth: [Synth::new(), Synth::new()], m4: Matrix::new(), m8: Matrix::new(), d4, d8, last: None }
    }

    /// Forget the filter history (call after a stream discontinuity).
    pub fn reset(&mut self) {
        self.synth = [Synth::new(), Synth::new()];
        self.last = None;
    }

    /// Decode the frame at the start of `data`, appending interleaved PCM
    /// (1 or 2 channels, see [`Header::channels`]) to `out`.
    /// Returns the header and the number of bytes consumed.
    pub fn decode_frame(&mut self, data: &[u8], out: &mut Vec<i16>) -> Result<(Header, usize), Error> {
        let h = Header::parse(data)?;
        let len = h.frame_len();
        if data.len() < len {
            return Err(Error::TooShort);
        }
        let (nsb, nch, nblk) = (h.subbands, h.channels(), h.blocks);

        // Filter history is only valid for an unchanged layout.
        if self.last != Some((nsb, nch)) {
            self.reset();
            self.last = Some((nsb, nch));
        }

        let body = &data[4..len];
        let mut r = BitReader::new(body);
        let mut join = [false; 8];
        if h.mode == ChannelMode::JointStereo {
            for j in join.iter_mut().take(nsb) {
                *j = r.read(1) == 1;
            }
            join[nsb - 1] = false; // last bit is reserved
        }
        let mut sf = [[0u8; 8]; 2];
        for ch_sf in sf.iter_mut().take(nch) {
            for s in ch_sf.iter_mut().take(nsb) {
                *s = r.read(4) as u8;
            }
        }
        let crc = crc8(crc8(0x0F, &data[1..3], 16), body, r.pos);
        if crc != data[3] {
            return Err(Error::BadCrc);
        }

        let mut bits = [[0u8; 8]; 2];
        allocate_bits(&h, &sf, &mut bits);

        // Per channel scale of a dequantised level: 2^(sf+1) / levels.
        let mut scale = [[0f32; 8]; 2];
        for ch in 0..nch {
            for sb in 0..nsb {
                let b = bits[ch][sb];
                if b > 0 {
                    scale[ch][sb] = (1u32 << (sf[ch][sb] as u32 + 1)) as f32 / ((1u32 << b) - 1) as f32;
                }
            }
        }

        let base = out.len();
        out.resize(base + nblk * nsb * nch, 0);
        let mut sb_sample = [[0f32; 8]; 2];
        for blk in 0..nblk {
            for ch in 0..nch {
                for sb in 0..nsb {
                    let b = bits[ch][sb] as usize;
                    sb_sample[ch][sb] = if b > 0 {
                        let q = r.read(b) as f32;
                        let s = scale[ch][sb];
                        // 2^(sf+1) * ((2q + 1) / levels - 1)
                        (2.0 * q + 1.0) * s - (1u32 << (sf[ch][sb] as u32 + 1)) as f32
                    } else {
                        0.0
                    };
                }
            }
            if h.mode == ChannelMode::JointStereo {
                for sb in 0..nsb {
                    if join[sb] {
                        let (a, b) = (sb_sample[0][sb], sb_sample[1][sb]);
                        sb_sample[0][sb] = a + b;
                        sb_sample[1][sb] = a - b;
                    }
                }
            }
            for ch in 0..nch {
                let o = base + blk * nsb * nch;
                if nsb == 8 {
                    synthesize::<8, 16, 160>(
                        &mut self.synth[ch],
                        &self.m8,
                        &self.d8,
                        &sb_sample[ch],
                        &mut out[o..],
                        ch,
                        nch,
                    );
                } else {
                    synthesize::<4, 8, 80>(
                        &mut self.synth[ch],
                        &self.m4,
                        &self.d4,
                        &sb_sample[ch][..4],
                        &mut out[o..],
                        ch,
                        nch,
                    );
                }
            }
        }
        Ok((h, len))
    }
}

/// One block of the synthesis filter bank (specification figure 12.3).
#[inline]
fn synthesize<const M: usize, const M2: usize, const VLEN: usize>(
    st: &mut Synth,
    mat: &Matrix<M, M2>,
    d: &[f32],
    s: &[f32],
    out: &mut [i16],
    ch: usize,
    nch: usize,
) {
    let new = st.shift(M2, VLEN);
    for (k, v) in new.iter_mut().enumerate() {
        let row = &mat.n[k];
        let mut acc = 0.0;
        for i in 0..M {
            acc += row[i] * s[i];
        }
        *v = acc;
    }
    let v = st.v();
    for j in 0..M {
        let mut acc = 0.0f32;
        for i in 0..5 {
            acc += v[i * 4 * M + j] * d[i * M2 + j];
            acc += v[i * 4 * M + 3 * M + j] * d[i * M2 + M + j];
        }
        out[j * nch + ch] = acc.round().clamp(-32768.0, 32767.0) as i16;
    }
}

/// Iterate over the SBC frames of a byte stream (e.g. a `.sbc` file).
pub fn decode_stream(data: &[u8], dec: &mut Decoder, out: &mut Vec<i16>) -> Result<Option<Header>, Error> {
    let mut pos = 0;
    let mut last = None;
    while pos < data.len() {
        let (h, n) = dec.decode_frame(&data[pos..], out)?;
        last = Some(h);
        pos += n;
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_len_matches_spec_examples() {
        // 44.1 kHz, 16 blocks, joint stereo, loudness, 8 subbands, bitpool 53:
        // the usual A2DP "high quality" setting, 119 bytes per frame.
        let h = Header::parse(&[0x9C, 0xBD, 53, 0]).unwrap();
        assert_eq!(h.sample_rate(), 44100);
        assert_eq!(h.blocks, 16);
        assert_eq!(h.mode, ChannelMode::JointStereo);
        assert_eq!(h.subbands, 8);
        assert_eq!(h.frame_len(), 119);
        assert_eq!(h.samples_per_channel(), 128);
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(Header::parse(&[0x00, 0, 0, 0]), Err(Error::BadSync));
        assert_eq!(Header::parse(&[0x9C, 0xBD]), Err(Error::TooShort));
        // mono, 4 subbands: at most 16 * 4 = 64
        assert_eq!(Header::parse(&[0x9C, 0x00, 65, 0]), Err(Error::BadBitpool));
    }
}
