//! "Did you mean …?" — names in an index close to a query that found nothing.
//!
//! Every name in scope is compared, in parallel, word by word: `UserServce` finds
//! `UserService.kt`, `invoce` finds `invoice-2023.pdf`. A banded edit distance with an
//! early exit keeps it to a few milliseconds per million names.

use rayon::prelude::*;

use crate::fold;
use crate::store::MappedIndex;

/// Edit distance between `a` and `b`, or `None` if it is more than `max`.
/// Uses Myers' bit-parallel `u64` algorithm (zero heap allocations) for `a.len() <= 64`,
/// falling back to a stack/banded DP for longer strings.
pub fn distance(a: &[u8], b: &[u8], max: usize) -> Option<usize> {
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    if a.is_empty() {
        return Some(b.len());
    }
    if b.is_empty() {
        return Some(a.len());
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if short.len() <= 64 {
        let m = short.len();
        let mut peq = [0u64; 256];
        for (i, &ch) in short.iter().enumerate() {
            peq[ch as usize] |= 1u64 << i;
        }
        let mut pv: u64 = !0u64;
        let mut mv: u64 = 0u64;
        let mut score = m;
        let high_bit = 1u64 << (m - 1);
        for &ch in long {
            let eq = peq[ch as usize];
            let xv = eq | mv;
            let xh = (((eq & pv).wrapping_add(pv)) ^ pv) | eq;
            let mut ph = mv | !(xh | pv);
            let mut mh = pv & xh;
            if (ph & high_bit) != 0 {
                score += 1;
            } else if (mh & high_bit) != 0 {
                score -= 1;
            }
            ph = (ph << 1) | 1;
            mh <<= 1;
            pv = mh | !(xv | ph);
            mv = ph & xv;
        }
        return (score <= max).then_some(score);
    }
    let mut prev: Vec<usize> = (0..=long.len()).collect();
    let mut cur = vec![0; long.len() + 1];
    for (i, &ca) in short.iter().enumerate() {
        cur[0] = i + 1;
        let mut best = cur[0];
        for (j, &cb) in long.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != cb);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
            best = best.min(cur[j + 1]);
        }
        if best > max {
            return None;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    Some(prev[long.len()]).filter(|&d| d <= max)
}

fn allowed(len: usize) -> usize {
    match len {
        0..=3 => 0,
        4..=5 => 1,
        6..=9 => 2,
        _ => 3,
    }
}

/// How close a folded name is to the folded query: zero heap allocations using stack slices.
fn closeness(q: &[u8], name: &[u8], max: usize) -> Option<usize> {
    let stem = memchr::memrchr(b'.', name).filter(|&i| i > 0).map_or(name, |i| &name[..i]);
    let mut best = distance(q, stem, max);
    // A query with an extension ("seach.rs") is compared with the whole name.
    if let Some(d) = distance(q, name, max) {
        best = Some(best.map_or(d, |b| b.min(d)));
    }
    let mut words = [&[][..]; 16];
    let mut nw = 0usize;
    for w in stem.split(|b| !b.is_ascii_alphanumeric() && *b < 0x80).filter(|w| !w.is_empty()) {
        if nw < words.len() {
            words[nw] = w;
            nw += 1;
        }
    }
    let mut joined = [0u8; 128];
    for i in 0..nw {
        if let Some(d) = distance(q, words[i], max) {
            best = Some(best.map_or(d, |b| b.min(d)));
        }
        if i + 1 < nw && words[i].len() + words[i + 1].len() <= joined.len() {
            let n1 = words[i].len();
            let n2 = words[i + 1].len();
            joined[..n1].copy_from_slice(words[i]);
            joined[n1..n1 + n2].copy_from_slice(words[i + 1]);
            if let Some(d) = distance(q, &joined[..n1 + n2], max) {
                best = Some(best.map_or(d, |b| b.min(d)));
            }
        }
    }
    best
}

/// Up to `k` distinct names below entry `within` close to `query`, closest first.
pub fn similar(m: &MappedIndex, within: u32, query: &str, k: usize) -> Vec<(String, usize)> {
    let q = fold::fold(query.trim());
    let max = allowed(q.len());
    if max == 0 {
        return Vec::new();
    }
    let v = m.view();
    let (first, last) = (within as usize + 1, v.end[within as usize] as usize);
    if first >= last {
        return Vec::new();
    }
    let step = (last - first).div_ceil(rayon::current_num_threads() * 4).max(4096);
    let mut found: Vec<(usize, u32)> = (first..last)
        .step_by(step)
        .collect::<Vec<_>>()
        .into_par_iter()
        .flat_map_iter(|a| {
            let q = &q;
            (a..(a + step).min(last)).filter_map(move |i| {
                let name = v.folded_name(i);
                if name.len() + max < q.len() {
                    return None;
                }
                closeness(q, name, max).filter(|&d| d > 0 || name != q.as_slice()).map(|d| (d, i as u32))
            })
        })
        .collect();
    found.sort_by_key(|&(d, i)| (d, v.folded_name(i as usize).len(), i));
    let mut out: Vec<(String, usize)> = Vec::new();
    for (d, i) in found {
        let name = String::from_utf8_lossy(v.name(i)).into_owned();
        if !out.iter().any(|(n, _)| *n == name) {
            out.push((name, d));
        }
        if out.len() == k {
            break;
        }
    }
    out
}

/// [`similar`] for names that aren't in an index (a live search's listing).
pub fn similar_names<'a>(names: impl Iterator<Item = &'a [u8]>, query: &str, k: usize) -> Vec<(String, usize)> {
    let q = fold::fold(query.trim());
    let max = allowed(q.len());
    if max == 0 {
        return Vec::new();
    }
    let mut found: Vec<(usize, usize, String)> = Vec::new();
    let mut folded = Vec::new();
    for name in names {
        folded.clear();
        fold::fold_into(name, &mut folded);
        if folded.len() + max < q.len() {
            continue;
        }
        if let Some(d) = closeness(&q, &folded, max).filter(|&d| d > 0 || folded != q) {
            found.push((d, name.len(), String::from_utf8_lossy(name).into_owned()));
        }
    }
    found.sort();
    found.dedup_by(|a, b| a.2 == b.2);
    found.into_iter().take(k).map(|(d, _, n)| (n, d)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances() {
        assert_eq!(distance(b"kitten", b"sitting", 3), Some(3));
        assert_eq!(distance(b"kitten", b"sitting", 2), None);
        assert_eq!(closeness(b"userservce", b"userservice.kt", 2), Some(1));
        assert_eq!(closeness(b"invoce", b"invoice-2023.pdf", 2), Some(1));
        assert_eq!(closeness(b"userservice", b"user_service.rs", 2), Some(0));
        assert_eq!(closeness(b"seach.rs", b"search.rs", 2), Some(1));
    }
}
