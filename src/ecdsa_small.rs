use ring::rand::SecureRandom;

use crate::boring_pem::{openssl_error, Lib};
use crate::limbs::*;

struct Params {
    oid: &'static [u8],
    p: &'static str,
    b: &'static str,
    gx: &'static str,
    gy: &'static str,
    n: &'static str,
}

const CURVES: [Params; 4] = [
    Params {
        oid: &[0x2b, 0x81, 0x04, 0x00, 0x21],
        p: "ffffffffffffffffffffffffffffffff000000000000000000000001",
        b: "b4050a850c04b3abf54132565044b0b7d7bfd8ba270b39432355ffb4",
        gx: "b70e0cbd6bb4bf7f321390b94a03c1d356c21122343280d6115c1d21",
        gy: "bd376388b5f723fb4c22dfe6cd4375a05a07476444d5819985007e34",
        n: "ffffffffffffffffffffffffffff16a2e0b8f03e13dd29455c5c2a3d",
    },
    Params {
        oid: &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07],
        p: "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff",
        b: "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b",
        gx: "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
        gy: "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
        n: "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551",
    },
    Params {
        oid: &[0x2b, 0x81, 0x04, 0x00, 0x22],
        p: "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff",
        b: "b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f5013875ac656398d8a2ed19d2a85c8edd3ec2aef",
        gx: "aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab7",
        gy: "3617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f",
        n: "ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf581a0db248b0a77aecec196accc52973",
    },
    Params {
        oid: &[0x2b, 0x81, 0x04, 0x00, 0x23],
        p: "01ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        b: "0051953eb9618e1c9a1f929a21a0b68540eea2da725b99b315f3b8b489918ef109e156193951ec7e937b1652c0bd3bb1bf073573df883d2c34f1ef451fd46b503f00",
        gx: "00c6858e06b70404e9cd9e3ecb662395b4429c648139053fb521f828af606b4d3dbaa14b5e77efe75928fe1dc127a2ffa8de3348b3c1856a429bf97e7e31c2e5bd66",
        gy: "011839296a789a3bc0045c8a5fb42c7d1bd998f54449579b446817afbd17273e662c97ee72995ef42640c550b9013fad0761353c7086a272c24088be94769fd16650",
        n: "01fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffa51868783bf2f966b7fcc0148f709a5d03bb5c9b8899c47aebb6fb71e91386409",
    },
];

pub const CURVE_COUNT: usize = 4;
pub const P256: usize = 1;

fn ec(reason: u32, name: &str) -> String {
    openssl_error(Lib::Ec, reason, name)
}

fn hex(text: &str) -> Vec<u64> {
    let bytes: Vec<u8> = (0..text.len()).step_by(2).map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap_or(0)).collect();
    from_be(&bytes)
}

pub fn curve_by_oid(oid: &[u8]) -> Option<usize> {
    CURVES.iter().position(|curve| curve.oid == oid)
}

pub struct Explicit<'a> {
    pub prime: &'a [u8],
    pub a: &'a [u8],
    pub b: &'a [u8],
    pub x: &'a [u8],
    pub y: &'a [u8],
    pub order: &'a [u8],
}

pub fn curve_by_explicit(explicit: &Explicit, allowed: &[usize]) -> Option<usize> {
    let same = |bytes: &[u8], value: &[u64]| compare(&from_be(bytes), value) == std::cmp::Ordering::Equal;
    for &index in allowed {
        let group = Group::new(index);
        if !same(explicit.order, &group.n) {
            continue;
        }
        let a = sub(&group.p, &[3]);
        if !same(explicit.prime, &group.p) || !same(explicit.a, &a) || !same(explicit.b, &group.b) {
            return None;
        }
        if !same(explicit.x, &group.gx) || !same(explicit.y, &group.gy) {
            return None;
        }
        return Some(index);
    }
    None
}

#[derive(Clone)]
struct Point {
    x: Vec<u64>,
    y: Vec<u64>,
    z: Vec<u64>,
}

