//! Ethernet / IPv4 / ARP / ICMP / UDP / DHCP / DNS / TCP / HTTP network stack.
//!
//! This is the browser's entire network path, built bottom-up on the e1000 NIC:
//!
//!   1. DHCP leases an address (broadcast UDP, no ARP/TCP needed).
//!   2. ARP resolves next-hop MACs for unicast traffic.
//!   3. ICMP echo replies let the host ping us (reachability check).
//!   4. DNS resolves hostnames to addresses (unicast UDP to the DHCP server).
//!   5. A minimal TCP client (SYN/SYN-ACK/ACK, data, FIN) carries HTTP.
//!   6. HTTP GET fetches a page, returning the raw response body.
//!
//! The stack is single-threaded and polled: every operation that waits for a
//! reply (ARP, DNS, TCP handshake) spins on [`Nic::receive`] while dispatching
//! unrelated frames (ARP requests, pings) as a courtesy. Timeouts are measured
//! in PIT ticks (100 Hz).

use core::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use spin::Mutex;

use crate::e1000::Nic;

/// Largest frame the NIC's buffers can hold.
const MAX_FRAME: usize = 2048;
/// Cap on an HTTP response body, to bound memory on a misbehaving server.
const MAX_HTTP_RESPONSE: usize = 256 * 1024;

const BROADCAST_MAC: [u8; 6] = [0xFF; 6];
const ETHERTYPE_IPV4: u16 = 0x0800;
const ETHERTYPE_ARP: u16 = 0x0806;

const IP_PROTO_ICMP: u8 = 1;
const IP_PROTO_TCP: u8 = 6;
const IP_PROTO_UDP: u8 = 17;

const DHCP_PORT_SERVER: u16 = 67;
const DHCP_PORT_CLIENT: u16 = 68;
const DNS_PORT: u16 = 53;
const HTTP_PORT: u16 = 80;

/// The NIC, once initialised.
static NIC: Mutex<Option<Nic>> = Mutex::new(None);

/// Our leased IPv4 address, packed big-endian (`a<<24 | b<<16 | c<<8 | d`).
static OUR_IP: AtomicU32 = AtomicU32::new(0);
/// Subnet mask from the lease (packed like [`OUR_IP`]).
static SUBNET: AtomicU32 = AtomicU32::new(0);
/// Default gateway from the lease (packed like [`OUR_IP`]).
static ROUTER: AtomicU32 = AtomicU32::new(0);
/// DNS server from the lease (packed like [`OUR_IP`]).
static DNS_SERVER: AtomicU32 = AtomicU32::new(0);

/// Let the compositor repaint while we block on the NIC (ARP/DNS/TCP spins).
/// Safe because a fetch only ever runs with the compositor's `WINDOWS` lock
/// released (see `compositor::apply_pending_browser_nav`), so calling back
/// into the UI can't deadlock. Throttled to ~30 FPS (every 3 ticks @ 100 Hz)
/// to keep the emulated NIC hot.
fn ui_yield() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::interrupts::ticks();
    if now.wrapping_sub(LAST.load(Ordering::Relaxed)) >= 3 {
        LAST.store(now, Ordering::Relaxed);
        crate::compositor::refresh_ui();
    }
}

static IP_ID: AtomicU16 = AtomicU16::new(0);
static DNS_ID: AtomicU16 = AtomicU16::new(0);
static TCP_PORT: AtomicU16 = AtomicU16::new(40000);
static TCP_SEQ: AtomicU32 = AtomicU32::new(0x1234_0000);

/// Resolved IPv4→MAC mappings. Small and never evicted — fine for the handful
/// of hosts a single browser session talks to.
static ARP_CACHE: Mutex<Vec<(u32, [u8; 6])>> = Mutex::new(Vec::new());

/// An IPv4 address as four octets.
type Ip = [u8; 4];

/// A parsed DHCP lease.
#[derive(Clone, Copy)]
struct Lease {
    /// Message type (2 = OFFER, 5 = ACK).
    msg: u8,
    ip: Ip,
    server: Ip,
    subnet: Ip,
    router: Ip,
    dns: Ip,
}

/// A minimal TCP client connection (one outstanding at a time is enough).
struct TcpConn {
    remote_ip: Ip,
    remote_port: u16,
    local_port: u16,
    /// Next sequence number we will send.
    seq: u32,
    /// Next sequence number we expect from the peer.
    ack: u32,
    state: ConnState,
}

#[derive(PartialEq)]
enum ConnState {
    SynSent,
    Established,
    FinSent,
}

/// A decoded IPv4 packet surfaced to a caller's receive loop. ARP requests and
/// ICMP echo requests are handled (and replied to) internally, so only UDP/TCP
/// traffic for us reaches here.
enum IpPacket<'a> {
    Udp {
        src_ip: Ip,
        src_port: u16,
        dst_port: u16,
        data: &'a [u8],
    },
    Tcp {
        src_ip: Ip,
        src_port: u16,
        dst_port: u16,
        seq: u32,
        flags: u8,
        data: &'a [u8],
    },
}

// ── Address helpers ───────────────────────────────────────────────────────────

fn pack_ip(ip: Ip) -> u32 {
    (ip[0] as u32) << 24 | (ip[1] as u32) << 16 | (ip[2] as u32) << 8 | ip[3] as u32
}

fn unpack_ip(v: u32) -> Ip {
    [(v >> 24) as u8, (v >> 16) as u8, (v >> 8) as u8, v as u8]
}

fn fmt_ip(ip: Ip) -> String {
    alloc::format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
}

/// Our leased address, or `0.0.0.0` before DHCP completes.
pub fn our_ip() -> Ip {
    unpack_ip(OUR_IP.load(Ordering::Relaxed))
}

fn subnet() -> Ip {
    unpack_ip(SUBNET.load(Ordering::Relaxed))
}

fn dns_server() -> Ip {
    unpack_ip(DNS_SERVER.load(Ordering::Relaxed))
}

/// The next-hop IP to send a packet toward `dst`: the destination itself when
/// it shares our subnet, otherwise the default gateway.
fn next_hop(dst: Ip) -> Ip {
    let sub = pack_ip(subnet());
    let our = OUR_IP.load(Ordering::Relaxed);
    if sub != 0 && (pack_ip(dst) & sub) == (our & sub) {
        dst
    } else {
        unpack_ip(ROUTER.load(Ordering::Relaxed))
    }
}

