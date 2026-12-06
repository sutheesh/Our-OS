//! Pure crypto primitives for the TLS 1.2 client.
//!
//! Everything here is self-contained `no_std`-compatible code with no kernel
//! dependencies, so it can be unit-tested on the host against known-answer
//! vectors (see the `tls_crypto_test` harness) before being linked into the
//! kernel. Covers exactly what `TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256` needs:
//!
//!   - SHA-256 (handshake hash, PRF, HMAC)
//!   - HMAC-SHA256 + the TLS 1.2 PRF
//!   - AES-128 (encryption only — GCM never needs the inverse cipher)
//!   - AES-128-GCM (record protection)
//!   - P-256 field/curve arithmetic + ECDHE shared-secret derivation
//!
//! Certificate validation is intentionally skipped: the server's certificate
//! chain is parsed for length and discarded. The handshake still authenticates
//! the server implicitly through the `Finished` verify data (both sides must
//! derive the same master secret), which is enough to catch an on-path
//! attacker replaying the exchange, but not a MITM presenting their own
//! certificate. Good enough for a toy browser.

use alloc::vec::Vec;

// ── SHA-256 ───────────────────────────────────────────────────────────────────

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Incremental SHA-256 state (Clone-able so the handshake hash can be
/// snapshotted mid-stream, which the `Finished` computation requires).
#[derive(Clone)]
pub struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buflen: usize,
    total: u64,
}

impl Sha256 {
    pub fn new() -> Sha256 {
        Sha256 {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0; 64],
            buflen: 0,
            total: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        let mut pos = 0;
        if self.buflen > 0 {
            let need = 64 - self.buflen;
            let take = need.min(data.len());
            self.buf[self.buflen..self.buflen + take].copy_from_slice(&data[..take]);
            self.buflen += take;
            pos = take;
            if self.buflen == 64 {
                compress(&mut self.h, &self.buf);
                self.buflen = 0;
            }
        }
        while pos + 64 <= data.len() {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[pos..pos + 64]);
            compress(&mut self.h, &block);
            pos += 64;
        }
        if pos < data.len() {
            self.buf[..data.len() - pos].copy_from_slice(&data[pos..]);
            self.buflen = data.len() - pos;
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let total_bits = self.total.wrapping_mul(8);
        self.buf[self.buflen] = 0x80;
        self.buflen += 1;
        if self.buflen > 56 {
            for b in &mut self.buf[self.buflen..] {
                *b = 0;
            }
            compress(&mut self.h, &self.buf);
            self.buflen = 0;
        }
        for b in &mut self.buf[self.buflen..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        compress(&mut self.h, &self.buf);
        let mut out = [0u8; 32];
        for i in 0..8 {
            out[i * 4..i * 4 + 4].copy_from_slice(&self.h[i].to_be_bytes());
        }
        out
    }
}

fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) =
        (state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7]);
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K256[i]).wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
}

// ── HMAC-SHA256 ───────────────────────────────────────────────────────────────

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let h = sha256(key);
        k[..32].copy_from_slice(&h);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 64];
    let mut opad = [0u8; 64];
    for i in 0..64 {
        ipad[i] = k[i] ^ 0x36;
        opad[i] = k[i] ^ 0x5c;
    }
    let mut inner = Vec::with_capacity(64 + data.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(data);
    let ih = sha256(&inner);
    let mut outer = Vec::with_capacity(64 + 32);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&ih);
    sha256(&outer)
}

/// TLS 1.2 PRF (P_SHA256).
pub fn prf(secret: &[u8], label: &[u8], seed: &[u8], out: &mut [u8]) {
    let mut a = Vec::with_capacity(label.len() + seed.len());
    a.extend_from_slice(label);
    a.extend_from_slice(seed);
    let mut pos = 0;
    while pos < out.len() {
        a = hmac_sha256(secret, &a).to_vec();
        let mut block = Vec::with_capacity(a.len() + label.len() + seed.len());
        block.extend_from_slice(&a);
        block.extend_from_slice(label);
        block.extend_from_slice(seed);
        let h = hmac_sha256(secret, &block);
        let n = (out.len() - pos).min(32);
        out[pos..pos + n].copy_from_slice(&h[..n]);
        pos += n;
    }
}