struct Group {
    p: Vec<u64>,
    b: Vec<u64>,
    gx: Vec<u64>,
    gy: Vec<u64>,
    n: Vec<u64>,
    field: Mont,
    field_bytes: usize,
}

impl Group {
    fn new(index: usize) -> Group {
        let params = &CURVES[index];
        let p = hex(params.p);
        let field_bytes = bits(&p).div_ceil(8);
        Group { field: Mont::new(&p), b: hex(params.b), gx: hex(params.gx), gy: hex(params.gy), n: hex(params.n), p, field_bytes }
    }

    fn width(&self) -> usize {
        self.field.width()
    }

    fn to_mont(&self, value: &[u64]) -> Vec<u64> {
        self.field.mul(&padded(value, self.width()), &self.field.rr)
    }

    fn from_mont(&self, value: &[u64]) -> Vec<u64> {
        self.field.mul(value, &padded(&[1], self.width()))
    }

    fn infinity(&self) -> Point {
        Point { x: self.field.one.clone(), y: self.field.one.clone(), z: vec![0; self.width()] }
    }

    fn affine(&self, x: &[u64], y: &[u64]) -> Point {
        Point { x: self.to_mont(x), y: self.to_mont(y), z: self.field.one.clone() }
    }

    fn on_curve(&self, x: &[u64], y: &[u64]) -> bool {
        compare(&self.field.mul_plain(y, y), &self.rhs(x)) == std::cmp::Ordering::Equal
    }

    fn rhs(&self, x: &[u64]) -> Vec<u64> {
        let f = &self.field;
        let cube = f.mul_plain(&f.mul_plain(x, x), x);
        let triple = f.add(&f.add(&padded(x, self.width()), &padded(x, self.width())), &padded(x, self.width()));
        f.add(&f.sub(&cube, &triple), &padded(&self.b, self.width()))
    }

    fn double(&self, point: &Point) -> Point {
        if is_zero(&point.z) {
            return point.clone();
        }
        let f = &self.field;
        let delta = f.mul(&point.z, &point.z);
        let gamma = f.mul(&point.y, &point.y);
        let beta = f.mul(&point.x, &gamma);
        let product = f.mul(&f.sub(&point.x, &delta), &f.add(&point.x, &delta));
        let alpha = f.add(&f.add(&product, &product), &product);
        let beta4 = f.add(&f.add(&beta, &beta), &f.add(&beta, &beta));
        let x = f.sub(&f.mul(&alpha, &alpha), &f.add(&beta4, &beta4));
        let yz = f.add(&point.y, &point.z);
        let z = f.sub(&f.sub(&f.mul(&yz, &yz), &gamma), &delta);
        let gamma2 = f.mul(&gamma, &gamma);
        let gamma8 = {
            let two = f.add(&gamma2, &gamma2);
            let four = f.add(&two, &two);
            f.add(&four, &four)
        };
        let y = f.sub(&f.mul(&alpha, &f.sub(&beta4, &x)), &gamma8);
        Point { x, y, z }
    }

    fn add(&self, left: &Point, right: &Point) -> Point {
        if is_zero(&left.z) {
            return right.clone();
        }
        if is_zero(&right.z) {
            return left.clone();
        }
        let f = &self.field;
        let z1z1 = f.mul(&left.z, &left.z);
        let z2z2 = f.mul(&right.z, &right.z);
        let u1 = f.mul(&left.x, &z2z2);
        let u2 = f.mul(&right.x, &z1z1);
        let s1 = f.mul(&f.mul(&left.y, &right.z), &z2z2);
        let s2 = f.mul(&f.mul(&right.y, &left.z), &z1z1);
        let h = f.sub(&u2, &u1);
        let s_diff = f.sub(&s2, &s1);
        if is_zero(&h) {
            return if is_zero(&s_diff) { self.double(left) } else { self.infinity() };
        }
        let r = f.add(&s_diff, &s_diff);
        let h2 = f.add(&h, &h);
        let i = f.mul(&h2, &h2);
        let j = f.mul(&h, &i);
        let v = f.mul(&u1, &i);
        let x = f.sub(&f.sub(&f.mul(&r, &r), &j), &f.add(&v, &v));
        let s1j = f.mul(&s1, &j);
        let y = f.sub(&f.mul(&r, &f.sub(&v, &x)), &f.add(&s1j, &s1j));
        let zs = f.add(&left.z, &right.z);
        let z = f.mul(&f.sub(&f.sub(&f.mul(&zs, &zs), &z1z1), &z2z2), &h);
        Point { x, y, z }
    }

