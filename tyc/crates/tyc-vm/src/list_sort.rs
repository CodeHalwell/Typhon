//! Stable sorting of VM indices using the CPython 3.13 comparison schedule.
//!
//! Adapted from CPython 3.13.5 Objects/listobject.c under the PSF License.
//! This Rust version sorts handles, propagates VM errors, and uses a
//! common merge routine for the forward and backward traversals.

use crate::error::Unwind;

const MIN_GALLOP: usize = 7;

struct Run {
    start: usize,
    len: usize,
    power: u32,
}

pub(crate) fn python_sort(
    order: &mut [usize],
    lt: &mut impl FnMut(usize, usize) -> Result<bool, Unwind>,
) -> Result<(), Unwind> {
    let len = order.len();
    if len < 2 {
        return Ok(());
    }
    // Keep enough elements in short runs for merges to work on nearly
    // balanced intervals, rounding up if we shift any set bits off.
    let (mut min_run, mut round_up) = (len, 0);
    while min_run >= 64 {
        round_up |= min_run & 1;
        min_run >>= 1;
    }
    min_run += round_up;

    let mut pending: Vec<Run> = Vec::new();
    let mut min_gallop = MIN_GALLOP;
    let mut spare = Vec::new();
    let mut start = 0;
    while start < len {
        let tail = &mut order[start..];
        let natural = count_run(tail, lt)?;
        let width = natural.max(min_run.min(tail.len()));
        for index in natural..width {
            let pivot = tail[index];
            let (mut lo, mut hi) = (0, index);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if lt(pivot, tail[mid])? {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }
            tail[lo..=index].rotate_right(1);
        }
        // Powersort orders pending merges by the first binary digit that
        // distinguishes the adjacent run midpoints.
        if let Some(prev) = pending.last() {
            let power = run_power(prev.start, prev.len, width, len);
            while pending.len() > 1 && pending[pending.len() - 2].power > power {
                let merge_index = pending.len() - 2;
                merge_at(
                    order,
                    &mut pending,
                    merge_index,
                    &mut spare,
                    &mut min_gallop,
                    lt,
                )?;
            }
            pending.last_mut().unwrap().power = power;
        }
        pending.push(Run {
            start,
            len: width,
            power: 0,
        });
        start += width;
    }
    while pending.len() > 1 {
        let mut i = pending.len() - 2;
        if i > 0 && pending[i - 1].len < pending[i + 1].len {
            i -= 1;
        }
        merge_at(order, &mut pending, i, &mut spare, &mut min_gallop, lt)?;
    }
    Ok(())
}

fn count_run(
    order: &mut [usize],
    lt: &mut impl FnMut(usize, usize) -> Result<bool, Unwind>,
) -> Result<usize, Unwind> {
    let mut n = 1;
    while n < order.len() && !lt(order[n], order[n - 1])? {
        n += 1;
    }
    if n == order.len() {
        return Ok(n);
    }
    if n > 1 && lt(order[0], order[n - 1])? {
        return Ok(n);
    }
    // Reverse equal subruns before reversing the descending run to
    // preserve the input order of ties.
    order[..n].reverse();
    let mut equal_start = n;
    n += 1;
    while n < order.len() {
        if lt(order[n], order[n - 1])? {
            order[equal_start..n].reverse();
            equal_start = n;
        } else if lt(order[n - 1], order[n])? {
            break;
        }
        n += 1;
    }
    order[equal_start..n].reverse();
    order[..n].reverse();
    while n < order.len() && !lt(order[n], order[n - 1])? {
        n += 1;
    }
    Ok(n)
}

fn run_power(start: usize, first: usize, second: usize, len: usize) -> u32 {
    // Reduce before doubling so each intermediate stays below 2*len.
    // A slice of usize indices cannot be longer than isize::MAX bytes.
    let (mut a, mut b) = (2 * start + first, 2 * (start + first) + second);
    let mut power = 1;
    while (a >= len) == (b >= len) {
        if a >= len {
            a -= len;
            b -= len;
        }
        (a, b) = (a * 2, b * 2);
        power += 1;
    }
    power
}