// ── AES-128 (encryption only) ────────────────────────────────────────────────

/// GF(2^8) multiply with the AES reduction polynomial 0x11B.
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    p
}

fn build_sbox() -> [u8; 256] {
    let mut s = [0u8; 256];
    for i in 1usize..256 {
        // Multiplicative inverse of i (brute force — 256*255 multiplies, once).
        let mut inv = 0u8;
        for j in 1usize..256 {
            if gf_mul(i as u8, j as u8) == 1 {
                inv = j as u8;
                break;
            }
        }
        let r = inv ^ inv.rotate_left(1) ^ inv.rotate_left(2) ^ inv.rotate_left(3) ^ inv.rotate_left(4);
        s[i] = r ^ 0x63;
    }
    s[0] = 0x63;
    s
}

fn sbox() -> [u8; 256] {
    use spin::Mutex;
    static S: Mutex<Option<[u8; 256]>> = Mutex::new(None);
    let mut g = S.lock();
    match *g {
        Some(s) => s,
        None => {
            let s = build_sbox();
            *g = Some(s);
            s
        }
    }
}

fn xtime(a: u8) -> u8 {
    let hi = a & 0x80;
    let r = a << 1;
    if hi != 0 {
        r ^ 0x1b
    } else {
        r
    }
}

fn aes128_key_expand(key: &[u8; 16]) -> [[u8; 16]; 11] {
    let s = sbox();
    let mut w = [[0u8; 4]; 44];
    for i in 0..4 {
        w[i].copy_from_slice(&key[i * 4..i * 4 + 4]);
    }
    let rcon = [0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];
    for i in 4..44 {
        let mut t = w[i - 1];
        if i % 4 == 0 {
            let r0 = t[0];
            t[0] = s[t[1] as usize] ^ rcon[i / 4];
            t[1] = s[t[2] as usize];
            t[2] = s[t[3] as usize];
            t[3] = s[r0 as usize];
        }
        for j in 0..4 {
            w[i][j] = w[i - 4][j] ^ t[j];
        }
    }
    let mut rk = [[0u8; 16]; 11];
    for r in 0..11 {
        for c in 0..4 {
            rk[r][c * 4..c * 4 + 4].copy_from_slice(&w[r * 4 + c]);
        }
    }
    rk
}

fn add_round_key(st: &mut [u8; 16], rk: &[u8; 16]) {
    for i in 0..16 {
        st[i] ^= rk[i];
    }
}

fn sub_bytes(st: &mut [u8; 16], s: &[u8; 256]) {
    for b in st.iter_mut() {
        *b = s[*b as usize];
    }
}

fn shift_rows(st: &mut [u8; 16]) {
    let mut t = [0u8; 16];
    for c in 0..4 {
        for r in 0..4 {
            t[r + 4 * c] = st[r + 4 * ((c + r) % 4)];
        }
    }
    *st = t;
}

fn mix_columns(st: &mut [u8; 16]) {
    for c in 0..4 {
        let o = 4 * c;
        let (a0, a1, a2, a3) = (st[o], st[o + 1], st[o + 2], st[o + 3]);
        st[o] = xtime(a0) ^ (xtime(a1) ^ a1) ^ a2 ^ a3;
        st[o + 1] = a0 ^ xtime(a1) ^ (xtime(a2) ^ a2) ^ a3;
        st[o + 2] = a0 ^ a1 ^ xtime(a2) ^ (xtime(a3) ^ a3);
        st[o + 3] = (xtime(a0) ^ a0) ^ a1 ^ a2 ^ xtime(a3);
    }
}

/// AES-128 encryption of one 16-byte block (GCM needs no decryption).
pub fn aes128_encrypt_block(key: &[u8; 16], block: &[u8; 16]) -> [u8; 16] {
    let s = sbox();
    let rk = aes128_key_expand(key);
    let mut st = *block;
    add_round_key(&mut st, &rk[0]);
    for round in 1..10 {
        sub_bytes(&mut st, &s);
        shift_rows(&mut st);
        mix_columns(&mut st);
        add_round_key(&mut st, &rk[round]);
    }
    sub_bytes(&mut st, &s);
    shift_rows(&mut st);
    add_round_key(&mut st, &rk[10]);
    st
}