    fn multiply(&self, scalar: &[u64], point: &Point) -> Point {
        let mut acc = self.infinity();
        for bit in (0..bits(scalar)).rev() {
            acc = self.double(&acc);
            if (scalar[bit / 64] >> (bit % 64)) & 1 == 1 {
                acc = self.add(&acc, point);
            }
        }
        acc
    }

    fn generator(&self) -> Point {
        self.affine(&self.gx, &self.gy)
    }

    fn to_affine(&self, point: &Point) -> (Vec<u64>, Vec<u64>) {
        let z_inverse = self.to_mont(&self.field.inverse_prime(&self.from_mont(&point.z)));
        let z2 = self.field.mul(&z_inverse, &z_inverse);
        let z3 = self.field.mul(&z2, &z_inverse);
        (self.from_mont(&self.field.mul(&point.x, &z2)), self.from_mont(&self.field.mul(&point.y, &z3)))
    }

    fn sqrt(&self, value: &[u64]) -> Option<Vec<u64>> {
        let f = &self.field;
        let width = self.width();
        if is_zero(value) {
            return Some(vec![0; width]);
        }
        let p_1 = sub(&self.p, &[1]);
        let half = shr(&p_1, 1);
        let euler = |base: &[u64]| f.pow(base, &half, half.len());
        if !is_one(&euler(value)) {
            return None;
        }
        let mut q = p_1.clone();
        let mut s = 0u32;
        while !is_odd(&q) {
            q = shr(&q, 1);
            s += 1;
        }
        let mut z = vec![2u64];
        while compare(&euler(&z), &p_1) != std::cmp::Ordering::Equal {
            z = add(&z, &[1]);
        }
        let mut m = s;
        let mut c = f.pow(&z, &q, q.len());
        let mut t = f.pow(value, &q, q.len());
        let half_q = shr(&add(&q, &[1]), 1);
        let mut r = f.pow(value, &half_q, half_q.len());
        while !is_one(&t) {
            let mut i = 0u32;
            let mut probe = t.clone();
            while !is_one(&probe) {
                probe = f.mul_plain(&probe, &probe);
                i += 1;
                if i == m {
                    return None;
                }
            }
            let mut b = c.clone();
            for _ in 0..m - i - 1 {
                b = f.mul_plain(&b, &b);
            }
            m = i;
            c = f.mul_plain(&b, &b);
            t = f.mul_plain(&t, &c);
            r = f.mul_plain(&r, &b);
        }
        Some(padded(&r, width))
    }