/// Exponential search outwards from a known position, then binary search
/// inside the bracket. "Before" chooses whether ties go before the key.
fn gallop(
    len: usize,
    hint: usize,
    mirrored: bool,
    mut before: impl FnMut(usize) -> Result<bool, Unwind>,
) -> Result<usize, Unwind> {
    let (mut last, mut offset) = (0, 1);
    let (mut lo, mut hi) = if before(hint)? {
        let limit = len - hint;
        while offset < limit && before(hint + offset)? {
            last = offset;
            offset = 2 * offset + 1;
        }
        (hint + last + 1, hint + offset.min(limit))
    } else {
        let limit = hint + 1;
        while offset < limit && !before(hint - offset)? {
            last = offset;
            offset = 2 * offset + 1;
        }
        (limit - offset.min(limit), hint - last)
    };
    while lo < hi {
        // A backward merge views the runs in reverse, including the
        // midpoint chosen when the bracket has an even length.
        let mid = lo + (hi - lo - usize::from(mirrored)) / 2;
        if before(mid)? {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

fn merge_at(
    order: &mut [usize],
    pending: &mut Vec<Run>,
    index: usize,
    spare: &mut Vec<usize>,
    min_gallop: &mut usize,
    lt: &mut impl FnMut(usize, usize) -> Result<bool, Unwind>,
) -> Result<(), Unwind> {
    let right = pending.remove(index + 1);
    let left = &mut pending[index];
    let split = left.len;
    left.len += right.len;
    let order = &mut order[left.start..left.start + left.len];

    // Omit the two ranges already in their final positions. The
    // comparison order here matters for non-total orderings such as NaNs.
    let start = gallop(split, 0, false, |i| Ok(!lt(order[split], order[i])?))?;
    if start == split {
        return Ok(());
    }
    let end = gallop(right.len, right.len - 1, false, |i| {
        lt(order[split + i], order[split - 1])
    })?;
    if end == 0 {
        return Ok(());
    }
    let order = &mut order[start..split + end];
    let left_len = split - start;
    if left_len <= end {
        merge_forward(order, left_len, spare, min_gallop, false, lt)
    } else {
        // The backward merge is the same algorithm on reversed runs
        // and reversed comparisons. The shorter run still goes in spare.
        order.reverse();
        let result = merge_forward(order, end, spare, min_gallop, true, &mut |a, b| lt(b, a));
        order.reverse();
        result
    }
}

fn merge_forward(
    order: &mut [usize],
    split: usize,
    spare: &mut Vec<usize>,
    min_gallop: &mut usize,
    mirrored: bool,
    lt: &mut impl FnMut(usize, usize) -> Result<bool, Unwind>,
) -> Result<(), Unwind> {
    spare.clear();
    if spare.capacity() < split {
        crate::limits::try_reserve_items(spare, split)?;
    }
    spare.extend_from_slice(&order[..split]);
    // The first right item is known to precede the first left item.
    order[0] = order[split];
    let (mut dest, mut a, mut b) = (1, 0, split + 1);
    let end = order.len();
    let mut threshold = *min_gallop;
    'merge: while a + 1 < split && b < end {
        let (mut left_wins, mut right_wins) = (0, 0);
        loop {
            // The unmerged left run fills exactly the gap between the
            // destination and the next right item. Restore it on every
            // comparison error so list.sort can expose the partial result
            // without losing or duplicating any elements.
            if lt(order[b], spare[a])
                .inspect_err(|_| order[dest..b].copy_from_slice(&spare[a..]))?
            {
                order[dest] = order[b];
                b += 1;
                right_wins += 1;
                left_wins = 0;
            } else {
                order[dest] = spare[a];
                a += 1;
                left_wins += 1;
                right_wins = 0;
            }
            dest += 1;
            if a + 1 == split || b == end {
                break 'merge;
            }
            if left_wins >= threshold || right_wins >= threshold {
                break;
            }
        }

        threshold += 1;
        loop {
            threshold = threshold.saturating_sub(1).max(1);
            *min_gallop = threshold;
            let mut keep_galloping = false;
            // CPython gallops the original left run first in both
            // directions. That run is the second one in the reversed view.
            for take_left in [!mirrored, mirrored] {
                if take_left {
                    let count =
                        gallop(split - a, 0, mirrored, |i| Ok(!lt(order[b], spare[a + i])?))
                            .inspect_err(|_| order[dest..b].copy_from_slice(&spare[a..]))?;
                    order[dest..dest + count].copy_from_slice(&spare[a..a + count]);
                    a += count;
                    dest += count;
                    if a + 1 >= split {
                        break 'merge;
                    }
                    order[dest] = order[b];
                    b += 1;
                    dest += 1;
                    if b == end {
                        break 'merge;
                    }
                    keep_galloping |= count >= MIN_GALLOP;
                } else {
                    let count = gallop(end - b, 0, mirrored, |i| lt(order[b + i], spare[a]))
                        .inspect_err(|_| order[dest..b].copy_from_slice(&spare[a..]))?;
                    order.copy_within(b..b + count, dest);
                    b += count;
                    dest += count;
                    if b == end {
                        break 'merge;
                    }
                    order[dest] = spare[a];
                    a += 1;
                    dest += 1;
                    if a + 1 == split {
                        break 'merge;
                    }
                    keep_galloping |= count >= MIN_GALLOP;
                }
            }
            if !keep_galloping {
                threshold += 1;
                *min_gallop = threshold;
                break;
            }
        }
    }
    if b == end {
        order[dest..].copy_from_slice(&spare[a..]);
    } else if a + 1 == split {
        order.copy_within(b.., dest);
        order[end - 1] = spare[a];
    }
    // If the left run is exhausted, the rest of the right run is already
    // in place. This can happen in gallop mode with inconsistent ordering.
    Ok(())
}