/// Internet checksum (RFC 1071) — one's-complement sum of 16-bit words.
fn checksum(mut data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    while data.len() >= 2 {
        sum += u16::from_be_bytes([data[0], data[1]]) as u32;
        data = &data[2..];
    }
    if !data.is_empty() {
        sum += (data[0] as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

// ── Boot / poll ───────────────────────────────────────────────────────────────

/// Initialise networking: probe the NIC and run the DHCP handshake.
pub fn init() {
    let mut nic = match crate::e1000::init() {
        Some(n) => n,
        None => {
            crate::serial_println!("[net] no e1000 NIC present; skipping DHCP");
            set_net_status("net: no NIC");
            return;
        }
    };

    if nic.link_up() == false {
        crate::serial_println!("[net] e1000 link down; skipping DHCP");
        set_net_status("net: link down");
        return;
    }

    let mac = nic.mac();
    let xid = 0x4B4F_534E_u32; // "KOSN"

    let discover = dhcp_discover(mac, xid);
    if !send_dhcp(&mut nic, DHCP_PORT_CLIENT, DHCP_PORT_SERVER, &discover) {
        crate::serial_println!("[net] DHCPDISCOVER transmit failed");
        set_net_status("net: TX fail");
        return;
    }

    let Some(offer) = dhcp_wait(&mut nic, xid, 2, 300) else {
        crate::serial_println!("[net] no DHCPOFFER within 3s");
        set_net_status("net: no DHCP");
        return;
    };
    crate::serial_println!(
        "[net] DHCPOFFER ip={} server={}",
        fmt_ip(offer.ip),
        fmt_ip(offer.server)
    );

    let request = dhcp_request(mac, xid, offer.ip, offer.server);
    send_dhcp(&mut nic, DHCP_PORT_CLIENT, DHCP_PORT_SERVER, &request);

    let Some(ack) = dhcp_wait(&mut nic, xid, 5, 300) else {
        crate::serial_println!("[net] no DHCPACK within 3s");
        set_net_status("net: no DHCP");
        return;
    };

    crate::serial_println!(
        "[net] DHCPACK ip={} netmask={} gateway={} dns={}",
        fmt_ip(ack.ip),
        fmt_ip(ack.subnet),
        fmt_ip(ack.router),
        fmt_ip(ack.dns)
    );

    OUR_IP.store(pack_ip(ack.ip), Ordering::Relaxed);
    SUBNET.store(pack_ip(ack.subnet), Ordering::Relaxed);
    ROUTER.store(pack_ip(ack.router), Ordering::Relaxed);
    DNS_SERVER.store(pack_ip(ack.dns), Ordering::Relaxed);
    set_net_status(&alloc::format!("net: {}", fmt_ip(ack.ip)));

    NIC.lock().replace(nic);
}

/// Human-readable network state for the menu bar (set once during [`init`]).
static NET_STATUS: spin::Mutex<([u8; 40], usize)> = spin::Mutex::new(([0; 40], 0));

fn set_net_status(s: &str) {
    let bytes = s.as_bytes();
    let n = bytes.len().min(39);
    let mut st = NET_STATUS.lock();
    st.0[..n].copy_from_slice(&bytes[..n]);
    st.1 = n;
}

/// The network status label for the menu bar, e.g. `net: 10.0.2.15` or
/// `net: no DHCP`. Returns a fixed byte buffer + its length.
pub fn status() -> ([u8; 40], usize) {
    *NET_STATUS.lock()
}

/// Drain received frames and dispatch them. ARP requests and ICMP echoes are
/// answered; TCP/UDP traffic with no active consumer is dropped.
pub fn poll() {
    let mut guard = NIC.lock();
    let Some(nic) = guard.as_mut() else {
        return;
    };
    let mut buf = [0u8; MAX_FRAME];
    while nic.receive(&mut buf).is_some() {
        parse_frame(nic, &buf);
    }
}

// ── Frame send / receive plumbing ─────────────────────────────────────────────

/// Wrap an already-built IP payload in an Ethernet frame to a specific MAC.
fn send_eth(nic: &mut Nic, dst_mac: [u8; 6], ethertype: u16, payload: &[u8]) -> bool {
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.extend_from_slice(&dst_mac);
    frame.extend_from_slice(&nic.mac());
    frame.extend_from_slice(&ethertype.to_be_bytes());
    frame.extend_from_slice(payload);
    nic.send(&frame)
}

/// Build an IPv4 packet and send it to a specific MAC (no ARP resolution).
fn send_ipv4_raw(
    nic: &mut Nic,
    dst_mac: [u8; 6],
    src_ip: Ip,
    dst_ip: Ip,
    proto: u8,
    payload: &[u8],
) -> bool {
    let total_len = 20 + payload.len();
    let mut ip = Vec::with_capacity(total_len);
    ip.push(0x45); // version 4, IHL 5
    ip.push(0); // DSCP/ECN
    ip.extend_from_slice(&(total_len as u16).to_be_bytes());
    let id = IP_ID.fetch_add(1, Ordering::Relaxed);
    ip.extend_from_slice(&id.to_be_bytes());
    ip.extend_from_slice(&[0, 0]); // flags/fragment offset
    ip.push(64); // TTL
    ip.push(proto);
    ip.extend_from_slice(&[0, 0]); // header checksum placeholder
    ip.extend_from_slice(&src_ip);
    ip.extend_from_slice(&dst_ip);
    ip.extend_from_slice(payload);
    // The IP header checksum covers only the 20-byte header, not the payload.
    let csum = checksum(&ip[..20]);
    ip[10] = (csum >> 8) as u8;
    ip[11] = (csum & 0xFF) as u8;
    send_eth(nic, dst_mac, ETHERTYPE_IPV4, &ip)
}

/// Build an IPv4 packet (sourced from our address) and send it, resolving the
/// next-hop MAC via ARP first.
fn send_ipv4(nic: &mut Nic, dst_ip: Ip, proto: u8, payload: &[u8]) -> bool {
    let hop = next_hop(dst_ip);
    let Some(mac) = arp_resolve(nic, hop) else {
        return false;
    };
    send_ipv4_raw(nic, mac, our_ip(), dst_ip, proto, payload)
}

/// Build a UDP datagram with the given pseudo-header endpoints.
fn build_udp(src_port: u16, dst_port: u16, src_ip: Ip, dst_ip: Ip, payload: &[u8]) -> Vec<u8> {
    let udp_len = 8 + payload.len();
    let mut udp = Vec::with_capacity(udp_len);
    udp.extend_from_slice(&src_port.to_be_bytes());
    udp.extend_from_slice(&dst_port.to_be_bytes());
    udp.extend_from_slice(&(udp_len as u16).to_be_bytes());
    udp.extend_from_slice(&[0, 0]); // checksum placeholder
    udp.extend_from_slice(payload);

    let mut pseudo = Vec::with_capacity(12 + udp_len);
    pseudo.extend_from_slice(&src_ip);
    pseudo.extend_from_slice(&dst_ip);
    pseudo.push(0);
    pseudo.push(IP_PROTO_UDP);
    pseudo.extend_from_slice(&(udp_len as u16).to_be_bytes());
    pseudo.extend_from_slice(&udp);
    let csum = checksum(&pseudo);
    udp[6] = (csum >> 8) as u8;
    udp[7] = (csum & 0xFF) as u8;
    udp
}

/// Send a unicast UDP datagram (sourced from our address).
fn send_udp(nic: &mut Nic, dst_ip: Ip, src_port: u16, dst_port: u16, payload: &[u8]) -> bool {
    let udp = build_udp(src_port, dst_port, our_ip(), dst_ip, payload);
    send_ipv4(nic, dst_ip, IP_PROTO_UDP, &udp)
}

/// Send a broadcast DHCP datagram (sourced from 0.0.0.0, no ARP).
fn send_dhcp(nic: &mut Nic, src_port: u16, dst_port: u16, payload: &[u8]) -> bool {
    let udp = build_udp(src_port, dst_port, [0; 4], [255, 255, 255, 255], payload);
    send_ipv4_raw(
        nic,
        BROADCAST_MAC,
        [0; 4],
        [255, 255, 255, 255],
        IP_PROTO_UDP,
        &udp,
    )
}

/// Parse one Ethernet frame, dispatching ARP/ICMP internally and surfacing
/// UDP/TCP packets addressed to us.
fn parse_frame<'a>(nic: &mut Nic, frame: &'a [u8]) -> Option<IpPacket<'a>> {
    if frame.len() < 14 {
        return None;
    }
    match u16::from_be_bytes([frame[12], frame[13]]) {
        ETHERTYPE_ARP => {
            handle_arp(nic, &frame[14..]);
            None
        }
        ETHERTYPE_IPV4 => parse_ipv4(nic, &frame[14..]),
        _ => None,
    }
}

/// Decode an IPv4 packet, replying to ICMP echoes and surfacing UDP/TCP.
fn parse_ipv4<'a>(nic: &mut Nic, ip: &'a [u8]) -> Option<IpPacket<'a>> {
    if ip.len() < 20 || ip[0] >> 4 != 4 {
        return None;
    }
    let ihl = (ip[0] & 0x0F) as usize * 4;
    let total_len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    if ihl < 20 || total_len < ihl || total_len > ip.len() {
        return None;
    }
    let src_ip: Ip = [ip[12], ip[13], ip[14], ip[15]];
    let proto = ip[9];
    let payload = &ip[ihl..total_len];

    match proto {
        IP_PROTO_ICMP => {
            handle_icmp(nic, src_ip, payload);
            None
        }
        IP_PROTO_UDP => {
            if payload.len() < 8 {
                return None;
            }
            Some(IpPacket::Udp {
                src_ip,
                src_port: u16::from_be_bytes([payload[0], payload[1]]),
                dst_port: u16::from_be_bytes([payload[2], payload[3]]),
                data: &payload[8..],
            })
        }
        IP_PROTO_TCP => {
            if payload.len() < 20 {
                return None;
            }
            let off_flags = u16::from_be_bytes([payload[12], payload[13]]);
            let data_offset = ((off_flags >> 12) & 0x0F) as usize * 4;
            if data_offset < 20 || data_offset > payload.len() {
                return None;
            }
            Some(IpPacket::Tcp {
                src_ip,
                src_port: u16::from_be_bytes([payload[0], payload[1]]),
                dst_port: u16::from_be_bytes([payload[2], payload[3]]),
                seq: u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]),
                flags: (off_flags & 0x1FF) as u8,
                data: &payload[data_offset..],
            })
        }
        _ => None,
    }
}