    fn decode_point(&self, bytes: &[u8]) -> Result<(Vec<u64>, Vec<u64>), String> {
        let Some(&form) = bytes.first() else { return Err(ec(0x64, "BUFFER_TOO_SMALL")) };
        let length = self.field_bytes;
        if form == 0x04 {
            if bytes.len() != 1 + 2 * length {
                return Err(ec(0x6d, "INVALID_ENCODING"));
            }
            let x = from_be(&bytes[1..1 + length]);
            let y = from_be(&bytes[1 + length..]);
            if compare(&x, &self.p) != std::cmp::Ordering::Less || compare(&y, &self.p) != std::cmp::Ordering::Less {
                return Err(ec(0x80, "DECODE_ERROR"));
            }
            if !self.on_curve(&x, &y) {
                return Err(ec(0x78, "POINT_IS_NOT_ON_CURVE"));
            }
            return Ok((x, y));
        }
        let y_bit = form & 1 == 1;
        if form & !1 != 0x02 || bytes.len() != 1 + length {
            return Err(ec(0x6d, "INVALID_ENCODING"));
        }
        let x = from_be(&bytes[1..]);
        if compare(&x, &self.p) != std::cmp::Ordering::Less {
            return Err(ec(0x6d, "INVALID_ENCODING"));
        }
        let mut y = self.sqrt(&self.rhs(&x)).ok_or_else(|| ec(0x6b, "INVALID_COMPRESSED_POINT"))?;
        if y_bit != is_odd(&y) {
            if is_zero(&y) {
                return Err(ec(0x6c, "INVALID_COMPRESSION_BIT"));
            }
            y = sub(&self.p, &y);
        }
        Ok((x, y))
    }
}

pub struct Key {
    curve: usize,
    d: Vec<u64>,
}

impl Key {
    pub fn from_scalar(curve: usize, bytes: &[u8]) -> Result<Key, String> {
        let group = Group::new(curve);
        let d = from_be(bytes);
        if compare(&d, &group.n) != std::cmp::Ordering::Less {
            return Err(ec(0x85, "INVALID_SCALAR"));
        }
        if is_zero(&d) {
            return Err(ec(0x71, "INVALID_PRIVATE_KEY"));
        }
        Ok(Key { curve, d })
    }

    pub fn curve(&self) -> usize {
        self.curve
    }

    pub fn decode_public(&self, bytes: &[u8]) -> Result<(Vec<u64>, Vec<u64>), String> {
        Group::new(self.curve).decode_point(bytes)
    }

    pub fn public_matches(&self, point: &(Vec<u64>, Vec<u64>)) -> bool {
        let group = Group::new(self.curve);
        let (x, y) = group.to_affine(&group.multiply(&self.d, &group.generator()));
        compare(&x, &point.0) == std::cmp::Ordering::Equal && compare(&y, &point.1) == std::cmp::Ordering::Equal
    }

    pub fn sign_sha256(&self, message: &[u8]) -> Result<Vec<u8>, String> {
        let group = Group::new(self.curve);
        let order = Mont::new(&group.n);
        let n_bits = bits(&group.n);
        let n_bytes = n_bits.div_ceil(8);
        let digest = ring::digest::digest(&ring::digest::SHA256, message);
        let digest = &digest.as_ref()[..digest.as_ref().len().min(n_bytes)];
        let mut z = from_be(digest);
        if 8 * digest.len() > n_bits {
            z = shr(&z, (8 - n_bits % 8) as u32);
        }
        if compare(&z, &group.n) != std::cmp::Ordering::Less {
            z = sub(&z, &group.n);
        }
        let random = ring::rand::SystemRandom::new();
        loop {
            let mut bytes = vec![0u8; n_bytes];
            random.fill(&mut bytes).map_err(|_| "ECDSA nonce generation failed".to_string())?;
            if n_bits % 8 != 0 {
                bytes[0] &= (1u8 << (n_bits % 8)) - 1;
            }
            let k = from_be(&bytes);
            if is_zero(&k) || compare(&k, &group.n) != std::cmp::Ordering::Less {
                continue;
            }
            let (x, _) = group.to_affine(&group.multiply(&k, &group.generator()));
            let r = rem(&x, &group.n);
            if is_zero(&r) {
                continue;
            }
            let s = order.mul_plain(&order.inverse_prime(&k), &order.add(&padded(&z, order.width()), &order.mul_plain(&r, &self.d)));
            if is_zero(&s) {
                continue;
            }
            let mut body = der_integer(&r);
            body.extend(der_integer(&s));
            let mut out = vec![0x30];
            out.extend(der_length(body.len()));
            out.extend(body);
            return Ok(out);
        }
    }
}

