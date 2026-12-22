//! Per-row pixel kernels of the playback path: NV12 resampling and NV12 -> RGBA.
//!
//! Every kernel has one portable body. On CPUs with AVX2 the same body is compiled a second time
//! with AVX2 enabled (or replaced by an equivalent intrinsic loop), so both paths produce
//! identical bytes.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

/// One output byte of a horizontal resample: source byte indices and the 16.16 weight of the second.
pub(crate) type Tap = (usize, usize, u32);

/// Horizontal taps of one plane plus the same taps grouped for SIMD, four outputs per group.
#[derive(Default)]
pub(crate) struct RowTaps {
    taps: Vec<Tap>,
    groups: Vec<TapGroup>,
    src_len: usize,
}

/// Four taps that all read from the 16 source bytes at `start`.
struct TapGroup {
    start: usize,
    /// Per output: `[first source byte, 0, second source byte, 0]`.
    shuffle: [u8; 16],
    weights: [i32; 4],
}

impl RowTaps {
    /// `src_len` is the number of source bytes every row passed to [`Self::resample`] has.
    pub(crate) fn set(&mut self, taps: impl Iterator<Item = Tap>, src_len: usize) {
        self.taps.clear();
        self.taps.extend(taps);
        self.groups.clear();
        self.src_len = src_len;
        for four in self.taps.as_chunks::<4>().0 {
            let start = four.iter().map(|t| t.0.min(t.1)).min().unwrap_or(0);
            let end = four.iter().map(|t| t.0.max(t.1)).max().unwrap_or(0);
            // Groups are consumed from the left; the scalar loop finishes whatever follows the first
            // one that would read past the row or does not fit one 16-byte load.
            if start + 16 > src_len || end >= start + 16 {
                break;
            }
            let mut shuffle = [0x80u8; 16];
            let mut weights = [0i32; 4];
            for (i, &(a, b, w)) in four.iter().enumerate() {
                shuffle[i * 4] = (a - start) as u8;
                shuffle[i * 4 + 2] = (b - start) as u8;
                weights[i] = w as i32;
            }
            self.groups.push(TapGroup { start, shuffle, weights });
        }
    }

    /// Resamples one row. `out` must be as long as the taps and `src` as long as `set` was told.
    pub(crate) fn resample(&self, src: &[u8], out: &mut [u8]) {
        #[allow(unused_mut)]
        let mut done = 0;
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            assert!(src.len() >= self.src_len);
            // SAFETY: AVX2 was detected, and `set` kept only groups that end within `src_len`.
            done = unsafe { resample_avx2(&self.groups, src, out) };
        }
        for (dst, &(a, b, w)) in out[done..].iter_mut().zip(&self.taps[done..]) {
            *dst = lerp(src[a], src[b], w);
        }
    }
}

/// 16.16 fixed-point blend of two samples, rounded.
#[inline(always)]
pub(crate) fn lerp(a: u8, b: u8, w: u32) -> u8 {
    ((u32::from(a) * (65536 - w) + u32::from(b) * w + 32768) >> 16) as u8
}

/// Returns the number of outputs written. Every group must satisfy `start + 16 <= src.len()`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn resample_avx2(groups: &[TapGroup], src: &[u8], out: &mut [u8]) -> usize {
    let round = _mm256_set1_epi32(32768);
    let low = _mm256_set1_epi32(0xffff);
    let pack = _mm256_setr_epi8(
        0, 4, 8, 12, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        0, 4, 8, 12, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
    );
    let mut done = 0;
    for (pair, dst) in groups.as_chunks::<2>().0.iter().zip(out.as_chunks_mut::<8>().0) {
        let [a, b] = pair;
        // SAFETY: the caller guarantees both 16-byte loads are in bounds.
        let bytes = unsafe {
            _mm256_set_m128i(
                _mm_loadu_si128(src.as_ptr().add(b.start).cast()),
                _mm_loadu_si128(src.as_ptr().add(a.start).cast()),
            )
        };
        let (shuffle, weights) = unsafe {
            (
                _mm256_set_m128i(_mm_loadu_si128(b.shuffle.as_ptr().cast()), _mm_loadu_si128(a.shuffle.as_ptr().cast())),
                _mm256_set_m128i(_mm_loadu_si128(b.weights.as_ptr().cast()), _mm_loadu_si128(a.weights.as_ptr().cast())),
            )
        };
        let both = _mm256_shuffle_epi8(bytes, shuffle);
        let first = _mm256_and_si256(both, low);
        let second = _mm256_srli_epi32::<16>(both);
        // first * (65536 - w) + second * w == (first << 16) + (second - first) * w
        let step = _mm256_mullo_epi32(_mm256_sub_epi32(second, first), weights);
        let sum = _mm256_add_epi32(_mm256_add_epi32(_mm256_slli_epi32::<16>(first), step), round);
        let packed = _mm256_shuffle_epi8(_mm256_srli_epi32::<16>(sum), pack);
        let lo = _mm256_castsi256_si128(packed);
        let hi = _mm256_extracti128_si256::<1>(packed);
        *dst = (_mm_cvtsi128_si64(_mm_unpacklo_epi32(lo, hi)) as u64).to_le_bytes();
        done += 8;
    }
    done
}

