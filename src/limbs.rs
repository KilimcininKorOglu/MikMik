use std::cmp::Ordering;

pub(crate) fn from_be(bytes: &[u8]) -> Vec<u64> {
    let mut limbs: Vec<u64> = bytes
        .rchunks(8)
        .map(|chunk| chunk.iter().fold(0u64, |limb, byte| (limb << 8) | *byte as u64))
        .collect();
    while limbs.last() == Some(&0) {
        limbs.pop();
    }
    limbs
}

pub(crate) fn to_be(limbs: &[u64], size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size];
    for (index, limb) in limbs.iter().enumerate() {
        for byte in 0..8 {
            let at = index * 8 + byte;
            if at < size {
                out[size - 1 - at] = (limb >> (8 * byte)) as u8;
            }
        }
    }
    out
}

pub(crate) fn significant(limbs: &[u64]) -> &[u64] {
    let end = limbs.iter().rposition(|limb| *limb != 0).map_or(0, |top| top + 1);
    &limbs[..end]
}

pub(crate) fn padded(limbs: &[u64], width: usize) -> Vec<u64> {
    let mut out = significant(limbs).to_vec();
    out.resize(width, 0);
    out
}

pub(crate) fn bits(limbs: &[u64]) -> usize {
    let limbs = significant(limbs);
    limbs.last().map_or(0, |top| (limbs.len() - 1) * 64 + 64 - top.leading_zeros() as usize)
}

pub(crate) fn is_odd(limbs: &[u64]) -> bool {
    limbs.first().is_some_and(|low| low & 1 == 1)
}

pub(crate) fn is_zero(limbs: &[u64]) -> bool {
    significant(limbs).is_empty()
}

pub(crate) fn is_one(limbs: &[u64]) -> bool {
    significant(limbs) == [1]
}

pub(crate) fn compare(a: &[u64], b: &[u64]) -> Ordering {
    let (a, b) = (significant(a), significant(b));
    a.len().cmp(&b.len()).then_with(|| a.iter().rev().cmp(b.iter().rev()))
}

pub(crate) fn add(a: &[u64], b: &[u64]) -> Vec<u64> {
    let width = a.len().max(b.len()) + 1;
    let mut out = add_wrapping(&padded(a, width), &padded(b, width));
    out.truncate(significant(&out).len());
    out
}

pub(crate) fn sub(a: &[u64], b: &[u64]) -> Vec<u64> {
    let width = a.len().max(b.len());
    let (mut out, _) = sub_borrow(&padded(a, width), &padded(b, width));
    out.truncate(significant(&out).len());
    out
}

pub(crate) fn mul(a: &[u64], b: &[u64]) -> Vec<u64> {
    let mut out = vec![0u64; a.len() + b.len()];
    for (i, &left) in a.iter().enumerate() {
        let mut carry = 0u128;
        for (j, &right) in b.iter().enumerate() {
            let sum = out[i + j] as u128 + left as u128 * right as u128 + carry;
            out[i + j] = sum as u64;
            carry = sum >> 64;
        }
        out[i + b.len()] = carry as u64;
    }
    out.truncate(significant(&out).len());
    out
}

pub(crate) fn rem(a: &[u64], m: &[u64]) -> Vec<u64> {
    let width = significant(m).len() + 1;
    let modulus = padded(m, width);
    let mut out = vec![0u64; width];
    for bit in (0..bits(a)).rev() {
        let mut carry = (a[bit / 64] >> (bit % 64)) & 1;
        for limb in out.iter_mut() {
            let next = *limb >> 63;
            *limb = (*limb << 1) | carry;
            carry = next;
        }
        if compare(&out, &modulus) != Ordering::Less {
            out = sub_borrow(&out, &modulus).0;
        }
    }
    out.truncate(significant(&out).len());
    out
}

pub(crate) fn shr(a: &[u64], shift: u32) -> Vec<u64> {
    if shift == 0 {
        return significant(a).to_vec();
    }
    let mut out: Vec<u64> = (0..a.len())
        .map(|index| (a[index] >> shift) | a.get(index + 1).map_or(0, |next| next << (64 - shift)))
        .collect();
    out.truncate(significant(&out).len());
    out
}

pub(crate) fn sub_borrow(a: &[u64], b: &[u64]) -> (Vec<u64>, u64) {
    let mut borrow = 0u64;
    let out = a
        .iter()
        .zip(b)
        .map(|(&left, &right)| {
            let (step, under) = left.overflowing_sub(right);
            let (step, under_borrow) = step.overflowing_sub(borrow);
            borrow = (under | under_borrow) as u64;
            step
        })
        .collect();
    (out, borrow)
}

pub(crate) fn add_wrapping(a: &[u64], b: &[u64]) -> Vec<u64> {
    let mut carry = 0u64;
    a.iter()
        .zip(b)
        .map(|(&left, &right)| {
            let (step, over) = left.overflowing_add(right);
            let (step, over_carry) = step.overflowing_add(carry);
            carry = (over | over_carry) as u64;
            step
        })
        .collect()
}