// ── ARP ───────────────────────────────────────────────────────────────────────

fn arp_cache_lookup(ip: Ip) -> Option<[u8; 6]> {
    let v = pack_ip(ip);
    let cache = ARP_CACHE.lock();
    cache.iter().find(|(k, _)| *k == v).map(|(_, mac)| *mac)
}

fn arp_cache_insert(ip: Ip, mac: [u8; 6]) {
    let v = pack_ip(ip);
    let mut cache = ARP_CACHE.lock();
    if !cache.iter().any(|(k, _)| *k == v) {
        cache.push((v, mac));
    }
}

/// Resolve `ip`'s MAC address, sending a request and waiting if not cached.
fn arp_resolve(nic: &mut Nic, ip: Ip) -> Option<[u8; 6]> {
    if let Some(mac) = arp_cache_lookup(ip) {
        return Some(mac);
    }
    let mac = nic.mac();
    // ARP request: who-has `ip`, tell `mac`.
    let mut req = Vec::with_capacity(28);
    req.extend_from_slice(&1u16.to_be_bytes()); // htype: ethernet
    req.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes()); // ptype
    req.push(6); // hlen
    req.push(4); // plen
    req.extend_from_slice(&1u16.to_be_bytes()); // op: request
    req.extend_from_slice(&mac);
    req.extend_from_slice(&our_ip());
    req.extend_from_slice(&[0; 6]); // unknown target MAC
    req.extend_from_slice(&ip);
    send_eth(nic, BROADCAST_MAC, ETHERTYPE_ARP, &req);

    let start = crate::interrupts::ticks();
    let mut buf = [0u8; MAX_FRAME];
    while crate::interrupts::ticks() - start < 100 {
        ui_yield();
        if let Some(n) = nic.receive(&mut buf) {
            if n < 14 || u16::from_be_bytes([buf[12], buf[13]]) != ETHERTYPE_ARP {
                continue;
            }
            if let Some((sender_ip, sender_mac)) = handle_arp(nic, &buf[14..n]) {
                if sender_ip == ip {
                    arp_cache_insert(ip, sender_mac);
                    return Some(sender_mac);
                }
            }
        }
        core::hint::spin_loop();
    }
    None
}

/// Handle an ARP packet. Replies to requests for our address and returns the
/// `(sender_ip, sender_mac)` of a reply for the caller to cache.
fn handle_arp(nic: &mut Nic, arp: &[u8]) -> Option<(Ip, [u8; 6])> {
    if arp.len() < 28 || u16::from_be_bytes([arp[0], arp[1]]) != 1 {
        return None;
    }
    let op = u16::from_be_bytes([arp[6], arp[7]]);
    let sender_mac = [arp[8], arp[9], arp[10], arp[11], arp[12], arp[13]];
    let sender_ip = [arp[14], arp[15], arp[16], arp[17]];
    let target_ip = [arp[24], arp[25], arp[26], arp[27]];
    match op {
        1 if target_ip == our_ip() => {
            // Reply: sender_mac has target_ip, at sender_mac.
            let mut reply = Vec::with_capacity(28);
            reply.extend_from_slice(&1u16.to_be_bytes());
            reply.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
            reply.push(6);
            reply.push(4);
            reply.extend_from_slice(&2u16.to_be_bytes()); // op: reply
            reply.extend_from_slice(&nic.mac());
            reply.extend_from_slice(&our_ip());
            reply.extend_from_slice(&sender_mac);
            reply.extend_from_slice(&sender_ip);
            send_eth(nic, sender_mac, ETHERTYPE_ARP, &reply);
            None
        }
        2 => Some((sender_ip, sender_mac)),
        _ => None,
    }
}