// ── AES-128-GCM ───────────────────────────────────────────────────────────────

/// GHASH field multiplication in GF(2^128) with the GCM reduction polynomial.
/// Blocks are treated as big-endian 128-bit numbers (first byte = MSB).
fn ghash_mul(x: u128, y: u128) -> u128 {
    // The GCM spec processes X bit-by-bit from X_1 (the leftmost / MSB) down to
    // X_128 (the rightmost / LSB), so iterate u128 bit positions 127 → 0.
    let mut z = 0u128;
    let mut v = y;
    for b in (0..128).rev() {
        if (x >> b) & 1 == 1 {
            z ^= v;
        }
        if v & 1 == 1 {
            v = (v >> 1) ^ (0xE1u128 << 120);
        } else {
            v >>= 1;
        }
    }
    z
}

fn ghash(h: u128, aad: &[u8], ct: &[u8]) -> u128 {
    let mut s = 0u128;
    let mut i = 0;
    while i + 16 <= aad.len() {
        let block = u128::from_be_bytes(aad[i..i + 16].try_into().unwrap());
        s = ghash_mul(s ^ block, h);
        i += 16;
    }
    let rem_a = aad.len() - i;
    if rem_a > 0 {
        let mut last = [0u8; 16];
        last[..rem_a].copy_from_slice(&aad[i..]);
        s = ghash_mul(s ^ u128::from_be_bytes(last), h);
    }
    let mut i = 0;
    while i + 16 <= ct.len() {
        let block = u128::from_be_bytes(ct[i..i + 16].try_into().unwrap());
        s = ghash_mul(s ^ block, h);
        i += 16;
    }
    let rem_c = ct.len() - i;
    if rem_c > 0 {
        let mut last = [0u8; 16];
        last[..rem_c].copy_from_slice(&ct[i..]);
        s = ghash_mul(s ^ u128::from_be_bytes(last), h);
    }
    let len_block = (((aad.len() as u128) * 8) << 64) | ((ct.len() as u128) * 8);
    ghash_mul(s ^ len_block, h)
}

fn gcm_ctr(key: &[u8; 16], icb: u128, data: &[u8], out: &mut Vec<u8>) {
    let mut ctr = icb;
    let mut i = 0;
    while i + 16 <= data.len() {
        let ks = u128::from_be_bytes(aes128_encrypt_block(key, &ctr.to_be_bytes()));
        let p = u128::from_be_bytes(data[i..i + 16].try_into().unwrap());
        out.extend_from_slice(&(p ^ ks).to_be_bytes());
        ctr = inc32(ctr);
        i += 16;
    }
    let rem = data.len() - i;
    if rem > 0 {
        let ks = u128::from_be_bytes(aes128_encrypt_block(key, &ctr.to_be_bytes()));
        for j in 0..rem {
            out.push(data[i + j] ^ ((ks >> (8 * (15 - j))) as u8));
        }
    }
}

fn inc32(x: u128) -> u128 {
    (x & !0xFFFFFFFFu128) | ((x as u32).wrapping_add(1) as u128)
}

/// J0 = IV || 0^31 || 1 for a 96-bit IV.
fn gcm_j0(iv: &[u8; 12]) -> u128 {
    let mut iv16 = [0u8; 16];
    iv16[4..].copy_from_slice(iv);
    (u128::from_be_bytes(iv16) << 32) | 1
}

/// AES-128-GCM encrypt with a 12-byte nonce. Returns (ciphertext, tag).
pub fn gcm_encrypt(key: &[u8; 16], iv: &[u8; 12], aad: &[u8], pt: &[u8]) -> (Vec<u8>, [u8; 16]) {
    let h = u128::from_be_bytes(aes128_encrypt_block(key, &[0u8; 16]));
    let j0 = gcm_j0(iv);
    let mut ct = Vec::with_capacity(pt.len());
    gcm_ctr(key, inc32(j0), pt, &mut ct);
    let s = ghash(h, aad, &ct);
    let mask = u128::from_be_bytes(aes128_encrypt_block(key, &j0.to_be_bytes()));
    let tag = (s ^ mask).to_be_bytes();
    (ct, tag)
}