pub(crate) fn select(flag: u64, yes: &[u64], no: &[u64]) -> Vec<u64> {
    let mask = 0u64.wrapping_sub(flag);
    yes.iter().zip(no).map(|(&yes, &no)| (yes & mask) | (no & !mask)).collect()
}

pub(crate) struct Mont {
    pub(crate) n: Vec<u64>,
    n0: u64,
    pub(crate) one: Vec<u64>,
    pub(crate) rr: Vec<u64>,
}

impl Mont {
    pub(crate) fn new(modulus: &[u64]) -> Mont {
        let n = significant(modulus).to_vec();
        let width = n.len();
        let mut inverse = 1u64;
        for _ in 0..6 {
            inverse = inverse.wrapping_mul(2u64.wrapping_sub(n[0].wrapping_mul(inverse)));
        }
        let mut value = padded(&[1], width);
        let double = |value: &mut Vec<u64>| {
            let mut carry = 0u64;
            for limb in value.iter_mut() {
                let next = *limb >> 63;
                *limb = (*limb << 1) | carry;
                carry = next;
            }
            let (reduced, borrow) = sub_borrow(value, &n);
            *value = select(carry | (1 - borrow), &reduced, value);
        };
        for _ in 0..64 * width {
            double(&mut value);
        }
        let one = value.clone();
        for _ in 0..64 * width {
            double(&mut value);
        }
        Mont { n0: inverse.wrapping_neg(), one, rr: value, n }
    }

    pub(crate) fn width(&self) -> usize {
        self.n.len()
    }

    pub(crate) fn mul(&self, a: &[u64], b: &[u64]) -> Vec<u64> {
        let width = self.n.len();
        let mut t = vec![0u64; width + 2];
        for &left in a {
            let mut carry = 0u128;
            for j in 0..width {
                let sum = t[j] as u128 + left as u128 * b[j] as u128 + carry;
                t[j] = sum as u64;
                carry = sum >> 64;
            }
            let sum = t[width] as u128 + carry;
            t[width] = sum as u64;
            t[width + 1] = (sum >> 64) as u64;
            let m = t[0].wrapping_mul(self.n0);
            let mut carry = (t[0] as u128 + m as u128 * self.n[0] as u128) >> 64;
            for j in 1..width {
                let sum = t[j] as u128 + m as u128 * self.n[j] as u128 + carry;
                t[j - 1] = sum as u64;
                carry = sum >> 64;
            }
            let sum = t[width] as u128 + carry;
            t[width - 1] = sum as u64;
            t[width] = t[width + 1] + (sum >> 64) as u64;
            t[width + 1] = 0;
        }
        let (reduced, borrow) = sub_borrow(&t[..width], &self.n);
        select((t[width] != 0) as u64 | (1 - borrow), &reduced, &t[..width])
    }

    pub(crate) fn mul_plain(&self, a: &[u64], b: &[u64]) -> Vec<u64> {
        let width = self.width();
        self.mul(&self.mul(&padded(a, width), &self.rr), &padded(b, width))
    }

    pub(crate) fn add(&self, a: &[u64], b: &[u64]) -> Vec<u64> {
        let width = self.width() + 1;
        let sum = add_wrapping(&padded(a, width), &padded(b, width));
        let (reduced, borrow) = sub_borrow(&sum, &padded(&self.n, width));
        padded(&select(1 - borrow, &reduced, &sum), self.width())
    }

    pub(crate) fn sub(&self, a: &[u64], b: &[u64]) -> Vec<u64> {
        let width = self.width();
        let (difference, borrow) = sub_borrow(&padded(a, width), &padded(b, width));
        let wrapped = add_wrapping(&difference, &self.n);
        select(borrow, &wrapped, &difference)
    }

    pub(crate) fn pow(&self, base: &[u64], exponent: &[u64], limbs: usize) -> Vec<u64> {
        let width = self.n.len();
        let mut table = vec![self.one.clone(), self.mul(&padded(base, width), &self.rr)];
        for index in 2..16 {
            let next = self.mul(&table[index - 1], &table[1]);
            table.push(next);
        }
        let mut acc = self.one.clone();
        for index in (0..limbs).rev() {
            let limb = exponent.get(index).copied().unwrap_or(0);
            for shift in (0..64).step_by(4).rev() {
                for _ in 0..4 {
                    acc = self.mul(&acc, &acc);
                }
                let window = (limb >> shift) & 15;
                let mut entry = vec![0u64; width];
                for (candidate, row) in table.iter().enumerate() {
                    let mask = 0u64.wrapping_sub((candidate as u64 == window) as u64);
                    for (slot, value) in entry.iter_mut().zip(row) {
                        *slot |= value & mask;
                    }
                }
                acc = self.mul(&acc, &entry);
            }
        }
        self.mul(&acc, &padded(&[1], width))
    }

    pub(crate) fn inverse_prime(&self, a: &[u64]) -> Vec<u64> {
        let exponent = sub(&self.n, &[2]);
        self.pow(a, &exponent, exponent.len())
    }
}
