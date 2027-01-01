// One contiguous BGRX scanline. Padding is excluded by the caller.
pub(super) fn blend(top: &[u16], bottom: &[u16], dst: &mut [u8], weight: u32) {
    assert!(weight <= 256 && top.len() == dst.len() && bottom.len() == dst.len());
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if dst.len() >= 8 && std::is_x86_feature_detected!("sse2") {
        // SAFETY: CPU support and all slice lengths checked above.
        unsafe { sse2(top, bottom, dst, weight) };
        return;
    }
    scalar(top, bottom, dst, weight);
}

fn scalar(top: &[u16], bottom: &[u16], dst: &mut [u8], weight: u32) {
    for ((px, &a), &b) in dst.iter_mut().zip(top).zip(bottom) {
        *px = ((u32::from(a) * (256 - weight) + u32::from(b) * weight + 32768) >> 16) as u8;
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "sse2")]
unsafe fn sse2(top: &[u16], bottom: &[u16], dst: &mut [u8], weight: u32) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;
    // PMADDWD is signed. XOR maps each u16 x to x-32768. The weights
    // sum to 256, so the same correction works for all channels.
    let sign = _mm_set1_epi16(i16::MIN);
    let weights = _mm_set1_epi32(((weight << 16) | (256 - weight)) as i32);
    let correction = _mm_set1_epi32(32768 * 256 + 32768);
    let mask = _mm_set1_epi32(255);
    let n = dst.len() / 8 * 8;
    for i in (0..n).step_by(8) {
        // SAFETY: i+8 <= n <= all lengths. Unaligned 16-byte reads
        // and one 8-byte store access only the active row, never padding.
        unsafe {
            let a = _mm_xor_si128(_mm_loadu_si128(top.as_ptr().add(i).cast()), sign);
            let b = _mm_xor_si128(_mm_loadu_si128(bottom.as_ptr().add(i).cast()), sign);
            let lo = _mm_madd_epi16(_mm_unpacklo_epi16(a, b), weights);
            let hi = _mm_madd_epi16(_mm_unpackhi_epi16(a, b), weights);
            let lo = _mm_srli_epi32::<16>(_mm_add_epi32(lo, correction));
            let hi = _mm_srli_epi32::<16>(_mm_add_epi32(hi, correction));
            // Match the scalar u8 cast even for synthetic inputs above 255*256.
            let words = _mm_packs_epi32(_mm_and_si128(lo, mask), _mm_and_si128(hi, mask));
            let bytes = _mm_packus_epi16(words, words);
            _mm_storel_epi64(dst.as_mut_ptr().add(i).cast(), bytes);
        }
    }
    scalar(&top[n..], &bottom[n..], &mut dst[n..], weight);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_odd_rows_and_all_weights() {
        let edge = [0u16, 1, 127, 128, 32767, 32768, 65280, 65535, 513];
        for width in [1usize, 2, 3, 7, 8, 9, 17, 31] {
            let n = width * 4;
            for offset in 0..16 {
                let mut result = vec![0xa5; offset + (n + 7) * 3];
                let mut expected = result.clone();
                let top: Vec<u16> = (0..offset + (n + 3) * 3)
                    .map(|i| edge[i % edge.len()]).collect();
                let bottom: Vec<u16> = (0..offset + (n + 5) * 3)
                    .map(|i| (i * 13771 + 271) as u16).collect();
                for weight in 0..=256 {
                    for y in 0..3 {
                        let a = &top[offset + y * (n + 3)..][..n];
                        let b = &bottom[offset + y * (n + 5)..][..n];
                        let start = offset + y * (n + 7);
                        scalar(a, b, &mut expected[start..start + n], weight);
                        blend(a, b, &mut result[start..start + n], weight);
                    }
                    assert_eq!(result, expected);
                }
            }
        }
    }

    #[test]
    fn empty_and_exact_end_of_slice() {
        blend(&[], &[], &mut [], 0);
        for n in 1..=33 {
            let mut dst = vec![1; n];
            blend(&vec![65535; n], &vec![65535; n], &mut dst, 256);
            assert_eq!(dst, vec![0; n]);
        }
    }

    #[test]
    #[should_panic]
    fn reject_short_source_before_simd() {
        blend(&[0; 7], &[0; 8], &mut [0; 8], 0);
    }

    #[test]
    #[should_panic]
    fn reject_invalid_weight_before_arithmetic() {
        blend(&[0; 8], &[0; 8], &mut [0; 8], u32::MAX);
    }
}