// ── ICMP ──────────────────────────────────────────────────────────────────────

fn handle_icmp(nic: &mut Nic, src_ip: Ip, icmp: &[u8]) {
    if icmp.len() < 8 || icmp[0] != 8 {
        return; // only echo requests are answered
    }
    let mut reply = icmp.to_vec();
    reply[0] = 0; // type: echo reply
    reply[2] = 0; // zero the checksum before recomputing
    reply[3] = 0;
    let csum = checksum(&reply);
    reply[2] = (csum >> 8) as u8;
    reply[3] = (csum & 0xFF) as u8;
    send_ipv4(nic, src_ip, IP_PROTO_ICMP, &reply);
}

// ── DNS ───────────────────────────────────────────────────────────────────────

/// Resolve a hostname to an IPv4 address via the lease's DNS server.
fn dns_resolve(nic: &mut Nic, name: &str) -> Option<Ip> {
    // Dotted-quad IP literal — no DNS round trip needed.
    let parts: Vec<&str> = name.split('.').collect();
    if parts.len() == 4 {
        let mut octets = [0u8; 4];
        let mut ok = true;
        for (i, part) in parts.iter().enumerate() {
            match part.parse::<u8>() {
                Ok(v) => octets[i] = v,
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            return Some(octets);
        }
    }

    let server = dns_server();
    if server == [0; 4] {
        return None;
    }

    let id = DNS_ID.fetch_add(1, Ordering::Relaxed);
    let mut q = Vec::with_capacity(32);
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&0x0100u16.to_be_bytes()); // RD flag set
    q.extend_from_slice(&1u16.to_be_bytes()); // qdcount
    q.extend_from_slice(&0u16.to_be_bytes()); // ancount
    q.extend_from_slice(&0u16.to_be_bytes()); // nscount
    q.extend_from_slice(&0u16.to_be_bytes()); // arcount
    for label in name.split('.') {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0); // root label
    q.extend_from_slice(&1u16.to_be_bytes()); // type A
    q.extend_from_slice(&1u16.to_be_bytes()); // class IN

    let sport = 53000 + (id % 1000) as u16;
    if !send_udp(nic, server, sport, DNS_PORT, &q) {
        return None;
    }

    let start = crate::interrupts::ticks();
    let mut buf = [0u8; MAX_FRAME];
    while crate::interrupts::ticks() - start < 300 {
        ui_yield();
        if let Some(n) = nic.receive(&mut buf) {
            if let Some(IpPacket::Udp {
                src_ip,
                src_port,
                dst_port,
                data,
            }) = parse_frame(nic, &buf[..n])
            {
                if src_ip == server && src_port == DNS_PORT && dst_port == sport {
                    if let Some(ip) = parse_dns_reply(data, id) {
                        return Some(ip);
                    }
                }
            }
        }
        core::hint::spin_loop();
    }
    None
}

/// Extract the first A record from a DNS response.
fn parse_dns_reply(dns: &[u8], want_id: u16) -> Option<Ip> {
    if dns.len() < 12 || u16::from_be_bytes([dns[0], dns[1]]) != want_id {
        return None;
    }
    if dns[2] & 0x80 == 0 {
        return None; // not a response
    }
    let qdcount = u16::from_be_bytes([dns[4], dns[5]]) as usize;
    let ancount = u16::from_be_bytes([dns[6], dns[7]]) as usize;

    // Skip the header and question section.
    let mut off = 12usize;
    for _ in 0..qdcount {
        off = skip_name(dns, off)?;
        off += 4; // type + class
    }
    for _ in 0..ancount {
        off = skip_name(dns, off)?;
        if off + 10 > dns.len() {
            return None;
        }
        let rtype = u16::from_be_bytes([dns[off], dns[off + 1]]);
        let rdlen = u16::from_be_bytes([dns[off + 8], dns[off + 9]]) as usize;
        let rdata = off + 10;
        if rdata + rdlen > dns.len() {
            return None;
        }
        if rtype == 1 && rdlen == 4 {
            return Some([dns[rdata], dns[rdata + 1], dns[rdata + 2], dns[rdata + 3]]);
        }
        off = rdata + rdlen;
    }
    None
}

/// Skip a (possibly compressed) DNS name, returning the offset after it.
fn skip_name(dns: &[u8], mut off: usize) -> Option<usize> {
    loop {
        let b = *dns.get(off)?;
        if b & 0xC0 == 0xC0 {
            return Some(off + 2); // compression pointer terminates the name
        }
        if b == 0 {
            return Some(off + 1); // root label
        }
        off += 1 + b as usize;
    }
}

// ── TCP ───────────────────────────────────────────────────────────────────────

/// Build a TCP segment (header + data) with a valid checksum.
fn tcp_segment(conn: &TcpConn, seq: u32, ack: u32, flags: u8, data: &[u8]) -> Vec<u8> {
    let mut tcp = Vec::with_capacity(20 + data.len());
    tcp.extend_from_slice(&conn.local_port.to_be_bytes());
    tcp.extend_from_slice(&conn.remote_port.to_be_bytes());
    tcp.extend_from_slice(&seq.to_be_bytes());
    tcp.extend_from_slice(&ack.to_be_bytes());
    tcp.extend_from_slice(&(((5u16) << 12) | flags as u16).to_be_bytes());
    tcp.extend_from_slice(&1460u16.to_be_bytes()); // window
    tcp.extend_from_slice(&[0, 0]); // checksum placeholder
    tcp.extend_from_slice(&[0, 0]); // urgent pointer
    tcp.extend_from_slice(data);

    let mut pseudo = Vec::with_capacity(12 + tcp.len());
    pseudo.extend_from_slice(&our_ip());
    pseudo.extend_from_slice(&conn.remote_ip);
    pseudo.push(0);
    pseudo.push(IP_PROTO_TCP);
    pseudo.extend_from_slice(&(tcp.len() as u16).to_be_bytes());
    pseudo.extend_from_slice(&tcp);
    let csum = checksum(&pseudo);
    tcp[16] = (csum >> 8) as u8;
    tcp[17] = (csum & 0xFF) as u8;
    tcp
}

fn tcp_send(nic: &mut Nic, conn: &TcpConn, seq: u32, ack: u32, flags: u8, data: &[u8]) -> bool {
    let seg = tcp_segment(conn, seq, ack, flags, data);
    send_ipv4(nic, conn.remote_ip, IP_PROTO_TCP, &seg)
}

