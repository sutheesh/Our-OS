//! Minimal TLS 1.2 client: record layer + ECDHE handshake, riding on the
//! kernel's TCP stream. Implements exactly one cipher suite:
//!
//!   `TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256` (0xC02F)
//!
//! The handshake:
//!
//!   1. ClientHello  (TLS 1.2, SNI, P-256, one cipher suite)   — plaintext
//!   2. ← ServerHello, Certificate (skipped), ServerKeyExchange (ECDHE
//!      params), ServerHelloDone                              — plaintext
//!   3. ClientKeyExchange (our ephemeral P-256 public point)   — plaintext
//!   4. ChangeCipherSpec + Finished (encrypted)                — encrypted
//!   5. ← ChangeCipherSpec + Finished (decrypted, verify_data checked)
//!   6. Application data (HTTP) — AES-128-GCM records
//!
//! The server's certificate is deliberately not validated (see
//! `tls_crypto.rs`); the `Finished` verify data still guarantees both sides
//! derived the same keys, which authenticates the exchange against a passive
//! attacker. Connection-level failures surface as `None`.

use alloc::vec::Vec;
use spin::Mutex;

use crate::net::TcpStream;
use crate::tls_crypto::*;

/// Cipher suite we offer: ECDHE_RSA_WITH_AES_128_GCM_SHA256.
const SUITE: [u8; 2] = [0xC0, 0x2F];

/// A live TLS connection: the negotiated write/read keys plus per-direction
/// record sequence numbers.
pub struct TlsConn {
    client_write_key: [u8; 16],
    server_write_key: [u8; 16],
    client_write_iv: [u8; 4],
    server_write_iv: [u8; 4],
    client_seq: u64,
    server_seq: u64,
}

// ── PRNG (seeded from system entropy) ─────────────────────────────────────────

static PRNG_STATE: Mutex<u64> = Mutex::new(0);

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn prng_u64() -> u64 {
    let mut st = PRNG_STATE.lock();
    if *st == 0 {
        // Scrape whatever entropy is handy: the tick counter sampled at two
        // different moments, the RTC, and stack addresses.
        let t1 = crate::interrupts::ticks();
        let dt = crate::rtc::read();
        let _ = (dt.year, dt.month, dt.day, dt.hour, dt.minute);
        let t2 = crate::interrupts::ticks();
        let addr = &*st as *const _ as usize as u64;
        *st = t1
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(19)
            ^ t2.wrapping_mul(0xBF58_476D_1CE4_E5B9)
            ^ addr
            ^ 0x4B4F_534E_544C_5301; // "KOSNTLS\x01"
    }
    *st = splitmix64(*st);
    *st
}

fn random_bytes(out: &mut [u8]) {
    let mut i = 0;
    while i < out.len() {
        let v = prng_u64();
        let n = (out.len() - i).min(8);
        out[i..i + n].copy_from_slice(&v.to_le_bytes()[..n]);
        i += n;
    }
}

// ── Handshake message framing ─────────────────────────────────────────────────

/// Build a handshake message: type byte + 3-byte big-endian length + body.
fn handshake_msg(htype: u8, body: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(4 + body.len());
    m.push(htype);
    m.push((body.len() >> 16) as u8);
    m.push((body.len() >> 8) as u8);
    m.push(body.len() as u8);
    m.extend_from_slice(body);
    m
}

