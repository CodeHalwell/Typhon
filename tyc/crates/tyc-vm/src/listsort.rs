//! A port of CPython 3.13's `list.sort()` (`Objects/listobject.c`): timsort
//! with powersort merge ordering, the 3.13 `count_run` that treats runs of
//! equal elements as part of a descending run, binary insertion for short
//! runs, and galloping merges.
//!
//! `list.sort()` and `sorted()` only ever ask "is `a < b`?". When that
//! answer is a consistent total order, any stable sort gives the same
//! result. When it is not — a NaN in a list of floats, or a user `__lt__`
//! that is inconsistent or has side effects — the result, and the sequence
//! of `__lt__` calls a program can observe, depend on exactly which
//! comparisons the algorithm makes. Rust's `sort_by` makes different ones,
//! so the VM used to disagree with CPython there (`sorted([nan, 3, 1])` is
//! `[1, nan, 3]` on CPython). Following CPython's comparisons one for one
//! removes that divergence.
//!
//! The comparison callback can fail (a user `__lt__` raising, or an
//! unorderable pair). On failure the slice is left as some permutation of
//! its input — the same permutation CPython leaves — and the error is
//! returned.

const MIN_GALLOP: usize = 7;

#[derive(Clone, Copy)]
struct Run {
    base: usize,
    len: usize,
    power: u32,
}

struct MergeState {
    min_gallop: usize,
    pending: Vec<Run>,
    listlen: usize,
}

/// How the minimum run length is chosen, which is the one point where
/// CPython's sort differs between versions.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Minrun {
    /// CPython 3.13 and 3.14: one `minrun` for the whole list.
    Fixed,
    /// CPython 3.15: a fresh `minrun` per run, spreading the list evenly
    /// over a power-of-two number of runs.
    Balanced,
}

/// Generates the minimum run lengths for a list of `listlen` elements.
struct MinrunGen {
    policy: Minrun,
    fixed: usize,
    listlen: usize,
    e: u32,
    mask: usize,
    current: usize,
}

impl MinrunGen {
    fn new(policy: Minrun, listlen: usize) -> Self {
        let mut e = 0;
        while listlen >> e >= MAX_MINRUN {
            e += 1;
        }
        MinrunGen {
            policy,
            fixed: compute_minrun(listlen),
            listlen,
            e,
            mask: (1usize << e) - 1,
            current: 0,
        }
    }

    fn next(&mut self) -> usize {
        match self.policy {
            Minrun::Fixed => self.fixed,
            Minrun::Balanced => {
                self.current += self.listlen;
                let result = self.current >> self.e;
                self.current &= self.mask;
                result
            }
        }
    }
}

const MAX_MINRUN: usize = 64;

/// Sort `a` in place, stably, using only `lt(x, y)` ("is x < y?").
pub fn timsort<T: Clone, E>(
    a: &mut [T],
    policy: Minrun,
    lt: &mut dyn FnMut(&T, &T) -> Result<bool, E>,
) -> Result<(), E> {
    let n = a.len();
    if n < 2 {
        return Ok(());
    }
    let mut ms = MergeState {
        min_gallop: MIN_GALLOP,
        pending: Vec::new(),
        listlen: n,
    };
    let mut minruns = MinrunGen::new(policy, n);
    let mut lo = 0;
    let mut nremaining = n;
    while nremaining > 0 {
        let minrun = minruns.next();
        let mut run = count_run(&mut a[lo..lo + nremaining], lt)?;
        if run < minrun {
            let force = nremaining.min(minrun);
            binarysort(&mut a[lo..lo + force], run, lt)?;
            run = force;
        }
        found_new_run(&mut ms, a, run, lt)?;
        ms.pending.push(Run {
            base: lo,
            len: run,
            power: 0,
        });
        lo += run;
        nremaining -= run;
    }
    while ms.pending.len() > 1 {
        let mut i = ms.pending.len() - 2;
        if i > 0 && ms.pending[i - 1].len < ms.pending[i + 1].len {
            i -= 1;
        }
        merge_at(&mut ms, a, i, lt)?;
    }
    Ok(())
}