/// Open a TCP connection: SYN → wait SYN-ACK → send ACK.
fn tcp_connect(nic: &mut Nic, remote_ip: Ip, remote_port: u16) -> Option<TcpConn> {
    let local_port = TCP_PORT.fetch_add(1, Ordering::Relaxed) % 10000 + 40000;
    let seq = TCP_SEQ.fetch_add(0x1000, Ordering::Relaxed).wrapping_add(1);
    let mut conn = TcpConn {
        remote_ip,
        remote_port,
        local_port,
        seq,
        ack: 0,
        state: ConnState::SynSent,
    };

    // SYN consumes one sequence number.
    if !tcp_send(nic, &conn, conn.seq, 0, 0x02, &[]) {
        return None;
    }
    conn.seq = conn.seq.wrapping_add(1);

    let start = crate::interrupts::ticks();
    let mut buf = [0u8; MAX_FRAME];
    while crate::interrupts::ticks() - start < 300 {
        ui_yield();
        if let Some(n) = nic.receive(&mut buf) {
            if let Some(IpPacket::Tcp {
                src_ip,
                src_port,
                dst_port,
                seq: their_seq,
                flags,
                ..
            }) = parse_frame(nic, &buf[..n])
            {
                if src_ip == remote_ip && src_port == remote_port && dst_port == local_port {
                    if flags & 0x02 != 0 && flags & 0x10 != 0 {
                        conn.ack = their_seq.wrapping_add(1);
                        conn.state = ConnState::Established;
                        tcp_send(nic, &conn, conn.seq, conn.ack, 0x10, &[]);
                        return Some(conn);
                    }
                    if flags & 0x04 != 0 {
                        return None; // RST
                    }
                }
            }
        }
        core::hint::spin_loop();
    }
    None
}

/// Send application data on an established connection (PSH|ACK).
fn tcp_send_data(nic: &mut Nic, conn: &mut TcpConn, data: &[u8]) -> bool {
    if !tcp_send(nic, conn, conn.seq, conn.ack, 0x18, data) {
        return false;
    }
    conn.seq = conn.seq.wrapping_add(data.len() as u32);
    true
}

/// Read until the peer closes (FIN) or the connection goes idle, appending
/// in-order data to `out`. Returns `true` if the peer sent FIN.
fn tcp_read_all(nic: &mut Nic, conn: &mut TcpConn, out: &mut Vec<u8>) -> bool {
    let start = crate::interrupts::ticks();
    let mut last_data = start;
    let mut buf = [0u8; MAX_FRAME];
    loop {
        ui_yield();
        if crate::interrupts::ticks() - last_data > 200 {
            break; // ~2s with no data
        }
        if let Some(n) = nic.receive(&mut buf) {
            if let Some(IpPacket::Tcp {
                src_ip,
                src_port,
                dst_port,
                seq,
                flags,
                data,
                ..
            }) = parse_frame(nic, &buf[..n])
            {
                if src_ip == conn.remote_ip && src_port == conn.remote_port && dst_port == conn.local_port {
                    // In-order data: buffer it and ACK.
                    if seq == conn.ack && !data.is_empty() {
                        out.extend_from_slice(data);
                        conn.ack = seq.wrapping_add(data.len() as u32);
                        tcp_send(nic, conn, conn.seq, conn.ack, 0x10, &[]);
                        last_data = crate::interrupts::ticks();
                        if out.len() >= MAX_HTTP_RESPONSE {
                            break;
                        }
                    }
                    if flags & 0x01 != 0 {
                        // FIN: ACK it and send our own FIN.
                        conn.ack = conn.ack.wrapping_add(1);
                        conn.state = ConnState::FinSent;
                        tcp_send(nic, conn, conn.seq, conn.ack, 0x11, &[]);
                        return true;
                    }
                    if flags & 0x04 != 0 {
                        break; // RST
                    }
                }
            }
        }
        core::hint::spin_loop();
    }
    false
}

// ── TCP stream (buffered byte pipe over one connection) ───────────────────────

/// A buffered byte stream over an established TCP connection, used by both the
/// plain HTTP and TLS (handshake + records) paths. Owns the bytes read from the
/// wire that haven't been consumed by the caller yet, so record/handshake
/// framing can span TCP segments freely.
pub struct TcpStream<'a> {
    nic: &'a mut Nic,
    conn: &'a mut TcpConn,
    pending: Vec<u8>,
}

impl TcpStream<'_> {
    /// Send application bytes (PSH|ACK).
    pub fn send(&mut self, data: &[u8]) -> bool {
        tcp_send_data(self.nic, self.conn, data)
    }

    /// Read exactly `want` bytes, accumulating from the pending buffer and the
    /// wire, or `None` if the peer closes or `timeout_ticks` elapses first.
    pub fn read_exact(&mut self, want: usize, timeout_ticks: u64) -> Option<Vec<u8>> {
        let start = crate::interrupts::ticks();
        let mut buf = [0u8; MAX_FRAME];
        while self.pending.len() < want {
            if crate::interrupts::ticks().saturating_sub(start) > timeout_ticks {
                return None;
            }
            ui_yield();
            if let Some(n) = self.nic.receive(&mut buf) {
                if let Some(IpPacket::Tcp {
                    src_ip,
                    src_port,
                    dst_port,
                    seq,
                    flags,
                    data,
                    ..
                }) = parse_frame(self.nic, &buf[..n])
                {
                    if src_ip == self.conn.remote_ip
                        && src_port == self.conn.remote_port
                        && dst_port == self.conn.local_port
                    {
                        // In-order data: buffer it and ACK.
                        if seq == self.conn.ack && !data.is_empty() {
                            self.pending.extend_from_slice(data);
                            self.conn.ack = seq.wrapping_add(data.len() as u32);
                            tcp_send(self.nic, self.conn, self.conn.seq, self.conn.ack, 0x10, &[]);
                        }
                        if flags & 0x01 != 0 {
                            // FIN: ACK it; no more data is coming.
                            self.conn.ack = self.conn.ack.wrapping_add(1);
                            self.conn.state = ConnState::FinSent;
                            tcp_send(self.nic, self.conn, self.conn.seq, self.conn.ack, 0x11, &[]);
                            if self.pending.len() < want {
                                return None;
                            }
                        }
                        if flags & 0x04 != 0 {
                            return None; // RST
                        }
                    }
                }
            }
            core::hint::spin_loop();
        }
        let out: Vec<u8> = self.pending.drain(..want).collect();
        Some(out)
    }

    /// Read until the peer closes or the stream goes idle for `idle_ticks`,
    /// appending decoded bytes to `out`. Returns `true` if the peer sent FIN.
    #[allow(dead_code)] // kept for the plain-HTTP path's future use
    pub fn read_all(&mut self, out: &mut Vec<u8>, idle_ticks: u64) -> bool {
        let start = crate::interrupts::ticks();
        let mut last_data = start;
        let mut buf = [0u8; MAX_FRAME];
        loop {
            if crate::interrupts::ticks().saturating_sub(last_data) > idle_ticks {
                break; // idle: assume the response is complete
            }
            ui_yield();
            if let Some(n) = self.nic.receive(&mut buf) {
                if let Some(IpPacket::Tcp {
                    src_ip,
                    src_port,
                    dst_port,
                    seq,
                    flags,
                    data,
                    ..
                }) = parse_frame(self.nic, &buf[..n])
                {
                    if src_ip == self.conn.remote_ip
                        && src_port == self.conn.remote_port
                        && dst_port == self.conn.local_port
                    {
                        if seq == self.conn.ack && !data.is_empty() {
                            self.pending.extend_from_slice(data);
                            self.conn.ack = seq.wrapping_add(data.len() as u32);
                            tcp_send(self.nic, self.conn, self.conn.seq, self.conn.ack, 0x10, &[]);
                            last_data = crate::interrupts::ticks();
                        }
                        if flags & 0x01 != 0 {
                            self.conn.ack = self.conn.ack.wrapping_add(1);
                            self.conn.state = ConnState::FinSent;
                            tcp_send(self.nic, self.conn, self.conn.seq, self.conn.ack, 0x11, &[]);
                            return true;
                        }
                        if flags & 0x04 != 0 {
                            return false; // RST
                        }
                    }
                }
            }
            core::hint::spin_loop();
        }
        // Drain whatever was buffered into `out`.
        if !self.pending.is_empty() {
            out.extend_from_slice(&self.pending);
            self.pending.clear();
        }
        false
    }
}