/// AES-128-GCM decrypt + tag check. Returns the plaintext only if the tag
/// verifies.
pub fn gcm_decrypt(key: &[u8; 16], iv: &[u8; 12], aad: &[u8], ct: &[u8], tag: &[u8; 16]) -> Option<Vec<u8>> {
    let h = u128::from_be_bytes(aes128_encrypt_block(key, &[0u8; 16]));
    let j0 = gcm_j0(iv);
    let s = ghash(h, aad, ct);
    let mask = u128::from_be_bytes(aes128_encrypt_block(key, &j0.to_be_bytes()));
    if (s ^ mask).to_be_bytes() != *tag {
        return None;
    }
    let mut pt = Vec::with_capacity(ct.len());
    gcm_ctr(key, inc32(j0), ct, &mut pt);
    Some(pt)
}

// ── P-256 ─────────────────────────────────────────────────────────────────────

/// A field element mod p as four 64-bit limbs, little-endian.
pub type Fe = [u64; 4];

const P: Fe = [
    0xFFFFFFFFFFFFFFFF,
    0x00000000FFFFFFFF,
    0x0000000000000000,
    0xFFFFFFFF00000001,
];
const P_MINUS_2: Fe = [
    0xFFFFFFFFFFFFFFFD,
    0x00000000FFFFFFFF,
    0x0000000000000000,
    0xFFFFFFFF00000001,
];
#[allow(dead_code)] // curve equation constant; kept for the on-curve check
const B: Fe = [
    0x3BCE3C3E27D2604B,
    0x651D06B0CC53B0F6,
    0xB3EBBD55769886BC,
    0x5AC635D8AA3A93E7,
];
pub const GX: Fe = [
    0xF4A13945D898C296,
    0x77037D812DEB33A0,
    0xF8BCE6E563A440F2,
    0x6B17D1F2E12C4247,
];
pub const GY: Fe = [
    0xCBB6406837BF51F5,
    0x2BCE33576B315ECE,
    0x8EE7EB4A7C0F9E16,
    0x4FE342E2FE1A7F9B,
];
pub const N: Fe = [
    0xF3B9CAC2FC632551,
    0xBCE6FAADA7179E84,
    0xFFFFFFFFFFFFFFFF,
    0xFFFFFFFF00000000,
];

const ONE: Fe = [1, 0, 0, 0];
const TWO: Fe = [2, 0, 0, 0];
const THREE: Fe = [3, 0, 0, 0];
const FOUR: Fe = [4, 0, 0, 0];
const EIGHT: Fe = [8, 0, 0, 0];

fn fe_ge(a: &Fe, b: &Fe) -> bool {
    for i in (0..4).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

fn fe_sub_raw(a: &Fe, b: &Fe) -> (Fe, bool) {
    let mut r = [0u64; 4];
    let mut borrow = false;
    for i in 0..4 {
        let (d1, b1) = a[i].overflowing_sub(b[i]);
        let (d2, b2) = d1.overflowing_sub(borrow as u64);
        r[i] = d2;
        borrow = b1 || b2;
    }
    (r, borrow)
}

pub fn fe_add(a: &Fe, b: &Fe) -> Fe {
    let mut r = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let s = a[i] as u128 + b[i] as u128 + carry;
        r[i] = s as u64;
        carry = s >> 64;
    }
    if carry != 0 {
        // a + b ≥ 2^256: the wrapped low 256 bits plus C0 (= 2^256 mod p)
        // gives the true value mod p. The sum stays < 2^256 + 2^224 < 2p.
        let mut c = 0u128;
        for i in 0..4 {
            let s = r[i] as u128 + C0[i] as u128 + c;
            r[i] = s as u64;
            c = s >> 64;
        }
        debug_assert!(c == 0, "fe_add carry out of range");
    }
    if fe_ge(&r, &P) {
        let (d, _) = fe_sub_raw(&r, &P);
        r = d;
    }
    r
}

pub fn fe_sub(a: &Fe, b: &Fe) -> Fe {
    // a − b ≡ a + (p − b) (mod p). Since b < p, p − b needs no reduction, and
    // fe_add already handles the a + (p − b) < 2p carry.
    let (pb, _) = fe_sub_raw(&P, b);
    fe_add(a, &pb)
}