fn compute_minrun(mut n: usize) -> usize {
    let mut r = 0;
    while n >= 64 {
        r |= n & 1;
        n >>= 1;
    }
    n + r
}

/// The length of the run at the start of `s`, made ascending in place.
fn count_run<T, E>(s: &mut [T], lt: &mut dyn FnMut(&T, &T) -> Result<bool, E>) -> Result<usize, E> {
    let nrem = s.len();
    let mut n = 1;
    // Try an ascending run first.
    while n < nrem {
        if lt(&s[n], &s[n - 1])? {
            break;
        }
        n += 1;
    }
    if n == nrem {
        return Ok(n);
    }
    // s[n] is strictly less than s[n-1].
    if n > 1 {
        if lt(&s[0], &s[n - 1])? {
            return Ok(n);
        }
        // s[0] == s[n-1]: the first n elements are all equal. Reverse them
        // and treat them as the start of a descending run.
        s[..n].reverse();
    }
    n += 1;
    // Find the descending run. `neq` counts the trailing elements equal to
    // their predecessor; each such group is reversed so the final reversal
    // keeps equal elements in their original order.
    let mut neq = 0;
    while n < nrem {
        if lt(&s[n], &s[n - 1])? {
            if neq > 0 {
                neq += 1;
                s[n - neq..n].reverse();
                neq = 0;
            }
        } else if lt(&s[n - 1], &s[n])? {
            break;
        } else {
            neq += 1;
        }
        n += 1;
    }
    if neq > 0 {
        neq += 1;
        s[n - neq..n].reverse();
    }
    s[..n].reverse();
    // The reversed run may continue with a naturally ascending suffix.
    while n < nrem {
        if lt(&s[n], &s[n - 1])? {
            break;
        }
        n += 1;
    }
    Ok(n)
}

/// Stable binary insertion sort of `s`, whose first `ok` elements are
/// already sorted.
fn binarysort<T, E>(
    s: &mut [T],
    ok: usize,
    lt: &mut dyn FnMut(&T, &T) -> Result<bool, E>,
) -> Result<(), E> {
    let mut ok = ok.max(1);
    while ok < s.len() {
        let (mut l, mut r) = (0, ok);
        loop {
            let m = (l + r) >> 1;
            if lt(&s[ok], &s[m])? {
                r = m;
            } else {
                l = m + 1;
            }
            if l >= r {
                break;
            }
        }
        s[l..=ok].rotate_right(1);
        ok += 1;
    }
    Ok(())
}

/// Powersort's "power" of the boundary between the run at `s1` (length
/// `n1`) and the one after it (length `n2`) in a list of length `n`.
fn powerloop(s1: usize, n1: usize, n2: usize, n: usize) -> u32 {
    let mut result = 0;
    let mut a = 2 * s1 + n1;
    let mut b = a + n1 + n2;
    loop {
        result += 1;
        if a >= n {
            a -= n;
            b -= n;
        } else if b >= n {
            break;
        }
        a <<= 1;
        b <<= 1;
    }
    result
}

fn found_new_run<T: Clone, E>(
    ms: &mut MergeState,
    a: &mut [T],
    n2: usize,
    lt: &mut dyn FnMut(&T, &T) -> Result<bool, E>,
) -> Result<(), E> {
    if let Some(last) = ms.pending.last() {
        let power = powerloop(last.base, last.len, n2, ms.listlen);
        while ms.pending.len() > 1 && ms.pending[ms.pending.len() - 2].power > power {
            let i = ms.pending.len() - 2;
            merge_at(ms, a, i, lt)?;
        }
        let top = ms.pending.len() - 1;
        ms.pending[top].power = power;
    }
    Ok(())
}

