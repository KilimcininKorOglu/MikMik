//! `Array.prototype.sort(comparator)` as the reference's engine runs it:
//! JavaScriptCore's stable Powersort (`StableSort.h` `arrayStableSort`,
//! Galloping strategy), which Bun 1.4.6 embeds in 2.1.346. The comparator is
//! reduced to `result < 0` (`coerceComparatorResultToBoolean`), so a
//! comparator that is not a total order (a `NaN` difference) still yields the
//! reference's exact order here, and never a panic, as `slice::sort_by` can
//! give for such a comparator.

const MIN_GALLOP: usize = 7;
const EXTEND_RUN_CUTOFF: usize = 8;
const FORCE_RUN_LENGTH: usize = 64;

/// Reorders `items` as `items.sort((a, b) => …)` would, where `less(a, b)`
/// is the comparator's `(items[a], items[b]) < 0` over positions in the
/// unsorted `items`.
pub(crate) fn sort<T>(items: &mut Vec<T>, less: impl FnMut(usize, usize) -> bool) {
    if items.len() < 2 {
        return;
    }
    let order = order(items.len(), less);
    let mut slots: Vec<Option<T>> = items.drain(..).map(Some).collect();
    items.extend(order.into_iter().filter_map(|index| slots[index].take()));
}

/// The sorted permutation of `0..len`.
fn order(len: usize, mut less: impl FnMut(usize, usize) -> bool) -> Vec<usize> {
    let mut src: Vec<usize> = (0..len).collect();
    if len < EXTEND_RUN_CUTOFF {
        insertion_sort(&mut src, 0, &mut less);
        return src;
    }
    let mut work = src.clone();
    let mut min_gallop = MIN_GALLOP;
    let mut stack: Vec<((usize, usize), u32)> = Vec::new();
    let mut run1 = (0, next_run(&mut src, 0, &mut less));
    while run1.1 + 1 < len {
        let begin = run1.1 + 1;
        let run2 = (begin, next_run(&mut src, begin, &mut less));
        let p = power(run1.0, run2.0, run2.1, len);
        while stack.last().is_some_and(|(_, top)| *top > p) {
            let ((begin, end), _) = stack.pop().expect("checked non-empty");
            merge_runs(&mut work, &src, begin, end + 1, run1.0, run1.1 + 1, &mut less, &mut min_gallop);
            src[begin..=run1.1].copy_from_slice(&work[begin..=run1.1]);
            run1.0 = begin;
        }
        stack.push((run1, p));
        run1 = run2;
    }
    while let Some(((begin, end), _)) = stack.pop() {
        merge_runs(&mut work, &src, begin, end + 1, run1.0, run1.1 + 1, &mut less, &mut min_gallop);
        src[begin..=run1.1].copy_from_slice(&work[begin..=run1.1]);
        run1.0 = begin;
    }
    src
}

/// A run starting at `begin`, forced to 64 elements by insertion when
/// shorter than 8, then extended while ascending. Returns its last index.
fn next_run(src: &mut [usize], begin: usize, less: &mut impl FnMut(usize, usize) -> bool) -> usize {
    let len = src.len();
    let mut end = extend_and_normalize_run(src, begin, less);
    if end - begin < EXTEND_RUN_CUTOFF {
        let size = FORCE_RUN_LENGTH.min(len - begin);
        insertion_sort(&mut src[begin..begin + size], end - begin, less);
        end = begin + size - 1;
    }
    while end + 1 < len && !less(src[end + 1], src[end]) {
        end += 1;
    }
    end
}

fn insertion_sort(span: &mut [usize], sorted_header: usize, less: &mut impl FnMut(usize, usize) -> bool) {
    for i in sorted_header + 1..span.len() {
        let value = span[i];
        let (mut left, mut right) = (0, i);
        while left < right {
            let middle = left + (right - left) / 2;
            if less(value, span[middle]) {
                right = middle;
            } else {
                left = middle + 1;
            }
        }
        span.copy_within(left..i, left + 1);
        span[left] = value;
    }
}