/// C0 = 2^256 mod p = 2^224 − 2^192 − 2^96 + 1
///     = 0xFFFFFFFEFFFFFFFFFFFFFFFFFFFFFFFF000000000000000000000001.
/// Note the value is only 224 bits wide, so the limb split is
/// [1, 0xFFFFFFFF00000000, 0xFFFFFFFFFFFFFFFF, 0xFFFFFFFE].
const C0: Fe = [0x0000000000000001, 0xFFFFFFFF00000000, 0xFFFFFFFFFFFFFFFF, 0x00000000FFFFFFFE];

/// Reduce a 320-bit value (5 limbs) using only [`C0`] — the high part is a
/// single limb, so one constant suffices. Used to derive the other fold
/// constants without recursing into [`reduce8`].
fn reduce_5(t: [u64; 5]) -> Fe {
    let mut acc = [0u64; 8];
    add_into(&mut acc, &t[..4], 0);
    if t[4] != 0 {
        let prod = mul64x256(t[4], &C0);
        add_into(&mut acc, &prod, 0);
    }
    let mut r = [0u64; 8];
    add_into(&mut r, &acc[..4], 0);
    if acc[4] != 0 {
        let prod = mul64x256(acc[4], &C0);
        add_into(&mut r, &prod, 0);
    }
    let mut r2 = [0u64; 8];
    add_into(&mut r2, &r[..4], 0);
    if r[4] != 0 {
        let prod = mul64x256(r[4], &C0);
        add_into(&mut r2, &prod, 0);
    }
    let mut out = [r2[0], r2[1], r2[2], r2[3]];
    if fe_ge(&out, &P) {
        let (d, _) = fe_sub_raw(&out, &P);
        out = d;
    }
    out
}

/// P-256's field constants 2^(256+64k) mod p, for folding 512-bit products.
fn p256_consts() -> [[u64; 4]; 4] {
    let mut c = [[0u64; 4]; 4];
    c[0] = C0;
    for i in 1..4 {
        // c[i] = c[i-1] * 2^64 mod p (a 320-bit value: one high limb).
        let mut t = [0u64; 5];
        t[1] = c[i - 1][0];
        t[2] = c[i - 1][1];
        t[3] = c[i - 1][2];
        t[4] = c[i - 1][3];
        c[i] = reduce_5(t);
    }
    c
}

fn mul64x256(x: u64, c: &Fe) -> [u64; 5] {
    let mut out = [0u64; 5];
    let mut carry = 0u128;
    for i in 0..4 {
        let prod = x as u128 * c[i] as u128 + carry;
        out[i] = prod as u64;
        carry = prod >> 64;
    }
    out[4] = carry as u64;
    out
}

fn add_into(acc: &mut [u64; 8], src: &[u64], at: usize) {
    let mut carry = 0u128;
    for (i, &v) in src.iter().enumerate() {
        let idx = at + i;
        let s = acc[idx] as u128 + v as u128 + carry;
        acc[idx] = s as u64;
        carry = s >> 64;
    }
    let mut idx = at + src.len();
    while carry != 0 && idx < 8 {
        let s = acc[idx] as u128 + carry;
        acc[idx] = s as u64;
        carry = s >> 64;
        idx += 1;
    }
    debug_assert!(carry == 0, "add_into overflow");
}