/// Compiles `$body` twice, once with AVX2, and picks one at run time.
macro_rules! avx2_dispatch {
    ($(#[$doc:meta])* fn $name:ident / $avx2:ident / $body:ident ($($arg:ident: $ty:ty),* $(,)?)) => {
        $(#[$doc])*
        pub(crate) fn $name($($arg: $ty),*) {
            #[cfg(target_arch = "x86_64")]
            if is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 was detected and the body is safe code.
                return unsafe { $avx2($($arg),*) };
            }
            $body($($arg),*);
        }
        #[cfg(target_arch = "x86_64")]
        #[target_feature(enable = "avx2")]
        unsafe fn $avx2($($arg: $ty),*) {
            $body($($arg),*);
        }
    };
}

avx2_dispatch! {
    /// Blends two rows of samples with the 16.16 weight `w` of the second.
    fn blend_rows / blend_rows_avx2 / blend_rows_body(a: &[u8], b: &[u8], w: u32, out: &mut [u8])
}

#[inline(always)]
fn blend_rows_body(a: &[u8], b: &[u8], w: u32, out: &mut [u8]) {
    for ((dst, &a), &b) in out.iter_mut().zip(a).zip(b) {
        *dst = lerp(a, b, w);
    }
}

/// Chroma contribution of one NV12 row to each output pixel, reused by the two luma rows it covers.
#[derive(Default)]
pub(crate) struct ChromaRow {
    r: Vec<i32>,
    g: Vec<i32>,
    b: Vec<i32>,
}

impl ChromaRow {
    /// Expands interleaved Cb/Cr bytes to two pixels per pair.
    pub(crate) fn load(&mut self, uv: &[u8]) {
        let w = uv.len() & !1;
        for v in [&mut self.r, &mut self.g, &mut self.b] {
            v.resize(w, 0);
        }
        chroma_terms(uv, &mut self.r, &mut self.g, &mut self.b);
    }

    /// Converts one luma row to opaque RGBA with the loaded chroma (BT.709 limited range).
    pub(crate) fn write_rgba(&self, y: &[u8], out: &mut [u8]) {
        rgba_row(y, &self.r, &self.g, &self.b, out.as_chunks_mut::<4>().0);
    }
}

avx2_dispatch! {
    fn chroma_terms / chroma_terms_avx2 / chroma_terms_body(uv: &[u8], r: &mut [i32], g: &mut [i32], b: &mut [i32])
}

#[inline(always)]
fn chroma_terms_body(uv: &[u8], r: &mut [i32], g: &mut [i32], b: &mut [i32]) {
    let pairs = uv.as_chunks::<2>().0.iter();
    let out = r.as_chunks_mut::<2>().0.iter_mut().zip(g.as_chunks_mut::<2>().0).zip(b.as_chunks_mut::<2>().0);
    for (&[cb, cr], ((r, g), b)) in pairs.zip(out) {
        let (cb, cr) = (i32::from(cb) - 128, i32::from(cr) - 128);
        *r = [459 * cr; 2];
        *g = [-55 * cb - 136 * cr; 2];
        *b = [541 * cb; 2];
    }
}

avx2_dispatch! {
    fn rgba_row / rgba_row_avx2 / rgba_row_body(y: &[u8], r: &[i32], g: &[i32], b: &[i32], out: &mut [[u8; 4]])
}

#[inline(always)]
fn rgba_row_body(y: &[u8], r: &[i32], g: &[i32], b: &[i32], out: &mut [[u8; 4]]) {
    for ((((dst, &y), &r), &g), &b) in out.iter_mut().zip(y).zip(r).zip(g).zip(b) {
        let luma = 298 * (i32::from(y) - 16).max(0) + 128;
        let channel = |term: i32| ((luma + term) >> 8).clamp(0, 255) as u32;
        *dst = (channel(r) | channel(g) << 8 | channel(b) << 16 | 0xff00_0000).to_le_bytes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic byte noise covering the full range.
    fn noise(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 11) as u8
            })
            .collect()
    }

    #[test]
    fn resample_matches_the_scalar_formula_for_every_ratio() {
        for (src, dst) in [(1280usize, 720usize), (1920, 720), (2560, 720), (3840, 720), (854, 720), (90, 64), (16, 8), (10, 6), (6, 6)] {
            let row = noise(src, src as u32);
            let taps: Vec<Tap> = (0..dst)
                .map(|d| {
                    let pos = ((2 * d as u64 + 1) * src as u64 * 32768 / dst as u64).saturating_sub(32768);
                    let a = ((pos >> 16) as usize).min(src - 1);
                    (a, (a + 1).min(src - 1), (pos & 0xffff) as u32)
                })
                .collect();
            let mut table = RowTaps::default();
            table.set(taps.iter().copied(), src);
            let mut out = vec![0; dst];
            table.resample(&row, &mut out);
            let want: Vec<u8> = taps.iter().map(|&(a, b, w)| lerp(row[a], row[b], w)).collect();
            assert_eq!(out, want, "{src} -> {dst}");
        }
    }

    #[test]
    fn rgba_rows_match_the_scalar_converter_for_every_luma_and_chroma() {
        let mut chroma = ChromaRow::default();
        let y: Vec<u8> = (0..=255).collect();
        for cb in (0..=255u8).step_by(5) {
            for cr in (0..=255u8).step_by(5) {
                chroma.load(&[cb, cr].repeat(128));
                let mut out = vec![0; 1024];
                chroma.write_rgba(&y, &mut out);
                for (&y, px) in y.iter().zip(out.as_chunks::<4>().0) {
                    let [r, g, b] = crate::library::yuv_to_rgb(y, cb, cr);
                    assert_eq!(*px, [r, g, b, 255], "y {y} cb {cb} cr {cr}");
                }
            }
        }
    }

    #[test]
    fn blend_covers_odd_lengths_and_extreme_weights() {
        let (a, b) = (noise(77, 3), noise(77, 9));
        for w in [0, 1, 32768, 65535] {
            let mut out = vec![0; 77];
            blend_rows(&a, &b, w, &mut out);
            assert!(out.iter().zip(a.iter().zip(&b)).all(|(&o, (&a, &b))| o == lerp(a, b, w)));
        }
    }
}