/// Build the ClientHello body (version, random, suites, extensions).
fn build_client_hello(host: &str) -> ([u8; 32], Vec<u8>) {
    let mut random = [0u8; 32];
    random_bytes(&mut random);

    let host_bytes = host.as_bytes();
    let is_ip = {
        let parts: Vec<&str> = host.split('.').collect();
        parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok())
    };

    let mut body = Vec::new();
    body.extend_from_slice(&[0x03, 0x03]); // client_version: TLS 1.2
    body.extend_from_slice(&random);
    body.push(0); // session_id length: none (no resumption)

    let suites_len = 2u16;
    body.extend_from_slice(&suites_len.to_be_bytes());
    body.extend_from_slice(&SUITE);

    body.push(1); // compression_methods length
    body.push(0x00); // null compression

    // Extensions.
    let mut exts: Vec<u8> = Vec::new();
    if !is_ip && !host_bytes.is_empty() {
        // server_name (SNI) — required by many hosts to route correctly.
        let name = &host_bytes[..host_bytes.len().min(255)];
        let mut sn = Vec::with_capacity(3 + name.len());
        sn.extend_from_slice(&((name.len() + 3) as u16).to_be_bytes()); // list length
        sn.push(0x00); // name_type: host_name
        sn.extend_from_slice(&(name.len() as u16).to_be_bytes());
        sn.extend_from_slice(name);
        exts.extend_from_slice(&[0x00, 0x00]); // type: server_name
        exts.extend_from_slice(&(sn.len() as u16).to_be_bytes());
        exts.extend_from_slice(&sn);
    }
    // supported_groups: [P-256]
    exts.extend_from_slice(&[0x00, 0x0A]);
    exts.extend_from_slice(&[0x00, 0x04, 0x00, 0x02, 0x00, 0x17]);
    // ec_point_formats: [uncompressed]
    exts.extend_from_slice(&[0x00, 0x0B]);
    exts.extend_from_slice(&[0x00, 0x02, 0x01, 0x00]);
    // signature_algorithms: [rsa_pkcs1_sha256] (needed by TLS 1.2 servers)
    exts.extend_from_slice(&[0x00, 0x0D]);
    exts.extend_from_slice(&[0x00, 0x04, 0x00, 0x02, 0x04, 0x01]);

    body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    body.extend_from_slice(&exts);
    (random, body)
}

// ── Record layer ──────────────────────────────────────────────────────────────

/// Send a plaintext record (handshake / change-cipher-spec).
fn send_plain_record(stream: &mut TcpStream, rtype: u8, payload: &[u8]) -> bool {
    let mut rec = Vec::with_capacity(5 + payload.len());
    rec.push(rtype);
    rec.push(0x03);
    rec.push(0x03); // TLS 1.2
    rec.push((payload.len() >> 8) as u8);
    rec.push(payload.len() as u8);
    rec.extend_from_slice(payload);
    stream.send(&rec)
}

/// Send an AES-128-GCM encrypted record. The explicit nonce is the 8-byte
/// record sequence number, the AAD is the standard seq||type||version||len.
fn send_encrypted_record(stream: &mut TcpStream, tls: &mut TlsConn, rtype: u8, pt: &[u8]) -> bool {
    let seq = tls.client_seq;
    tls.client_seq += 1;
    let mut aad = [0u8; 13];
    aad[..8].copy_from_slice(&seq.to_be_bytes());
    aad[8] = rtype;
    aad[9] = 0x03;
    aad[10] = 0x03;
    aad[11] = (pt.len() >> 8) as u8;
    aad[12] = pt.len() as u8;
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&tls.client_write_iv);
    nonce[4..].copy_from_slice(&seq.to_be_bytes());
    let (ct, tag) = gcm_encrypt(&tls.client_write_key, &nonce, &aad, pt);

    let reclen = 8 + ct.len() + 16;
    let mut rec = Vec::with_capacity(5 + reclen);
    rec.push(rtype);
    rec.push(0x03);
    rec.push(0x03);
    rec.push((reclen >> 8) as u8);
    rec.push(reclen as u8);
    rec.extend_from_slice(&seq.to_be_bytes());
    rec.extend_from_slice(&ct);
    rec.extend_from_slice(&tag);
    stream.send(&rec)
}

/// Read one record: 5-byte header + payload (any type).
fn read_record(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
    let hdr = stream.read_exact(5, 300)?;
    let rtype = hdr[0];
    let len = ((hdr[3] as usize) << 8) | hdr[4] as usize;
    if len > 16_384 + 2_048 {
        return None;
    }
    let payload = stream.read_exact(len, 300)?;
    Some((rtype, payload))
}

/// Decrypt one encrypted record payload (explicit nonce || ct || tag).
fn decrypt_record(tls: &mut TlsConn, rtype: u8, payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() < 8 + 16 {
        return None;
    }
    let seq = tls.server_seq;
    tls.server_seq += 1;
    let explicit = &payload[..8];
    let ct = &payload[8..payload.len() - 16];
    let tag: [u8; 16] = payload[payload.len() - 16..].try_into().ok()?;
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&tls.server_write_iv);
    nonce[4..].copy_from_slice(explicit);
    let mut aad = [0u8; 13];
    aad[..8].copy_from_slice(&seq.to_be_bytes());
    aad[8] = rtype;
    aad[9] = 0x03;
    aad[10] = 0x03;
    aad[11] = (ct.len() >> 8) as u8;
    aad[12] = ct.len() as u8;
    gcm_decrypt(&tls.server_write_key, &nonce, &aad, ct, &tag)
}