/// Reduce an 8-limb (512-bit) value mod p by folding the top half through
/// 2^(256+64k) mod p until only the low 256 bits remain, then a final
/// conditional subtract.
fn reduce8(t: [u64; 8]) -> Fe {
    let c = p256_consts();
    let mut acc = [0u64; 8];
    add_into(&mut acc, &t[..4], 0);
    for k in 0..4 {
        if t[4 + k] != 0 {
            let prod = mul64x256(t[4 + k], &c[k]);
            add_into(&mut acc, &prod, 0);
        }
    }
    // acc < 2^256 + 4·2^320 < 2^323 → only acc[4], acc[5] can be nonzero.
    let mut r = [0u64; 8];
    add_into(&mut r, &acc[..4], 0);
    if acc[4] != 0 {
        let prod = mul64x256(acc[4], &c[0]);
        add_into(&mut r, &prod, 0);
    }
    if acc[5] != 0 {
        let prod = mul64x256(acc[5], &c[1]);
        add_into(&mut r, &prod, 0);
    }
    // Fold the (now small) high part once more.
    let mut r2 = [0u64; 8];
    add_into(&mut r2, &r[..4], 0);
    if r[4] != 0 {
        let prod = mul64x256(r[4], &c[0]);
        add_into(&mut r2, &prod, 0);
    }
    if r[5] != 0 {
        let prod = mul64x256(r[5], &c[1]);
        add_into(&mut r2, &prod, 0);
    }
    let mut r3 = [0u64; 8];
    add_into(&mut r3, &r2[..4], 0);
    if r2[4] != 0 {
        let prod = mul64x256(r2[4], &c[0]);
        add_into(&mut r3, &prod, 0);
    }
    let mut out = [r3[0], r3[1], r3[2], r3[3]];
    if fe_ge(&out, &P) {
        let (d, _) = fe_sub_raw(&out, &P);
        out = d;
    }
    out
}

pub fn fe_mul(a: &Fe, b: &Fe) -> Fe {
    // Schoolbook multiplication as four 64×256 row products added into an
    // 8-limb accumulator. Each step only ever adds 64-bit values (with at most
    // a one-bit carry), so nothing can overflow a u128 intermediate.
    let mut t = [0u64; 8];
    for i in 0..4 {
        let row = mul64x256(a[i], b); // the exact 5-limb product a[i]·b
        add_into(&mut t, &row, i);
    }
    reduce8(t)
}

pub fn fe_sqr(a: &Fe) -> Fe {
    fe_mul(a, a)
}

fn fe_pow(a: &Fe, e: &Fe) -> Fe {
    let mut result = ONE;
    let base = *a;
    for bit in (0..256).rev() {
        result = fe_sqr(&result);
        if (e[bit / 64] >> (bit % 64)) & 1 == 1 {
            result = fe_mul(&result, &base);
        }
    }
    result
}

/// Modular inverse via Fermat: a^(p-2).
pub fn fe_inv(a: &Fe) -> Fe {
    fe_pow(a, &P_MINUS_2)
}

fn fe_is_zero(a: &Fe) -> bool {
    *a == [0; 4]
}

pub fn fe_from_bytes_be(b: &[u8; 32]) -> Fe {
    let mut r = [0u64; 4];
    for i in 0..4 {
        let mut v = 0u64;
        for j in 0..8 {
            v = (v << 8) | b[i * 8 + j] as u64;
        }
        r[3 - i] = v;
    }
    r
}

pub fn fe_to_bytes_be(a: &Fe) -> [u8; 32] {
    let mut out = [0u8; 32];
    for i in 0..4 {
        let v = a[3 - i];
        for j in 0..8 {
            out[i * 8 + j] = (v >> (8 * (7 - j))) as u8;
        }
    }
    out
}

// ── P-256 point arithmetic (Jacobian coordinates) ────────────────────────────

#[derive(Clone, Copy)]
pub struct Point {
    pub x: Fe,
    pub y: Fe,
    pub z: Fe, // 0 → point at infinity
}

fn point_double(p: &Point) -> Point {
    if fe_is_zero(&p.z) {
        return *p;
    }
    let x2 = fe_sqr(&p.x);
    let y2 = fe_sqr(&p.y);
    let z2 = fe_sqr(&p.z);
    let z4 = fe_sqr(&z2);
    // S = 4·X·Y² ; M = 3X² − 3Z⁴  (a = −3)
    let s = fe_mul(&fe_mul(&FOUR, &p.x), &y2);
    let m = fe_sub(&fe_mul(&THREE, &x2), &fe_mul(&THREE, &z4));
    let x3 = fe_sub(&fe_sqr(&m), &fe_mul(&TWO, &s));
    let y4 = fe_sqr(&y2);
    let y3 = fe_sub(&fe_mul(&m, &fe_sub(&s, &x3)), &fe_mul(&EIGHT, &y4));
    let z3 = fe_mul(&fe_mul(&TWO, &p.y), &p.z);
    Point { x: x3, y: y3, z: z3 }
}

