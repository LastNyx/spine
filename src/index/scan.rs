//! Finds a run of bytes in a long buffer, sixteen places at a time.

/// Calls `hit` with each place where `needle`, which is not empty, starts in
/// `hay`, in rising order.
pub fn each_hit(hay: &[u8], needle: &[u8], mut hit: impl FnMut(usize)) {
    let Some(last) = hay.len().checked_sub(needle.len()) else {
        return;
    };
    #[allow(unused_mut)]
    let mut at = 0;
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{
            _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
        };
        let end = needle.len() - 1;
        // SAFETY: SSE2 is part of x86_64, and both loads end within `hay`:
        // `at + 15 <= last` and `last + end` is its last byte.
        unsafe {
            let first = _mm_set1_epi8(needle[0] as i8);
            let final_ = _mm_set1_epi8(needle[end] as i8);
            while at + 15 <= last {
                let starts = _mm_loadu_si128(hay.as_ptr().add(at).cast());
                let ends = _mm_loadu_si128(hay.as_ptr().add(at + end).cast());
                let both =
                    _mm_and_si128(_mm_cmpeq_epi8(starts, first), _mm_cmpeq_epi8(ends, final_));
                let mut mask = _mm_movemask_epi8(both) as u32;
                while mask != 0 {
                    let place = at + mask.trailing_zeros() as usize;
                    if hay[place..place + needle.len()] == *needle {
                        hit(place);
                    }
                    mask &= mask - 1;
                }
                at += 16;
            }
        }
    }
    for place in at..=last {
        if hay[place..place + needle.len()] == *needle {
            hit(place);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_a_byte_by_byte_search_finds() {
        let hay: Vec<u8> = (0..200u32)
            .map(|i| b"abcab"[(i * i % 5) as usize])
            .collect();
        for len in [0, 1, 15, 16, 17, 31, 200] {
            let hay = &hay[..len];
            for needle in [&b"a"[..], b"b", b"ab", b"ca", b"bba", b"abcabcabcabcabcabc"] {
                let mut found = Vec::new();
                each_hit(hay, needle, |at| found.push(at));
                let slow: Vec<usize> = (0..len)
                    .filter(|&at| hay[at..].starts_with(needle))
                    .collect();
                assert_eq!(found, slow, "{len} {needle:?}");
            }
        }
    }
}