// ── Handshake reader (buffers handshake messages across records) ──────────────

struct HandshakeReader {
    pending: Vec<u8>,
}

impl HandshakeReader {
    fn new() -> HandshakeReader {
        HandshakeReader { pending: Vec::new() }
    }

    /// Read the next plaintext handshake message: `(type, body)`. Messages may
    /// span records and multiple may share one record.
    fn next(&mut self, stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
        loop {
            if self.pending.len() >= 4 {
                let len = ((self.pending[1] as usize) << 16)
                    | ((self.pending[2] as usize) << 8)
                    | self.pending[3] as usize;
                if self.pending.len() >= 4 + len {
                    let htype = self.pending[0];
                    let full: Vec<u8> = self.pending.drain(..4 + len).collect();
                    return Some((htype, full[4..].to_vec()));
                }
            }
            let (rtype, payload) = read_record(stream)?;
            if rtype != 0x16 {
                return None; // unexpected record type mid-handshake
            }
            self.pending.extend_from_slice(&payload);
        }
    }
}

// ── Handshake ─────────────────────────────────────────────────────────────────

/// Parse an ECDHE ServerKeyExchange body into the server's uncompressed
/// P-256 public point (65 bytes: 0x04 || X || Y).
fn parse_server_key_exchange(body: &[u8]) -> Option<[u8; 65]> {
    if body.len() < 4 || body[0] != 3 {
        return None; // curve_type must be named_curve
    }
    if body[1] != 0x00 || body[2] != 0x17 {
        return None; // named curve must be P-256
    }
    let plen = body[3] as usize;
    if body.len() < 4 + plen || plen != 65 || body[4] != 0x04 {
        return None;
    }
    let mut out = [0u8; 65];
    out.copy_from_slice(&body[4..4 + 65]);
    Some(out)
}

/// Run the full TLS 1.2 handshake over `stream`. Returns the connection state
/// with negotiated keys, or `None` on any failure.
pub fn tls_connect(stream: &mut TcpStream, host: &str) -> Option<TlsConn> {
    let mut hash = Sha256::new();
    let (client_random, hello_body) = build_client_hello(host);
    let hello = handshake_msg(0x01, &hello_body);
    hash.update(&hello);
    if !send_plain_record(stream, 0x16, &hello) {
        crate::serial_println!("[tls] ClientHello send failed");
        return None;
    }

    let mut reader = HandshakeReader::new();
    let mut server_random = [0u8; 32];
    let mut server_point: Option<[u8; 65]> = None;
    let mut saw_server_hello = false;
    loop {
        let (mtype, body) = reader.next(stream)?;
        let msg = handshake_msg(mtype, &body);
        hash.update(&msg);
        match mtype {
            0x02 => {
                // ServerHello: version, random, session id, cipher suite.
                if body.len() < 38 || body[0] != 0x03 || body[1] != 0x03 {
                    crate::serial_println!("[tls] bad ServerHello");
                    return None;
                }
                server_random.copy_from_slice(&body[2..34]);
                let sid_len = body[34] as usize;
                let cs = 35 + sid_len;
                if body.len() < cs + 2 || body[cs] != SUITE[0] || body[cs + 1] != SUITE[1] {
                    crate::serial_println!("[tls] server picked an unsupported cipher suite");
                    return None;
                }
                saw_server_hello = true;
            }
            0x0B => {
                // Certificate: skip (no validation).
            }
            0x0C => {
                // ServerKeyExchange: ECDHE params.
                server_point = parse_server_key_exchange(&body);
                if server_point.is_none() {
                    crate::serial_println!("[tls] unsupported ServerKeyExchange");
                    return None;
                }
            }
            0x0E => break, // ServerHelloDone
            _ => {
                // Ignore unknown handshake messages (e.g. HelloRequest).
            }
        }
    }
    if !saw_server_hello {
        return None;
    }
    let server_point = server_point?;

    // ECDHE: ephemeral keypair + shared secret (the X coordinate).
    let (priv_bytes, pub_point) = ecdh_generate_keypair(&mut random_bytes);
    let premaster = ecdh_shared_secret(&priv_bytes, &server_point)?;

    // Key schedule (TLS 1.2 PRF).
    let mut seed = Vec::with_capacity(64);
    seed.extend_from_slice(&client_random);
    seed.extend_from_slice(&server_random);
    let mut master = [0u8; 48];
    prf(&premaster, b"master secret", &seed, &mut master);

    let mut key_seed = Vec::with_capacity(64);
    key_seed.extend_from_slice(&server_random);
    key_seed.extend_from_slice(&client_random);
    let mut key_block = [0u8; 40];
    prf(&master, b"key expansion", &key_seed, &mut key_block);

    let mut tls = TlsConn {
        client_write_key: key_block[0..16].try_into().ok()?,
        server_write_key: key_block[16..32].try_into().ok()?,
        client_write_iv: key_block[32..36].try_into().ok()?,
        server_write_iv: key_block[36..40].try_into().ok()?,
        client_seq: 0,
        server_seq: 0,
    };

    // ClientKeyExchange: our uncompressed public point.
    let mut cke_body = Vec::with_capacity(66);
    cke_body.push(65);
    cke_body.extend_from_slice(&pub_point);
    let cke = handshake_msg(0x10, &cke_body);
    hash.update(&cke);
    if !send_plain_record(stream, 0x16, &cke) {
        return None;
    }

    // ChangeCipherSpec, then the encrypted Finished.
    if !send_plain_record(stream, 0x14, &[0x01]) {
        return None;
    }
    let h = hash.clone().finalize();
    let mut client_verify = [0u8; 12];
    prf(&master, b"client finished", &h, &mut client_verify);
    let fin = handshake_msg(0x14, &client_verify);
    hash.update(&fin);
    if !send_encrypted_record(stream, &mut tls, 0x16, &fin) {
        return None;
    }

    // ← ChangeCipherSpec (plaintext), then the encrypted server Finished.
    let (rtype, payload) = read_record(stream)?;
    if rtype != 0x14 || payload != [0x01] {
        crate::serial_println!("[tls] missing ChangeCipherSpec");
        return None;
    }
    let (rtype, payload) = read_record(stream)?;
    if rtype != 0x16 {
        return None;
    }
    let pt = decrypt_record(&mut tls, 0x16, &payload)?;
    if pt.len() < 4 + 12 || pt[0] != 0x14 {
        return None;
    }
    let h = hash.clone().finalize();
    let mut server_verify = [0u8; 12];
    prf(&master, b"server finished", &h, &mut server_verify);
    if pt[4..16] != server_verify {
        crate::serial_println!("[tls] server Finished verification failed");
        return None;
    }

    crate::serial_println!("[tls] handshake complete (ECDHE-RSA-AES128-GCM)");
    Some(tls)
}

