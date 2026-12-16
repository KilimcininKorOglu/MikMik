pub(crate) const MAX_DISTANCE: usize = 3;

// At cost <= limit, the prefix lengths differ by at most limit. Column k
// stores that signed difference, with one sentinel on either side of the band.
pub(crate) fn distance<T: Copy + Eq>(target: &[T], candidate: impl Iterator<Item = T>, limit: usize, transpose: bool) -> usize {
    assert!(limit <= MAX_DISTANCE);
    let over = limit + 1;
    let mut previous = [over; 2 * MAX_DISTANCE + 3];
    let mut older = previous;
    for j in 0..=target.len().min(limit) {
        previous[over + j] = j;
    }
    let mut prior = None;
    let mut i = 0;
    for unit in candidate {
        i += 1;
        if i > target.len() + limit {
            return over;
        }
        let mut row = [over; 2 * MAX_DISTANCE + 3];
        if i <= limit {
            row[over - i] = i;
        }
        for j in i.saturating_sub(limit).max(1)..=target.len().min(i + limit) {
            let k = j + over - i;
            let cost = usize::from(unit != target[j - 1]);
            row[k] = (previous[k + 1] + 1).min(row[k - 1] + 1).min(previous[k] + cost);
            if transpose && j > 1 && unit == target[j - 2] && prior == Some(target[j - 1]) {
                row[k] = row[k].min(older[k] + 1);
            }
        }
        older = previous;
        previous = row;
        prior = Some(unit);
    }
    if target.len() > i + limit { over } else { previous[target.len() + over - i].min(over) }
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn different_units_change_the_cost_of_deleting_a_non_bmp_character() {
        let name = "a\u{10400}b";
        assert_eq!(distance(&['a', 'b'], name.chars(), 2, true), 1);
        assert_eq!(distance(&[97u16, 98], name.encode_utf16(), 2, true), 2);
    }
}