pub fn point_add(p: &Point, q: &Point) -> Point {
    if fe_is_zero(&p.z) {
        return *q;
    }
    if fe_is_zero(&q.z) {
        return *p;
    }
    let z1z1 = fe_sqr(&p.z);
    let z2z2 = fe_sqr(&q.z);
    let u1 = fe_mul(&p.x, &z2z2);
    let u2 = fe_mul(&q.x, &z1z1);
    let s1 = fe_mul(&p.y, &fe_mul(&z2z2, &q.z));
    let s2 = fe_mul(&q.y, &fe_mul(&z1z1, &p.z));
    if u1 == u2 {
        if s1 == s2 {
            return point_double(p);
        }
        return Point { x: [0; 4], y: [0; 4], z: [0; 4] };
    }
    let h = fe_sub(&u2, &u1);
    let r = fe_sub(&s2, &s1);
    let h2 = fe_sqr(&h);
    let h3 = fe_mul(&h2, &h);
    let u1h2 = fe_mul(&u1, &h2);
    let x3 = fe_sub(&fe_sub(&fe_sqr(&r), &h3), &fe_mul(&TWO, &u1h2));
    let y3 = fe_sub(&fe_mul(&r, &fe_sub(&u1h2, &x3)), &fe_mul(&s1, &h3));
    let z3 = fe_mul(&fe_mul(&h, &p.z), &q.z);
    Point { x: x3, y: y3, z: z3 }
}

/// Double-and-add scalar multiplication (constant-time not required).
pub fn scalar_mult(k: &Fe, p: &Point) -> Point {
    let mut r = Point { x: [0; 4], y: [0; 4], z: [0; 4] };
    for bit in (0..256).rev() {
        r = point_double(&r);
        if (k[bit / 64] >> (bit % 64)) & 1 == 1 {
            r = point_add(&r, p);
        }
    }
    r
}

pub fn point_to_affine(p: &Point) -> Option<(Fe, Fe)> {
    if fe_is_zero(&p.z) {
        return None;
    }
    let zinv = fe_inv(&p.z);
    let zinv2 = fe_sqr(&zinv);
    let zinv3 = fe_mul(&zinv2, &zinv);
    Some((fe_mul(&p.x, &zinv2), fe_mul(&p.y, &zinv3)))
}

/// The generator as an affine point (Z = 1).
pub fn generator() -> Point {
    Point { x: GX, y: GY, z: ONE }
}

/// Compute the ECDHE shared secret from our private scalar and the peer's
/// uncompressed point (0x04 || X || Y). Returns the X coordinate.
pub fn ecdh_shared_secret(priv_bytes: &[u8; 32], peer_point: &[u8; 65]) -> Option<[u8; 32]> {
    if peer_point[0] != 0x04 {
        return None;
    }
    let x = fe_from_bytes_be(peer_point[1..33].try_into().ok()?);
    let y = fe_from_bytes_be(peer_point[33..65].try_into().ok()?);
    let p = Point { x, y, z: ONE };
    let k = fe_from_bytes_be(priv_bytes);
    let shared = scalar_mult(&k, &p);
    let (sx, _) = point_to_affine(&shared)?;
    Some(fe_to_bytes_be(&sx))
}

/// Derive a fresh ephemeral keypair: returns (private scalar, uncompressed
/// public point).
pub fn ecdh_generate_keypair(rand: &mut dyn FnMut(&mut [u8])) -> ([u8; 32], [u8; 65]) {
    let mut priv_bytes = [0u8; 32];
    loop {
        rand(&mut priv_bytes);
        let k = fe_from_bytes_be(&priv_bytes);
        // k must be in [1, n-1]: lexicographic compare with n; equal (0 or n)
        // leaves in_range false.
        let mut in_range = false;
        for i in (0..4).rev() {
            if k[i] != N[i] {
                in_range = k[i] < N[i];
                break;
            }
        }
        if in_range {
            break;
        }
    }
    let k = fe_from_bytes_be(&priv_bytes);
    let pubp = scalar_mult(&k, &generator());
    let (px, py) = point_to_affine(&pubp).expect("pubkey is never infinity");
    let mut pub_bytes = [0u8; 65];
    pub_bytes[0] = 0x04;
    pub_bytes[1..33].copy_from_slice(&fe_to_bytes_be(&px));
    pub_bytes[33..65].copy_from_slice(&fe_to_bytes_be(&py));
    (priv_bytes, pub_bytes)
}