fn der_length(length: usize) -> Vec<u8> {
    match length {
        0..=0x7f => vec![length as u8],
        0x80..=0xff => vec![0x81, length as u8],
        _ => vec![0x82, (length >> 8) as u8, length as u8],
    }
}

fn der_integer(value: &[u64]) -> Vec<u8> {
    let size = bits(value).div_ceil(8).max(1);
    let mut contents = to_be(value, size);
    if contents[0] & 0x80 != 0 {
        contents.insert(0, 0);
    }
    let mut out = vec![0x02];
    out.extend(der_length(contents.len()));
    out.extend(contents);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verify(curve: usize, d: &[u64], message: &[u8], signature: &[u8]) -> bool {
        let group = Group::new(curve);
        let order = Mont::new(&group.n);
        let read = |at: usize| -> (Vec<u64>, usize) {
            let length = signature[at + 1] as usize;
            (from_be(&signature[at + 2..at + 2 + length]), at + 2 + length)
        };
        let start = if signature[1] & 0x80 != 0 { 3 } else { 2 };
        let (r, next) = read(start);
        let (s, _) = read(next);
        let n_bits = bits(&group.n);
        let digest = ring::digest::digest(&ring::digest::SHA256, message);
        let digest = &digest.as_ref()[..digest.as_ref().len().min(n_bits.div_ceil(8))];
        let mut z = from_be(digest);
        if 8 * digest.len() > n_bits {
            z = shr(&z, (8 - n_bits % 8) as u32);
        }
        let z = rem(&z, &group.n);
        let w = order.inverse_prime(&s);
        let u1 = order.mul_plain(&z, &w);
        let u2 = order.mul_plain(&r, &w);
        let public = group.multiply(d, &group.generator());
        let sum = group.add(&group.multiply(&u1, &group.generator()), &group.multiply(&u2, &public));
        let (x, _) = group.to_affine(&sum);
        compare(&rem(&x, &group.n), &r) == std::cmp::Ordering::Equal
    }

    #[test]
    fn generators_are_on_their_curves_and_have_their_order() {
        for curve in 0..CURVE_COUNT {
            let group = Group::new(curve);
            assert!(group.on_curve(&group.gx, &group.gy));
            assert!(is_zero(&group.multiply(&group.n, &group.generator()).z));
            let (x, y) = group.to_affine(&group.multiply(&[2], &group.generator()));
            assert!(group.on_curve(&x, &y));
        }
    }

    #[test]
    fn signatures_verify_on_every_curve() {
        for curve in 0..CURVE_COUNT {
            let key = Key::from_scalar(curve, &[0x5a; 20]).unwrap();
            let signature = key.sign_sha256(b"header.claims").unwrap();
            assert!(verify(curve, &key.d, b"header.claims", &signature));
            assert!(!verify(curve, &key.d, b"other", &signature));
        }
    }

    #[test]
    fn compressed_points_decode_to_the_uncompressed_point() {
        for curve in 0..CURVE_COUNT {
            let group = Group::new(curve);
            let key = Key::from_scalar(curve, &[7]).unwrap();
            let (x, y) = group.to_affine(&group.multiply(&key.d, &group.generator()));
            let length = group.field_bytes;
            let mut compressed = vec![0x02 | is_odd(&y) as u8];
            compressed.extend(to_be(&x, length));
            let decoded = key.decode_public(&compressed).unwrap();
            assert!(key.public_matches(&decoded));
            let mut uncompressed = vec![0x04];
            uncompressed.extend(to_be(&x, length));
            uncompressed.extend(to_be(&y, length));
            assert!(key.public_matches(&key.decode_public(&uncompressed).unwrap()));
            compressed[0] ^= 1;
            assert!(!key.public_matches(&key.decode_public(&compressed).unwrap()));
            let last = uncompressed.len() - 1;
            uncompressed[last] ^= 1;
            assert_eq!(key.decode_public(&uncompressed).unwrap_err(), "error:0f000078:elliptic curve routines:OPENSSL_internal:POINT_IS_NOT_ON_CURVE");
        }
    }
}