fn merge_at<T: Clone, E>(
    ms: &mut MergeState,
    a: &mut [T],
    i: usize,
    lt: &mut dyn FnMut(&T, &T) -> Result<bool, E>,
) -> Result<(), E> {
    let Run {
        base: mut base_a,
        len: mut na,
        ..
    } = ms.pending[i];
    let Run {
        base: base_b,
        len: nb,
        ..
    } = ms.pending[i + 1];
    ms.pending[i].len = na + nb;
    if i + 3 == ms.pending.len() {
        ms.pending[i + 1] = ms.pending[i + 2];
    }
    ms.pending.pop();

    // Where does b start in a? Elements of a before that are in place.
    let k = gallop_right(&a[base_b], &a[base_a..base_a + na], 0, lt)?;
    base_a += k;
    na -= k;
    if na == 0 {
        return Ok(());
    }
    // Where does a end in b? Elements of b after that are in place.
    let nb = gallop_left(&a[base_a + na - 1], &a[base_b..base_b + nb], nb - 1, lt)?;
    if nb == 0 {
        return Ok(());
    }
    if na <= nb {
        merge_lo(ms, a, base_a, na, base_b, nb, lt)
    } else {
        merge_hi(ms, a, base_a, na, base_b, nb, lt)
    }
}

/// The leftmost index in sorted `a` at which `key` can be inserted
/// (`a[k-1] < key <= a[k]`), searching outward from `hint`.
fn gallop_left<T, E>(
    key: &T,
    a: &[T],
    hint: usize,
    lt: &mut dyn FnMut(&T, &T) -> Result<bool, E>,
) -> Result<usize, E> {
    let n = a.len() as isize;
    let hint = hint as isize;
    let mut lastofs: isize = 0;
    let mut ofs: isize = 1;
    if lt(&a[hint as usize], key)? {
        // a[hint] < key: gallop right.
        let maxofs = n - hint;
        while ofs < maxofs {
            if lt(&a[(hint + ofs) as usize], key)? {
                lastofs = ofs;
                ofs = (ofs << 1) + 1;
            } else {
                break;
            }
        }
        ofs = ofs.min(maxofs);
        lastofs += hint;
        ofs += hint;
    } else {
        // key <= a[hint]: gallop left.
        let maxofs = hint + 1;
        while ofs < maxofs {
            if lt(&a[(hint - ofs) as usize], key)? {
                break;
            }
            lastofs = ofs;
            ofs = (ofs << 1) + 1;
        }
        ofs = ofs.min(maxofs);
        let k = lastofs;
        lastofs = hint - ofs;
        ofs = hint - k;
    }
    lastofs += 1;
    while lastofs < ofs {
        let m = lastofs + ((ofs - lastofs) >> 1);
        if lt(&a[m as usize], key)? {
            lastofs = m + 1;
        } else {
            ofs = m;
        }
    }
    Ok(ofs as usize)
}

/// The rightmost index in sorted `a` at which `key` can be inserted
/// (`a[k-1] <= key < a[k]`), searching outward from `hint`.
fn gallop_right<T, E>(
    key: &T,
    a: &[T],
    hint: usize,
    lt: &mut dyn FnMut(&T, &T) -> Result<bool, E>,
) -> Result<usize, E> {
    let n = a.len() as isize;
    let hint = hint as isize;
    let mut lastofs: isize = 0;
    let mut ofs: isize = 1;
    if lt(key, &a[hint as usize])? {
        // key < a[hint]: gallop left.
        let maxofs = hint + 1;
        while ofs < maxofs {
            if lt(key, &a[(hint - ofs) as usize])? {
                lastofs = ofs;
                ofs = (ofs << 1) + 1;
            } else {
                break;
            }
        }
        ofs = ofs.min(maxofs);
        let k = lastofs;
        lastofs = hint - ofs;
        ofs = hint - k;
    } else {
        // a[hint] <= key: gallop right.
        let maxofs = n - hint;
        while ofs < maxofs {
            if lt(key, &a[(hint + ofs) as usize])? {
                break;
            }
            lastofs = ofs;
            ofs = (ofs << 1) + 1;
        }
        ofs = ofs.min(maxofs);
        lastofs += hint;
        ofs += hint;
    }
    lastofs += 1;
    while lastofs < ofs {
        let m = lastofs + ((ofs - lastofs) >> 1);
        if lt(key, &a[m as usize])? {
            ofs = m;
        } else {
            lastofs = m + 1;
        }
    }
    Ok(ofs as usize)
}