fn extend_and_normalize_run(span: &mut [usize], begin: usize, less: &mut impl FnMut(usize, usize) -> bool) -> usize {
    let len = span.len();
    let mut end = begin;
    if end + 1 >= len {
        return end;
    }
    if less(span[end + 1], span[end]) {
        end += 1;
        while end + 1 < len && less(span[end + 1], span[end]) {
            end += 1;
        }
        span[begin..=end].reverse();
    } else {
        end += 1;
        while end + 1 < len && !less(span[end + 1], span[end]) {
            end += 1;
        }
    }
    end
}

fn next_offset(offset: usize, max: usize) -> usize {
    ((offset << 1) + 1).min(max)
}

/// Leftmost insertion point of `key` in `base`, searched from `hint`.
fn gallop_left(key: usize, base: &[usize], hint: usize, less: &mut impl FnMut(usize, usize) -> bool) -> usize {
    let len = base.len();
    let (mut last, mut offset) = (0, 1);
    if less(base[hint], key) {
        let max = len - hint;
        while offset < max && less(base[hint + offset], key) {
            last = offset;
            offset = next_offset(offset, max);
        }
        last += hint;
        offset += hint;
    } else {
        let max = hint + 1;
        while offset < max && !less(base[hint - offset], key) {
            last = offset;
            offset = next_offset(offset, max);
        }
        (last, offset) = (hint.wrapping_sub(offset), hint - last);
    }
    // `last` may sit one before the base (`hint - offset` wrapping to -1);
    // the search interval is (last, offset].
    let mut last = last.wrapping_add(1);
    while last < offset {
        let middle = last + ((offset - last) >> 1);
        if less(base[middle], key) {
            last = middle + 1;
        } else {
            offset = middle;
        }
    }
    offset
}

/// Rightmost insertion point of `key` in `base`, searched from `hint`.
fn gallop_right(key: usize, base: &[usize], hint: usize, less: &mut impl FnMut(usize, usize) -> bool) -> usize {
    let len = base.len();
    let (mut last, mut offset) = (0, 1);
    if less(key, base[hint]) {
        let max = hint + 1;
        while offset < max && less(key, base[hint - offset]) {
            last = offset;
            offset = next_offset(offset, max);
        }
        (last, offset) = (hint.wrapping_sub(offset), hint - last);
    } else {
        let max = len - hint;
        while offset < max && !less(key, base[hint + offset]) {
            last = offset;
            offset = next_offset(offset, max);
        }
        last += hint;
        offset += hint;
    }
    let mut last = last.wrapping_add(1);
    while last < offset {
        let middle = last + ((offset - last) >> 1);
        if less(key, base[middle]) {
            offset = middle;
        } else {
            last = middle + 1;
        }
    }
    offset
}