// ── HTTP ──────────────────────────────────────────────────────────────────────

/// User-Agent sent on every request. A modern desktop Chrome string is used:
/// the previous Lynx/2.9 agent made Google serve a tiny "Update your browser"
/// wall page instead of its homepage (Google blocks text-browser agents), so
/// `google.com` rendered as a nearly-blank page. Pages that come back larger
/// than the DOM cap are rendered by the raw-text fallback path, which handles
/// them well; DuckDuckGo's `/html/` search endpoint serves plain HTML to any
/// agent.
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// Fetch a URL and return the raw response body, or `None` on failure.
pub fn http_get(host: &str, port: u16, path: &str) -> Option<Vec<u8>> {
    let mut guard = NIC.lock();
    let nic = guard.as_mut()?;

    let ip = dns_resolve(nic, host)?;
    crate::serial_println!("[net] DNS {} -> {}", host, fmt_ip(ip));

    let mut conn = tcp_connect(nic, ip, port)?;
    let host_header = if port == HTTP_PORT {
        host.to_string()
    } else {
        alloc::format!("{}:{}", host, port)
    };
    let request = alloc::format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: text/html,application/xhtml+xml\r\nAccept-Encoding: identity\r\nUser-Agent: {}\r\n\r\n",
        path,
        host_header,
        USER_AGENT
    );
    if !tcp_send_data(nic, &mut conn, request.as_bytes()) {
        return None;
    }
    let mut body = Vec::new();
    tcp_read_all(nic, &mut conn, &mut body);
    Some(body)
}

/// Fetch a URL over TLS (default port 443): TCP connect → TLS handshake →
/// HTTP GET inside the encrypted stream. Returns the raw response bytes.
pub fn https_get(host: &str, port: u16, path: &str) -> Option<Vec<u8>> {
    let mut guard = NIC.lock();
    let nic = guard.as_mut()?;

    let ip = dns_resolve(nic, host)?;
    crate::serial_println!("[net] DNS {} -> {}", host, fmt_ip(ip));

    let mut conn = tcp_connect(nic, ip, port)?;
    let mut stream = TcpStream {
        nic,
        conn: &mut conn,
        pending: Vec::new(),
    };
    let mut tls = crate::tls::tls_connect(&mut stream, host)?;
    let host_header = if port == 443 {
        host.to_string()
    } else {
        alloc::format!("{}:{}", host, port)
    };
    let request = alloc::format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: text/html,application/xhtml+xml\r\nAccept-Encoding: identity\r\nUser-Agent: {}\r\n\r\n",
        path,
        host_header,
        USER_AGENT
    );
    if !crate::tls::tls_send(&mut stream, &mut tls, request.as_bytes()) {
        return None;
    }
    let mut body = Vec::new();
    crate::tls::tls_read_all(&mut stream, &mut tls, &mut body);
    Some(body)
}

/// A fetched page: HTTP status code + decoded HTML body.
pub struct Page {
    pub status: u16,
    pub html: String,
}

/// Fetch a URL (full URL or bare host) and return the decoded HTML page.
///
/// Follows up to [`MAX_REDIRECTS`] HTTP redirects (3xx + `Location` header),
/// resolving both absolute and relative locations. HTTPS URLs are fetched as
/// plain HTTP (no TLS), which is good enough for servers that still answer on
/// port 80.
pub fn fetch_page(url: &str) -> Option<Page> {
    const MAX_REDIRECTS: usize = 5;
    let mut url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let (https, host, port, path) = parse_url(&url)?;
        let host_for_log = if port == HTTP_PORT {
            host.clone()
        } else {
            alloc::format!("{}:{}", host, port)
        };
        crate::serial_println!("[net] GET {}://{}{}", if https { "https" } else { "http" }, host_for_log, path);
        let raw = if https {
            https_get(&host, port, &path)?
        } else {
            http_get(&host, port, &path)?
        };
        let (status, headers, body) = parse_http_response(&raw)?;
        if (300..400).contains(&status) {
            match extract_header(&headers, "location") {
                Some(loc) => {
                    let next = resolve_url(&url, loc);
                    crate::serial_println!("[net] HTTP {} redirect -> {}", status, next);
                    url = next;
                    continue;
                }
                None => {
                    // 3xx with no Location — hand the body back as-is.
                    let html = String::from_utf8_lossy(&body).into_owned();
                    return Some(Page { status, html });
                }
            }
        }
        if let Some(encoding) = extract_header(&headers, "content-encoding") {
            if !encoding.eq_ignore_ascii_case(b"identity") {
                crate::serial_println!(
                    "[net] unsupported Content-Encoding: {}",
                    core::str::from_utf8(encoding).unwrap_or("binary")
                );
                return None;
            }
        }
        let html = String::from_utf8_lossy(&body).into_owned();
        crate::serial_println!("[net] HTTP {}: {} bytes of HTML", status, body.len());
        return Some(Page { status, html });
    }
    crate::serial_println!("[net] too many redirects");
    None
}