enum Exit {
    Succeed,
    CopyRest,
}

/// Cursor state of `merge_lo`, kept outside the loop so the clean-up after
/// an error can see where the merge stopped.
struct LoState {
    dest: usize,
    pa: usize,
    pb: usize,
    na: usize,
    nb: usize,
}

/// Merge the adjacent runs `a[base_a..base_a+na]` and `a[base_b..base_b+nb]`
/// (`na <= nb`), copying the first run to a temporary.
fn merge_lo<T: Clone, E>(
    ms: &mut MergeState,
    a: &mut [T],
    base_a: usize,
    na: usize,
    base_b: usize,
    nb: usize,
    lt: &mut dyn FnMut(&T, &T) -> Result<bool, E>,
) -> Result<(), E> {
    let tmp: Vec<T> = a[base_a..base_a + na].to_vec();
    let mut st = LoState {
        dest: base_a,
        pa: 0,
        pb: base_b,
        na,
        nb,
    };
    let outcome = merge_lo_core(ms, a, &tmp, &mut st, lt);
    match outcome {
        Ok(Exit::CopyRest) => {
            // The last element of the first run belongs at the end.
            for k in 0..st.nb {
                a[st.dest + k] = a[st.pb + k].clone();
            }
            a[st.dest + st.nb] = tmp[st.pa].clone();
            Ok(())
        }
        other => {
            for k in 0..st.na {
                a[st.dest + k] = tmp[st.pa + k].clone();
            }
            other.map(|_| ())
        }
    }
}

fn merge_lo_core<T: Clone, E>(
    ms: &mut MergeState,
    a: &mut [T],
    tmp: &[T],
    st: &mut LoState,
    lt: &mut dyn FnMut(&T, &T) -> Result<bool, E>,
) -> Result<Exit, E> {
    a[st.dest] = a[st.pb].clone();
    st.dest += 1;
    st.pb += 1;
    st.nb -= 1;
    if st.nb == 0 {
        return Ok(Exit::Succeed);
    }
    if st.na == 1 {
        return Ok(Exit::CopyRest);
    }
    let mut min_gallop = ms.min_gallop;
    loop {
        let mut acount = 0;
        let mut bcount = 0;
        // One element at a time until one run starts winning consistently.
        loop {
            if lt(&a[st.pb], &tmp[st.pa])? {
                a[st.dest] = a[st.pb].clone();
                st.dest += 1;
                st.pb += 1;
                bcount += 1;
                acount = 0;
                st.nb -= 1;
                if st.nb == 0 {
                    return Ok(Exit::Succeed);
                }
                if bcount >= min_gallop {
                    break;
                }
            } else {
                a[st.dest] = tmp[st.pa].clone();
                st.dest += 1;
                st.pa += 1;
                acount += 1;
                bcount = 0;
                st.na -= 1;
                if st.na == 1 {
                    return Ok(Exit::CopyRest);
                }
                if acount >= min_gallop {
                    break;
                }
            }
        }
        // Gallop until neither run is winning consistently.
        min_gallop += 1;
        loop {
            min_gallop -= usize::from(min_gallop > 1);
            ms.min_gallop = min_gallop;
            let k = gallop_right(&a[st.pb], &tmp[st.pa..st.pa + st.na], 0, lt)?;
            acount = k;
            if k > 0 {
                for j in 0..k {
                    a[st.dest + j] = tmp[st.pa + j].clone();
                }
                st.dest += k;
                st.pa += k;
                st.na -= k;
                if st.na == 1 {
                    return Ok(Exit::CopyRest);
                }
                // Impossible with a consistent comparison, but possible here.
                if st.na == 0 {
                    return Ok(Exit::Succeed);
                }
            }
            a[st.dest] = a[st.pb].clone();
            st.dest += 1;
            st.pb += 1;
            st.nb -= 1;
            if st.nb == 0 {
                return Ok(Exit::Succeed);
            }

            let k = gallop_left(&tmp[st.pa], &a[st.pb..st.pb + st.nb], 0, lt)?;
            bcount = k;
            if k > 0 {
                for j in 0..k {
                    a[st.dest + j] = a[st.pb + j].clone();
                }
                st.dest += k;
                st.pb += k;
                st.nb -= k;
                if st.nb == 0 {
                    return Ok(Exit::Succeed);
                }
            }
            a[st.dest] = tmp[st.pa].clone();
            st.dest += 1;
            st.pa += 1;
            st.na -= 1;
            if st.na == 1 {
                return Ok(Exit::CopyRest);
            }
            if acount < MIN_GALLOP && bcount < MIN_GALLOP {
                break;
            }
        }
        // Penalise leaving galloping mode.
        min_gallop += 1;
        ms.min_gallop = min_gallop;
    }
}