// ── Tests (host-side harness only) ───────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_vectors() {
        assert_eq!(
            sha256(b"").to_vec(),
            hex("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(
            sha256(b"abc").to_vec(),
            hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }

    #[test]
    fn hmac_vectors() {
        // RFC 4231 test case 1: key = 0x0b × 20, data = "Hi There"
        let key = [0x0b; 20];
        assert_eq!(
            hmac_sha256(&key, b"Hi There").to_vec(),
            hex("b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7")
        );
        // RFC 4231 test case 2: key = "Jefe", data = "what do ya want for nothing?"
        assert_eq!(
            hmac_sha256(b"Jefe", b"what do ya want for nothing?").to_vec(),
            hex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );
    }

    #[test]
    fn aes128_vector() {
        // FIPS-197 Appendix B.
        let key = hex("000102030405060708090a0b0c0d0e0f");
        let pt = hex("00112233445566778899aabbccddeeff");
        let ct = aes128_encrypt_block(&key, &pt);
        assert_eq!(ct.to_vec(), hex("69c4e0d86a7b0430d8cdb78070b4c55a"));
    }

    #[test]
    fn gcm_vectors() {
        // NIST GCM spec test cases 1 & 2 (AES-128-GCM).
        let key = [0u8; 16];
        let iv: [u8; 12] = [0u8; 12];
        let (ct, tag) = gcm_encrypt(&key, &iv, &[], &[]);
        assert_eq!(ct.len(), 0);
        assert_eq!(tag.to_vec(), hex("58e2fccefa7e3061367f1d57a4e7455a"));

        let pt = hex("00000000000000000000000000000000");
        let (ct, tag) = gcm_encrypt(&key, &iv, &[], &pt);
        assert_eq!(ct, hex("0388dace60b6a392f328c2b971b2fe78"));
        assert_eq!(tag.to_vec(), hex("ab6e47d42cec13bdf53a67b21257bddf"));

        // Round-trip.
        let dec = gcm_decrypt(&key, &iv, &[], &ct, &tag).unwrap();
        assert_eq!(dec, pt);
        // Tampered tag fails.
        let mut bad = tag;
        bad[0] ^= 1;
        assert!(gcm_decrypt(&key, &iv, &[], &ct, &bad).is_none());
    }

    #[test]
    fn p256_double_and_add() {
        // 2G (well-known P-256 vector).
        let two = [2, 0, 0, 0];
        let g = generator();
        let p2 = point_to_affine(&scalar_mult(&two, &g)).unwrap();
        assert_eq!(
            fe_to_bytes_be(&p2.0).to_vec(),
            hex("c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5")
        );
        assert_eq!(
            fe_to_bytes_be(&p2.1).to_vec(),
            hex("1ae168fea63dc339a3c58419466ceaeef7f632653266d0e1236431a950cfe52a")
        );
        // G·n = infinity (n is the group order).
        let inf = scalar_mult(&N, &g);
        assert!(fe_is_zero(&inf.z));
        // 1·G = G.
        let p1 = point_to_affine(&scalar_mult(&ONE, &g)).unwrap();
        assert_eq!(p1.0, GX);
        assert_eq!(p1.1, GY);
    }

    #[test]
    fn ecdh_shared() {
        // Self-consistent: both sides derive the same secret.
        let mut seed = 0u64;
        let mut rand = |out: &mut [u8]| {
            for b in out.iter_mut() {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                *b = (seed >> 33) as u8;
            }
        };
        let (da, qa) = ecdh_generate_keypair(&mut rand);
        let (db, qb) = ecdh_generate_keypair(&mut rand);
        let sa = ecdh_shared_secret(&da, &qb).unwrap();
        let sb = ecdh_shared_secret(&db, &qa).unwrap();
        assert_eq!(sa, sb);
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
}