/// Split a URL into `(is_https, host, port, path)`. Accepts `http://` or
/// `https://` (which is fetched over real TLS on port 443) or a bare host
/// (plain HTTP), with an optional `:port` on the host (defaults to 80/443
/// by scheme).
fn parse_url(url: &str) -> Option<(bool, String, u16, String)> {
    let mut rest = url.trim();
    let mut https = false;
    if let Some(s) = rest.strip_prefix("http://") {
        rest = s;
    } else if let Some(s) = rest.strip_prefix("https://") {
        rest = s;
        https = true;
    }
    if rest.is_empty() {
        return None;
    }
    // The path may begin with `/`, `?`, or `#`. Keep the query string intact.
    let split = rest.find(|c| c == '/' || c == '?' || c == '#');
    let (authority, raw_path) = match split {
        Some(i) => {
            if i == 0 {
                return None;
            }
            (&rest[..i], &rest[i..])
        }
        None => (rest, "/"),
    };
    let path = if raw_path.starts_with('/') {
        raw_path.to_string()
    } else {
        alloc::format!("/{}", raw_path)
    };
    let default_port = if https { 443 } else { HTTP_PORT };
    let (host, port) = match authority.rfind(':') {
        // `host:port` — parse the numeric port.
        Some(i) if !authority[i + 1..].is_empty() => {
            let port: u16 = authority[i + 1..].parse().ok()?;
            (&authority[..i], port)
        }
        _ => (authority, default_port),
    };
    if host.is_empty() {
        return None;
    }
    Some((https, host.to_string(), port, path))
}

/// Parse an HTTP response: return `(status, headers, decoded_body)` with
/// `Transfer-Encoding: chunked` framing removed.
fn parse_http_response(raw: &[u8]) -> Option<(u16, Vec<u8>, Vec<u8>)> {
    if !raw.starts_with(b"HTTP/") {
        return None;
    }
    let sp1 = raw.iter().position(|&b| b == b' ')?;
    let sp2 = sp1 + 1 + raw[sp1 + 1..].iter().position(|&b| b == b' ')?;
    let status: u16 = core::str::from_utf8(&raw[sp1 + 1..sp2]).ok()?.parse().ok()?;

    let mut body_start = None;
    for i in 0..raw.len().saturating_sub(3) {
        if &raw[i..i + 4] == b"\r\n\r\n" {
            body_start = Some(i + 4);
            break;
        }
    }
    let body_start = body_start?;
    let headers = raw[..body_start].to_vec();
    let body = &raw[body_start..];
    let decoded = if is_chunked(&headers) {
        decode_chunked(body)
    } else {
        body.to_vec()
    };
    Some((status, headers, decoded))
}

/// Extract a header value (case-insensitive name, trimmed whitespace) from a
/// raw header block. Returns the value bytes or `None`.
fn extract_header<'a>(headers: &'a [u8], name: &str) -> Option<&'a [u8]> {
    let mut pos = 0;
    while pos < headers.len() {
        let line_end = match find_crlf(headers, pos) {
            Some(e) => e,
            None => headers.len(),
        };
        let line = &headers[pos..line_end];
        if let Some(colon) = line.iter().position(|&b| b == b':') {
            let hname = &line[..colon];
            if hname.eq_ignore_ascii_case(name.as_bytes()) {
                let mut val = &line[colon + 1..];
                while val.first() == Some(&b' ') || val.first() == Some(&b'\t') {
                    val = &val[1..];
                }
                return Some(val);
            }
        }
        if line_end == headers.len() {
            break;
        }
        pos = line_end + 2;
    }
    None
}

/// Resolve a possibly-relative URL (a redirect `Location` or a form
/// `action`) against `base`. Public wrapper for the byte-based helper.
pub fn resolve_url_str(base: &str, location: &str) -> String {
    resolve_url(base, location.as_bytes())
}

/// Resolve a possibly-relative `Location` value against the current URL.
fn resolve_url(base: &str, location: &[u8]) -> String {
    let loc = String::from_utf8_lossy(location).into_owned();
    let loc = loc.trim();
    // An empty form action means the current document URL (HTML standard).
    if loc.is_empty() {
        return base.to_string();
    }
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return loc.to_string();
    }
    let (https, host, port, base_path) =
        parse_url(base).unwrap_or((false, String::new(), 80, String::from("/")));
    if host.is_empty() {
        return loc.to_string();
    }
    let scheme = if https { "https" } else { "http" };
    let default_port = if https { 443 } else { HTTP_PORT };
    let authority = if port == default_port {
        host.clone()
    } else {
        alloc::format!("{}:{}", host, port)
    };
    if loc.starts_with("//") {
        // Protocol-relative: reuse the base scheme and keep the rest.
        return alloc::format!("{}:{}", scheme, loc);
    }
    if loc.starts_with('#') {
        let path = base_path.split('#').next().unwrap_or("/");
        return alloc::format!("{}://{}{}{}", scheme, authority, path, loc);
    }
    if loc.starts_with('?') {
        let path = base_path.split('?').next().unwrap_or("/");
        return alloc::format!("{}://{}{}{}", scheme, authority, path, loc);
    }
    if loc.starts_with('/') {
        return alloc::format!("{}://{}{}", scheme, authority, loc);
    }
    // Resolve a relative path against the current document directory.
    let path_without_query = base_path.split(['?', '#']).next().unwrap_or("/");
    let dir = match path_without_query.rfind('/') {
        Some(i) => &path_without_query[..i + 1],
        None => "/",
    };
    alloc::format!("{}://{}{}{}", scheme, authority, dir, loc)
}

/// Whether a response declares `Transfer-Encoding: chunked` (case-insensitive).
fn is_chunked(headers: &[u8]) -> bool {
    let lower: Vec<u8> = headers.iter().map(|b| b.to_ascii_lowercase()).collect();
    let text = core::str::from_utf8(&lower).unwrap_or("");
    if let Some(pos) = text.find("transfer-encoding") {
        if let Some(colon) = text[pos..].find(':') {
            return text[pos + colon + 1..].contains("chunked");
        }
    }
    false
}

/// Decode a chunked-transfer-encoded body into its raw bytes.
fn decode_chunked(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < body.len() {
        let Some(line_end) = find_crlf(body, pos) else {
            break;
        };
        let size_str = core::str::from_utf8(&body[pos..line_end]).unwrap_or("");
        let size_str = size_str.split(';').next().unwrap_or("").trim(); // ignore extensions
        let Ok(size) = usize::from_str_radix(size_str, 16) else {
            break;
        };
        pos = line_end + 2;
        if size == 0 {
            break; // last chunk (trailing headers ignored)
        }
        if pos + size > body.len() {
            break;
        }
        out.extend_from_slice(&body[pos..pos + size]);
        pos += size;
        if pos + 2 <= body.len() && body[pos] == b'\r' && body[pos + 1] == b'\n' {
            pos += 2;
        }
    }
    out
}