/// Cursor state of `merge_hi`. Indices move downwards and can pass below
/// zero, so they are signed.
struct HiState {
    dest: isize,
    pa: isize,
    pb: isize,
    na: usize,
    nb: usize,
}

/// Merge the adjacent runs `a[base_a..base_a+na]` and `a[base_b..base_b+nb]`
/// (`na > nb`) from the right, copying the second run to a temporary.
fn merge_hi<T: Clone, E>(
    ms: &mut MergeState,
    a: &mut [T],
    base_a: usize,
    na: usize,
    base_b: usize,
    nb: usize,
    lt: &mut dyn FnMut(&T, &T) -> Result<bool, E>,
) -> Result<(), E> {
    let tmp: Vec<T> = a[base_b..base_b + nb].to_vec();
    let mut st = HiState {
        dest: (base_b + nb - 1) as isize,
        pa: (base_a + na - 1) as isize,
        pb: nb as isize - 1,
        na,
        nb,
    };
    let outcome = merge_hi_core(ms, a, base_a, &tmp, &mut st, lt);
    match outcome {
        Ok(Exit::CopyRest) => {
            // The first element of the second run belongs at the front.
            let na = st.na as isize;
            for k in (1..=na).rev() {
                a[(st.dest - na + k) as usize] = a[(st.pa - na + k) as usize].clone();
            }
            st.dest -= na;
            a[st.dest as usize] = tmp[st.pb as usize].clone();
            Ok(())
        }
        other => {
            let nb = st.nb as isize;
            for k in 0..nb {
                a[(st.dest - (nb - 1) + k) as usize] = tmp[k as usize].clone();
            }
            other.map(|_| ())
        }
    }
}