#[allow(clippy::too_many_arguments)]
fn merge_runs(
    dst: &mut [usize], src: &[usize], start1: usize, end1: usize, start2: usize, end2: usize,
    less: &mut impl FnMut(usize, usize) -> bool, min_gallop: &mut usize,
) {
    let (mut left_len, mut right_len) = (end1 - start1, end2 - start2);
    if left_len == 0 || right_len == 0 {
        dst[start1..end2].copy_from_slice(&src[start1..end2]);
        return;
    }
    // Leading left elements no greater than the right run's first stay put.
    let skip_left = gallop_right(src[start2], &src[start1..end1], 0, less);
    dst[start1..start1 + skip_left].copy_from_slice(&src[start1..start1 + skip_left]);
    let mut left = start1 + skip_left;
    left_len -= skip_left;
    if left_len == 0 {
        dst[start2..end2].copy_from_slice(&src[start2..end2]);
        return;
    }
    // Trailing right elements no less than the left run's last stay put.
    let skip_right = right_len - gallop_left(src[end1 - 1], &src[start2..end2], right_len - 1, less);
    dst[end2 - skip_right..end2].copy_from_slice(&src[end2 - skip_right..end2]);
    let right_end = end2 - skip_right;
    right_len -= skip_right;
    if right_len == 0 {
        dst[left..left + left_len].copy_from_slice(&src[left..left + left_len]);
        return;
    }
    let left_end = end1;
    let mut right = start2;
    let mut out = left;
    'merge: loop {
        let (mut left_wins, mut right_wins) = (0, 0);
        while left_wins < *min_gallop && right_wins < *min_gallop {
            if right >= right_end || left >= left_end {
                break 'merge;
            }
            if less(src[right], src[left]) {
                dst[out] = src[right];
                right += 1;
                right_wins += 1;
                left_wins = 0;
            } else {
                dst[out] = src[left];
                left += 1;
                left_wins += 1;
                right_wins = 0;
            }
            out += 1;
        }
        *min_gallop += 1;
        loop {
            if *min_gallop > 1 {
                *min_gallop -= 1;
            }
            if left >= left_end || right >= right_end {
                break 'merge;
            }
            let count = gallop_right(src[right], &src[left..left_end], 0, less);
            left_wins = count;
            dst[out..out + count].copy_from_slice(&src[left..left + count]);
            out += count;
            left += count;
            dst[out] = src[right];
            out += 1;
            right += 1;
            if left >= left_end || right >= right_end {
                break 'merge;
            }
            let count = gallop_left(src[left], &src[right..right_end], 0, less);
            right_wins = count;
            dst[out..out + count].copy_from_slice(&src[right..right + count]);
            out += count;
            right += count;
            dst[out] = src[left];
            out += 1;
            left += 1;
            if left >= left_end || right >= right_end {
                break 'merge;
            }
            if left_wins < MIN_GALLOP && right_wins < MIN_GALLOP {
                break;
            }
        }
        *min_gallop += 1;
    }
    let rest = left_end - left;
    dst[out..out + rest].copy_from_slice(&src[left..left_end]);
    out += rest;
    dst[out..out + (right_end - right)].copy_from_slice(&src[right..right_end]);
}

/// Munro and Wild's node power of the boundary between `[left, middle)` and
/// `[middle, right]` in an array of `len`.
fn power(left: usize, middle: usize, right: usize, len: usize) -> u32 {
    let n1 = (middle - left) as u128;
    let n2 = (right - middle + 1) as u128;
    let a = ((left as u128) * 2 + n1) << 62;
    let b = ((middle as u128) * 2 + n2) << 62;
    let len = len as u128;
    (((a / len) ^ (b / len)) as u64).leading_zeros()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `less` over optional keys as `(a, b) => a - b` with `NaN` for `None`.
    fn numeric(keys: &[Option<f64>]) -> Vec<usize> {
        let mut items: Vec<usize> = (0..keys.len()).collect();
        sort(&mut items, |a, b| match (keys[a], keys[b]) {
            (Some(a), Some(b)) => a - b < 0.0,
            _ => false,
        });
        items
    }

    #[test]
    fn total_keys_sort_stably_like_a_total_order() {
        let mut seed = 7u64;
        let keys: Vec<Option<f64>> = (0..500).map(|_| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            Some(((seed >> 33) % 23) as f64)
        }).collect();
        let mut expected: Vec<usize> = (0..keys.len()).collect();
        expected.sort_by(|a, b| keys[*a].unwrap().total_cmp(&keys[*b].unwrap()));
        assert_eq!(numeric(&keys), expected);
    }

    #[test]
    fn nan_keys_keep_the_engines_places() {
        // Orders Bun 1.4.4 (JavaScriptCore) printed for
        // `items.sort((a, b) => a.k - b.k)` over these keys.
        let n = None;
        assert_eq!(numeric(&[Some(1.0), Some(1.0), Some(3.0), n, Some(0.0)]), [4, 0, 1, 2, 3]);
        assert_eq!(numeric(&[n, Some(3.0), Some(3.0), n, Some(2.0)]), [0, 4, 1, 2, 3]);
        assert_eq!(numeric(&[Some(2.0), Some(3.0), Some(3.0), n, Some(0.0), Some(0.0), Some(0.0), Some(1.0), n]), [0, 1, 2, 3, 4, 5, 6, 7, 8]);
    }
}