fn find_crlf(data: &[u8], start: usize) -> Option<usize> {
    for i in start..data.len().saturating_sub(1) {
        if data[i] == b'\r' && data[i + 1] == b'\n' {
            return Some(i);
        }
    }
    None
}

/// Exercise the DNS→TCP→TLS→HTTP→decode path against `url`.
///
/// Debug utility: the browser drives fetches now, but this is the fastest
/// way to exercise the full stack (including https/TLS) without the GUI.
#[allow(dead_code)]
pub fn self_test_url(url: &str) {
    crate::serial_println!("[net] self-test: fetching {} ...", url);
    match fetch_page(url) {
        Some(page) => {
            crate::serial_println!("[net] HTTP {}: {} bytes of HTML", page.status, page.html.len());
            let mut head = String::new();
            for c in page.html.chars().take(300) {
                head.push(if c.is_ascii_graphic() || c == '\n' || c == '\r' || c == ' ' {
                    c
                } else {
                    '.'
                });
            }
            crate::serial_println!("[net] ---\n{}\n[net] ---", head);
        }
        None => crate::serial_println!("[net] HTTP fetch failed"),
    }
}

/// Exercise both the plain-HTTP and TLS paths against well-known hosts.
#[allow(dead_code)] // retained as a debug utility; the browser drives fetches now
pub fn self_test() {
    self_test_url("http://example.com/");
    self_test_url("https://example.com/");
}

// ── DHCP packet construction ──────────────────────────────────────────────────

/// The fixed BOOTP/DHCP header (through the magic cookie, no options).
fn dhcp_header(mac: [u8; 6], xid: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(300);
    p.push(1); // op: BOOTREQUEST
    p.push(1); // htype: ethernet
    p.push(6); // hlen
    p.push(0); // hops
    p.extend_from_slice(&xid.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes()); // secs
    p.extend_from_slice(&0x8000u16.to_be_bytes()); // flags: broadcast
    p.extend_from_slice(&[0; 4]); // ciaddr
    p.extend_from_slice(&[0; 4]); // yiaddr
    p.extend_from_slice(&[0; 4]); // siaddr
    p.extend_from_slice(&[0; 4]); // giaddr
    p.extend_from_slice(&mac);
    p.extend_from_slice(&[0; 10]); // chaddr pad to 16 bytes
    p.extend_from_slice(&[0; 64]); // sname
    p.extend_from_slice(&[0; 128]); // file
    p.extend_from_slice(&[0x63, 0x82, 0x53, 0x63]); // magic cookie
    p
}

fn dhcp_discover(mac: [u8; 6], xid: u32) -> Vec<u8> {
    let mut p = dhcp_header(mac, xid);
    p.extend_from_slice(&[53, 1, 1]); // DHCPDISCOVER
    p.extend_from_slice(&[55, 3, 1, 3, 6]); // request subnet, router, dns
    p.push(255); // end
    while p.len() < 300 {
        p.push(0);
    }
    p
}

fn dhcp_request(mac: [u8; 6], xid: u32, ip: Ip, server: Ip) -> Vec<u8> {
    let mut p = dhcp_header(mac, xid);
    p.extend_from_slice(&[53, 1, 3]); // DHCPREQUEST
    p.extend_from_slice(&[50, 4, ip[0], ip[1], ip[2], ip[3]]); // requested IP
    p.extend_from_slice(&[54, 4, server[0], server[1], server[2], server[3]]); // server id
    p.extend_from_slice(&[55, 3, 1, 3, 6]);
    p.push(255); // end
    while p.len() < 300 {
        p.push(0);
    }
    p
}

// ── DHCP receive / parse ──────────────────────────────────────────────────────

/// Poll the NIC until a DHCP reply of type `want` arrives, or timeout.
fn dhcp_wait(nic: &mut Nic, xid: u32, want: u8, timeout_ticks: u64) -> Option<Lease> {
    let start = crate::interrupts::ticks();
    let mut buf = [0u8; MAX_FRAME];
    while crate::interrupts::ticks() - start < timeout_ticks {
        if let Some(n) = nic.receive(&mut buf) {
            if let Some(lease) = parse_dhcp(&buf[..n], xid) {
                if lease.msg == want {
                    return Some(lease);
                }
            }
        }
        core::hint::spin_loop();
    }
    None
}

/// Parse a DHCP BOOTREPLY out of an Ethernet frame, returning the lease.
fn parse_dhcp(frame: &[u8], xid: u32) -> Option<Lease> {
    if frame.len() < 14 + 20 + 8 + 240 {
        return None;
    }
    if u16::from_be_bytes([frame[12], frame[13]]) != ETHERTYPE_IPV4 {
        return None;
    }

    let ip = &frame[14..];
    if ip[0] >> 4 != 4 {
        return None;
    }
    let ihl = (ip[0] & 0x0F) as usize * 4;
    if ip[9] != IP_PROTO_UDP {
        return None;
    }
    let total_len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
    if total_len < ihl + 8 || total_len > ip.len() {
        return None;
    }

    let udp = &ip[ihl..total_len];
    // DHCP replies come *from* the server port to the client port.
    if u16::from_be_bytes([udp[0], udp[1]]) != DHCP_PORT_SERVER
        || u16::from_be_bytes([udp[2], udp[3]]) != DHCP_PORT_CLIENT
    {
        return None;
    }

    let dhcp = &udp[8..];
    if dhcp.len() < 240 || dhcp[0] != 2 {
        return None; // op must be BOOTREPLY
    }
    let rx_xid = u32::from_be_bytes([dhcp[4], dhcp[5], dhcp[6], dhcp[7]]);
    if rx_xid != xid {
        return None;
    }

    let mut lease = Lease {
        msg: 0,
        ip: [dhcp[16], dhcp[17], dhcp[18], dhcp[19]],
        server: [0; 4],
        subnet: [0; 4],
        router: [0; 4],
        dns: [0; 4],
    };

    let mut i = 240usize;
    while i + 1 < dhcp.len() {
        let code = dhcp[i];
        if code == 255 {
            break;
        }
        if code == 0 {
            i += 1;
            continue;
        }
        let olen = dhcp[i + 1] as usize;
        if i + 2 + olen > dhcp.len() {
            break;
        }
        let val = &dhcp[i + 2..i + 2 + olen];
        match code {
            53 if olen >= 1 => lease.msg = val[0],
            54 if olen >= 4 => lease.server = [val[0], val[1], val[2], val[3]],
            1 if olen >= 4 => lease.subnet = [val[0], val[1], val[2], val[3]],
            3 if olen >= 4 => lease.router = [val[0], val[1], val[2], val[3]],
            6 if olen >= 4 => lease.dns = [val[0], val[1], val[2], val[3]],
            _ => {}
        }
        i += 2 + olen;
    }
    Some(lease)
}