fn merge_hi_core<T: Clone, E>(
    ms: &mut MergeState,
    a: &mut [T],
    base_a: usize,
    tmp: &[T],
    st: &mut HiState,
    lt: &mut dyn FnMut(&T, &T) -> Result<bool, E>,
) -> Result<Exit, E> {
    a[st.dest as usize] = a[st.pa as usize].clone();
    st.dest -= 1;
    st.pa -= 1;
    st.na -= 1;
    if st.na == 0 {
        return Ok(Exit::Succeed);
    }
    if st.nb == 1 {
        return Ok(Exit::CopyRest);
    }
    let mut min_gallop = ms.min_gallop;
    loop {
        let mut acount = 0;
        let mut bcount = 0;
        loop {
            if lt(&tmp[st.pb as usize], &a[st.pa as usize])? {
                a[st.dest as usize] = a[st.pa as usize].clone();
                st.dest -= 1;
                st.pa -= 1;
                acount += 1;
                bcount = 0;
                st.na -= 1;
                if st.na == 0 {
                    return Ok(Exit::Succeed);
                }
                if acount >= min_gallop {
                    break;
                }
            } else {
                a[st.dest as usize] = tmp[st.pb as usize].clone();
                st.dest -= 1;
                st.pb -= 1;
                bcount += 1;
                acount = 0;
                st.nb -= 1;
                if st.nb == 1 {
                    return Ok(Exit::CopyRest);
                }
                if bcount >= min_gallop {
                    break;
                }
            }
        }
        min_gallop += 1;
        loop {
            min_gallop -= usize::from(min_gallop > 1);
            ms.min_gallop = min_gallop;
            let k = gallop_right(
                &tmp[st.pb as usize],
                &a[base_a..base_a + st.na],
                st.na - 1,
                lt,
            )?;
            let k = st.na - k;
            acount = k;
            if k > 0 {
                let ki = k as isize;
                st.dest -= ki;
                st.pa -= ki;
                for j in (1..=ki).rev() {
                    a[(st.dest + j) as usize] = a[(st.pa + j) as usize].clone();
                }
                st.na -= k;
                if st.na == 0 {
                    return Ok(Exit::Succeed);
                }
            }
            a[st.dest as usize] = tmp[st.pb as usize].clone();
            st.dest -= 1;
            st.pb -= 1;
            st.nb -= 1;
            if st.nb == 1 {
                return Ok(Exit::CopyRest);
            }

            let k = gallop_left(&a[st.pa as usize], &tmp[..st.nb], st.nb - 1, lt)?;
            let k = st.nb - k;
            bcount = k;
            if k > 0 {
                let ki = k as isize;
                st.dest -= ki;
                st.pb -= ki;
                for j in 1..=ki {
                    a[(st.dest + j) as usize] = tmp[(st.pb + j) as usize].clone();
                }
                st.nb -= k;
                if st.nb == 1 {
                    return Ok(Exit::CopyRest);
                }
                // Impossible with a consistent comparison, but possible here.
                if st.nb == 0 {
                    return Ok(Exit::Succeed);
                }
            }
            a[st.dest as usize] = a[st.pa as usize].clone();
            st.dest -= 1;
            st.pa -= 1;
            st.na -= 1;
            if st.na == 0 {
                return Ok(Exit::Succeed);
            }
            if acount < MIN_GALLOP && bcount < MIN_GALLOP {
                break;
            }
        }
        min_gallop += 1;
        ms.min_gallop = min_gallop;
    }
}

#[cfg(test)]
mod tests {
    use super::timsort;

    fn sort_f64(v: &[f64]) -> Vec<f64> {
        let mut v = v.to_vec();
        timsort(&mut v, super::Minrun::Fixed, &mut |a: &f64, b: &f64| {
            Ok::<bool, ()>(a < b)
        })
        .unwrap();
        v
    }

    fn fmt(v: &[f64]) -> String {
        v.iter()
            .map(|x| {
                if x.is_nan() {
                    "nan".into()
                } else {
                    x.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    #[test]
    fn matches_cpython_on_nan() {
        // Expected values recorded from CPython 3.13.
        let nan = f64::NAN;
        assert_eq!(fmt(&sort_f64(&[3.0, nan, 1.0])), "3,nan,1");
        assert_eq!(fmt(&sort_f64(&[nan, 3.0, 1.0])), "1,nan,3");
        assert_eq!(fmt(&sort_f64(&[2.0, 1.0, nan, 0.0, -1.0])), "-1,1,nan,0,2");
    }

    #[test]
    fn sorts_and_is_stable() {
        // A pseudo-random sequence long enough to exercise merges and
        // galloping, keyed so that stability is observable.
        let mut x: u64 = 12345;
        let mut v: Vec<(u32, usize)> = (0..5000)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                ((x % 97) as u32, i)
            })
            .collect();
        let mut expected = v.clone();
        expected.sort_by_key(|p| p.0);
        timsort(
            &mut v,
            super::Minrun::Fixed,
            &mut |a: &(u32, usize), b: &(u32, usize)| Ok::<bool, ()>(a.0 < b.0),
        )
        .unwrap();
        assert_eq!(v, expected);
    }

    #[test]
    fn error_leaves_a_permutation() {
        let mut v: Vec<i32> = (0..200).rev().collect();
        let mut calls = 0;
        let r = timsort(&mut v, super::Minrun::Fixed, &mut |a: &i32, b: &i32| {
            calls += 1;
            if calls == 150 {
                Err("boom")
            } else {
                Ok(a < b)
            }
        });
        assert_eq!(r, Err("boom"));
        let mut sorted = v.clone();
        sorted.sort();
        assert_eq!(sorted, (0..200).collect::<Vec<_>>());
    }
}