// ── Application data ──────────────────────────────────────────────────────────

/// Encrypt and send one chunk of application data.
pub fn tls_send(stream: &mut TcpStream, tls: &mut TlsConn, data: &[u8]) -> bool {
    send_encrypted_record(stream, tls, 0x17, data)
}

/// Read application data until the peer closes or the stream goes idle for
/// ~2 s, decrypting each record and appending to `out`. Post-handshake
/// handshake messages (e.g. NewSessionTicket) are skipped; alerts abort.
pub fn tls_read_all(stream: &mut TcpStream, tls: &mut TlsConn, out: &mut Vec<u8>) -> bool {
    loop {
        match read_record(stream) {
            None => break, // FIN or timeout
            Some((0x17, payload)) => {
                let Some(pt) = decrypt_record(tls, 0x17, &payload) else {
                    crate::serial_println!("[tls] record auth failed");
                    return false;
                };
                out.extend_from_slice(&pt);
            }
            Some((0x16, payload)) => {
                // Post-handshake handshake message (NewSessionTicket, ...).
                if decrypt_record(tls, 0x16, &payload).is_none() {
                    return false;
                }
            }
            Some((0x15, payload)) => {
                // Post-handshake alerts are encrypted; close_notify
                // (description 0) is a clean end of stream after the
                // response, anything else is a real error.
                let Some(pt) = decrypt_record(tls, 0x15, &payload) else {
                    crate::serial_println!("[tls] alert record auth failed");
                    return false;
                };
                if pt.get(1) == Some(&0) {
                    break;
                }
                crate::serial_println!("[tls] server sent an alert (level {} desc {})",
                    pt.first().copied().unwrap_or(0),
                    pt.get(1).copied().unwrap_or(0));
                return false;
            }
            Some(_) => {}
        }
    }
    true
}

// ── Tests (host-side harness only) ───────────────────────────────────────────

#[cfg(test)]
mod tests {
    // Handshake/record tests need a live server; covered by the QEMU
    // end-to-end test instead. The crypto is tested in `tls_crypto.rs`.
}
