//! Kernel side of the container transparent proxy: cgroup eBPF programs,
//! assembled here instruction by instruction and loaded with raw `bpf(2)`
//! calls, so the helper stays a dependency-free static binary (no clang,
//! nightly Rust or `bpf-linker` in the build, no BTF/CO-RE at run time). The
//! programs only touch the stable UAPI contexts `struct bpf_sock_addr` and
//! `struct bpf_sock_ops` at fixed offsets.
//!
//! Programs, attached through `bpf_link`s to the cgroup v2 root, so they
//! detach by themselves when the helper exits for any reason:
//!
//! - `connect4/6`, `sendmsg4/6`: for sockets outside the helper's network
//!   namespace (containers),
//!   - DNS (port 53, not to `127.0.0.0/8`, so Docker's embedded resolver
//!     keeps working) is sent to the helper's DNS server;
//!   - TCP to the fake-IP range, or to an address an IP rule (or the
//!     default action) proxies, is sent to the helper's relay;
//!   - UDP to the fake-IP range is refused, so QUIC falls back to TCP;
//!   - IP rules with `REJECT` refuse the connection.
//!
//!   In the helper's own (host) namespace only two things are touched:
//!   DNS sent by `dockerd`, because Docker's embedded resolver (`127.0.0.11`
//!   in containers on user-defined networks) forwards queries from the host
//!   namespace when the upstream server is local to the host, as WSL's
//!   `10.255.255.254` is; and TCP to the fake-IP range, which only means
//!   something to the relay. Everything else on the host stays untouched.
//!
//!   The original destination is stored per socket cookie. IPv6 sockets are
//!   only handled for IPv4-mapped addresses (dual-stack clients such as Java).
//! - `sock_ops` (`TCP_CONNECT_CB`, after the source port is chosen): copies
//!   the original destination to a table keyed by the client's source
//!   address, which the relay reads when it accepts the connection.
//! - `recvmsg4/6`: DNS replies appear to come from the server the client
//!   asked (resolvers such as musl check this).

use std::{
    ffi::c_void,
    fs::File,
    io,
    net::Ipv4Addr,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        raw::{c_int, c_long},
    },
};

extern "C" {
    fn syscall(number: c_long, ...) -> c_long;
    fn getsockopt(
        socket: c_int,
        level: c_int,
        name: c_int,
        value: *mut c_void,
        length: *mut u32,
    ) -> c_int;
}

#[cfg(target_arch = "x86_64")]
const SYS_BPF: c_long = 321;
#[cfg(target_arch = "aarch64")]
const SYS_BPF: c_long = 280;

const BPF_MAP_CREATE: c_long = 0;
const BPF_MAP_LOOKUP_ELEM: c_long = 1;
const BPF_MAP_UPDATE_ELEM: c_long = 2;
const BPF_MAP_DELETE_ELEM: c_long = 3;
const BPF_PROG_LOAD: c_long = 5;
const BPF_LINK_CREATE: c_long = 28;

const MAP_ARRAY: u32 = 2;
const MAP_LRU_HASH: u32 = 9;
const MAP_LPM_TRIE: u32 = 11;
const F_NO_PREALLOC: u32 = 1;

const PROG_SOCK_OPS: u32 = 13;
const PROG_CGROUP_SOCK_ADDR: u32 = 18;

const ATTACH_SOCK_OPS: u32 = 3;
const ATTACH_INET4_CONNECT: u32 = 10;
const ATTACH_INET6_CONNECT: u32 = 11;
const ATTACH_UDP4_SENDMSG: u32 = 14;
const ATTACH_UDP6_SENDMSG: u32 = 15;
const ATTACH_UDP4_RECVMSG: u32 = 19;
const ATTACH_UDP6_RECVMSG: u32 = 20;

const SOL_SOCKET: c_int = 1;
const SO_NETNS_COOKIE: c_int = 71;

/// Size of `union bpf_attr` passed to the kernel (unused tail stays zero).
const ATTR_SIZE: usize = 128;

fn bpf(command: c_long, attr: &mut [u8; ATTR_SIZE]) -> io::Result<c_long> {
    // SAFETY: `attr` is a valid, writable buffer of ATTR_SIZE bytes for the
    // duration of the call; pointers inside it refer to live buffers.
    let result = unsafe { syscall(SYS_BPF, command, attr.as_mut_ptr(), ATTR_SIZE as u32) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn put_u32(attr: &mut [u8], offset: usize, value: u32) {
    attr[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
}

fn put_u64(attr: &mut [u8], offset: usize, value: u64) {
    attr[offset..offset + 8].copy_from_slice(&value.to_ne_bytes());
}

fn owned(fd: c_long) -> OwnedFd {
    // SAFETY: the kernel just returned this new descriptor to us.
    unsafe { OwnedFd::from_raw_fd(fd as RawFd) }
}

/// A BPF map owned by this process.
pub struct Map {
    fd: OwnedFd,
    key_size: usize,
    value_size: usize,
}

impl Map {
    fn create(
        kind: u32,
        key_size: usize,
        value_size: usize,
        entries: u32,
        flags: u32,
    ) -> io::Result<Self> {
        let mut attr = [0u8; ATTR_SIZE];
        put_u32(&mut attr, 0, kind);
        put_u32(&mut attr, 4, key_size as u32);
        put_u32(&mut attr, 8, value_size as u32);
        put_u32(&mut attr, 12, entries);
        put_u32(&mut attr, 16, flags);
        let fd = bpf(BPF_MAP_CREATE, &mut attr)?;
        Ok(Self {
            fd: owned(fd),
            key_size,
            value_size,
        })
    }

    fn raw(&self) -> i32 {
        self.fd.as_raw_fd()
    }

    fn elem_attr(&self, key: &[u8]) -> [u8; ATTR_SIZE] {
        assert_eq!(key.len(), self.key_size, "BPF map key size");
        let mut attr = [0u8; ATTR_SIZE];
        put_u32(&mut attr, 0, self.raw() as u32);
        put_u64(&mut attr, 8, key.as_ptr() as u64);
        attr
    }

    pub fn update(&self, key: &[u8], value: &[u8]) -> io::Result<()> {
        assert_eq!(value.len(), self.value_size, "BPF map value size");
        let mut attr = self.elem_attr(key);
        put_u64(&mut attr, 16, value.as_ptr() as u64);
        bpf(BPF_MAP_UPDATE_ELEM, &mut attr).map(drop)
    }

    pub fn lookup(&self, key: &[u8]) -> Option<Vec<u8>> {
        let mut value = vec![0u8; self.value_size];
        let mut attr = self.elem_attr(key);
        put_u64(&mut attr, 16, value.as_mut_ptr() as u64);
        bpf(BPF_MAP_LOOKUP_ELEM, &mut attr).ok().map(|_| value)
    }

    pub fn delete(&self, key: &[u8]) {
        let mut attr = self.elem_attr(key);
        let _ = bpf(BPF_MAP_DELETE_ELEM, &mut attr);
    }
}

/// Bits of [`Config::flags`].
pub const FLAG_ENABLED: u32 = 1;
pub const FLAG_DEFAULT_PROXY: u32 = 2;
pub const FLAG_DNS: u32 = 4;

/// Value of the single `CONFIG` array entry. Addresses and ports are kept
/// in the form the programs load them from the socket context (network
/// byte order in memory), so the programs compare them directly.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub flags: u32,
    pub relay_ip: Ipv4Addr,
    pub relay_port: u16,
    pub dns_port: u16,
    pub host_netns: u64,
    pub fake_net: Ipv4Addr,
    pub fake_prefix: u8,
}

const CONFIG_SIZE: usize = 32;
// Field offsets inside the CONFIG value.
const CFG_FLAGS: i16 = 0;
const CFG_RELAY_IP: i16 = 4;
const CFG_RELAY_PORT: i16 = 8;
const CFG_DNS_PORT: i16 = 12;
const CFG_NETNS: i16 = 16;
const CFG_FAKE_NET: i16 = 24;
const CFG_FAKE_MASK: i16 = 28;

/// An IPv4 address as a 32-bit load from memory sees it.
pub fn ip_word(ip: Ipv4Addr) -> u32 {
    u32::from_ne_bytes(ip.octets())
}

/// A port as a 32-bit load of `user_port` sees it.
pub fn port_word(port: u16) -> u32 {
    u32::from(port.to_be())
}

impl Config {
    fn encode(&self) -> [u8; CONFIG_SIZE] {
        let mask = if self.fake_prefix == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(self.fake_prefix))
        };
        let mut value = [0u8; CONFIG_SIZE];
        put_u32(&mut value, CFG_FLAGS as usize, self.flags);
        put_u32(&mut value, CFG_RELAY_IP as usize, ip_word(self.relay_ip));
        put_u32(
            &mut value,
            CFG_RELAY_PORT as usize,
            port_word(self.relay_port),
        );
        put_u32(&mut value, CFG_DNS_PORT as usize, port_word(self.dns_port));
        put_u64(&mut value, CFG_NETNS as usize, self.host_netns);
        put_u32(&mut value, CFG_FAKE_NET as usize, ip_word(self.fake_net));
        put_u32(
            &mut value,
            CFG_FAKE_MASK as usize,
            ip_word(Ipv4Addr::from(mask)),
        );
        value
    }
}

// ---------------------------------------------------------------------------
// A tiny eBPF assembler.

const R0: u8 = 0;
const R1: u8 = 1;
const R2: u8 = 2;
const R3: u8 = 3;
const R4: u8 = 4;
const R6: u8 = 6;
const R7: u8 = 7;
const R8: u8 = 8;
const R9: u8 = 9;
const FP: u8 = 10;

const HELPER_MAP_LOOKUP: i32 = 1;
const HELPER_MAP_UPDATE: i32 = 2;
const HELPER_CURRENT_COMM: i32 = 16;
const HELPER_SOCKET_COOKIE: i32 = 46;
const HELPER_NETNS_COOKIE: i32 = 122;

const PSEUDO_MAP_FD: u8 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Label(usize);

#[derive(Default)]
struct Asm {
    code: Vec<[u8; 8]>,
    labels: Vec<Option<usize>>,
    fixups: Vec<(usize, Label)>,
}

impl Asm {
    fn raw(&mut self, op: u8, dst: u8, src: u8, off: i16, imm: i32) {
        let mut insn = [0u8; 8];
        insn[0] = op;
        insn[1] = (src << 4) | (dst & 0x0f);
        insn[2..4].copy_from_slice(&off.to_le_bytes());
        insn[4..8].copy_from_slice(&imm.to_le_bytes());
        // Instruction fields are in host order like everything else.
        if cfg!(target_endian = "big") {
            insn[1] = (dst << 4) | (src & 0x0f);
            insn[2..4].copy_from_slice(&off.to_be_bytes());
            insn[4..8].copy_from_slice(&imm.to_be_bytes());
        }
        self.code.push(insn);
    }

    fn label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() - 1)
    }

    fn bind(&mut self, label: Label) {
        self.labels[label.0] = Some(self.code.len());
    }

    fn jump(&mut self, op: u8, dst: u8, src: u8, imm: i32, target: Label) {
        self.fixups.push((self.code.len(), target));
        self.raw(op, dst, src, 0, imm);
    }

    // ALU
    fn mov64(&mut self, dst: u8, src: u8) {
        self.raw(0xbf, dst, src, 0, 0);
    }
    fn mov64_imm(&mut self, dst: u8, imm: i32) {
        self.raw(0xb7, dst, 0, 0, imm);
    }
    fn mov32(&mut self, dst: u8, src: u8) {
        self.raw(0xbc, dst, src, 0, 0);
    }
    fn add64_imm(&mut self, dst: u8, imm: i32) {
        self.raw(0x07, dst, 0, 0, imm);
    }
    fn and32_imm(&mut self, dst: u8, imm: u32) {
        self.raw(0x54, dst, 0, 0, imm as i32);
    }
    fn and32(&mut self, dst: u8, src: u8) {
        self.raw(0x5c, dst, src, 0, 0);
    }
    // Memory
    fn ldx_w(&mut self, dst: u8, src: u8, off: i16) {
        self.raw(0x61, dst, src, off, 0);
    }
    fn ldx_b(&mut self, dst: u8, src: u8, off: i16) {
        self.raw(0x71, dst, src, off, 0);
    }
    fn ldx_dw(&mut self, dst: u8, src: u8, off: i16) {
        self.raw(0x79, dst, src, off, 0);
    }
    fn stx_w(&mut self, dst: u8, off: i16, src: u8) {
        self.raw(0x63, dst, src, off, 0);
    }
    fn stx_dw(&mut self, dst: u8, off: i16, src: u8) {
        self.raw(0x7b, dst, src, off, 0);
    }
    fn st_w(&mut self, dst: u8, off: i16, imm: u32) {
        self.raw(0x62, dst, 0, off, imm as i32);
    }
    fn ld_map(&mut self, dst: u8, map: &Map) {
        self.raw(0x18, dst, PSEUDO_MAP_FD, 0, map.raw());
        self.raw(0x00, 0, 0, 0, 0);
    }
    fn ld_imm64(&mut self, dst: u8, value: u64) {
        self.raw(0x18, dst, 0, 0, value as u32 as i32);
        self.raw(0x00, 0, 0, 0, (value >> 32) as u32 as i32);
    }
    // Jumps
    fn ja(&mut self, target: Label) {
        self.jump(0x05, 0, 0, 0, target);
    }
    /// 64-bit `dst == imm`.
    fn jeq_imm(&mut self, dst: u8, imm: i32, target: Label) {
        self.jump(0x15, dst, 0, imm, target);
    }
    /// 64-bit `dst != src`.
    fn jne(&mut self, dst: u8, src: u8, target: Label) {
        self.jump(0x5d, dst, src, 0, target);
    }
    /// 64-bit `dst == src`.
    fn jeq(&mut self, dst: u8, src: u8, target: Label) {
        self.jump(0x1d, dst, src, 0, target);
    }
    /// 32-bit `dst == imm`.
    fn jeq32_imm(&mut self, dst: u8, imm: u32, target: Label) {
        self.jump(0x16, dst, 0, imm as i32, target);
    }
    /// 32-bit `dst != imm`.
    fn jne32_imm(&mut self, dst: u8, imm: u32, target: Label) {
        self.jump(0x56, dst, 0, imm as i32, target);
    }
    /// 32-bit `dst != src`.
    fn jne32(&mut self, dst: u8, src: u8, target: Label) {
        self.jump(0x5e, dst, src, 0, target);
    }
    fn call(&mut self, helper: i32) {
        self.raw(0x85, 0, 0, 0, helper);
    }
    fn exit(&mut self) {
        self.raw(0x95, 0, 0, 0, 0);
    }
    fn ret(&mut self, value: i32) {
        self.mov64_imm(R0, value);
        self.exit();
    }

    fn finish(mut self) -> Vec<u8> {
        for (at, label) in std::mem::take(&mut self.fixups) {
            let target = self.labels[label.0].expect("unbound BPF label");
            let offset = target as i64 - at as i64 - 1;
            let offset = i16::try_from(offset).expect("BPF jump out of range");
            let bytes = if cfg!(target_endian = "big") {
                offset.to_be_bytes()
            } else {
                offset.to_le_bytes()
            };
            self.code[at][2..4].copy_from_slice(&bytes);
        }
        self.code.concat()
    }
}

// `struct bpf_sock_addr` offsets.
const SA_USER_IP4: i16 = 4;
const SA_USER_IP6: i16 = 8;
const SA_USER_PORT: i16 = 24;
const SA_PROTOCOL: i16 = 36;
// `struct bpf_sock_ops` offsets.
const SO_OP: i16 = 0;
const SO_FAMILY: i16 = 20;
const SO_LOCAL_IP4: i16 = 28;
const SO_LOCAL_IP6: i16 = 48;
const SO_LOCAL_PORT: i16 = 68;

const SOCK_OPS_TCP_CONNECT_CB: u32 = 3;
const AF_INET: u32 = 2;
const AF_INET6: u32 = 10;
const IPPROTO_TCP: u32 = 6;
const IPPROTO_UDP: u32 = 17;

/// Kernel IP rule codes (see `rules::Action::kernel_code`).
const ACTION_PROXY: u32 = 2;
const ACTION_REJECT: u32 = 3;

struct Maps<'a> {
    config: &'a Map,
    ip_rules: &'a Map,
    orig: &'a Map,
    tuples: &'a Map,
}

/// Offset of the IPv4 address in `bpf_sock_addr` (the last word of an
/// IPv4-mapped IPv6 address for the `*6` hooks).
fn ip_offset(v6: bool) -> i16 {
    if v6 {
        SA_USER_IP6 + 12
    } else {
        SA_USER_IP4
    }
}

/// For `*6` hooks: jumps to `skip` unless the address is IPv4-mapped.
fn require_mapped(asm: &mut Asm, skip: Label) {
    asm.ldx_w(R2, R6, SA_USER_IP6);
    asm.jne32_imm(R2, 0, skip);
    asm.ldx_w(R2, R6, SA_USER_IP6 + 4);
    asm.jne32_imm(R2, 0, skip);
    asm.ldx_w(R2, R6, SA_USER_IP6 + 8);
    asm.jne32_imm(R2, u32::from_ne_bytes([0, 0, 0xff, 0xff]), skip);
}

/// `r7 = &CONFIG[0]`, or jumps to `skip`.
fn load_config(asm: &mut Asm, maps: &Maps, skip: Label) {
    asm.st_w(FP, -4, 0);
    asm.mov64(R2, FP);
    asm.add64_imm(R2, -4);
    asm.ld_map(R1, maps.config);
    asm.call(HELPER_MAP_LOOKUP);
    asm.jeq_imm(R0, 0, skip);
    asm.mov64(R7, R0);
}

/// `ORIG[cookie] = {r8 ip, r9 port}`.
fn record_original(asm: &mut Asm, maps: &Maps) {
    asm.mov64(R1, R6);
    asm.call(HELPER_SOCKET_COOKIE);
    asm.stx_dw(FP, -24, R0);
    asm.stx_w(FP, -32, R8);
    asm.stx_w(FP, -28, R9);
    asm.ld_map(R1, maps.orig);
    asm.mov64(R2, FP);
    asm.add64_imm(R2, -24);
    asm.mov64(R3, FP);
    asm.add64_imm(R3, -32);
    asm.mov64_imm(R4, 0);
    asm.call(HELPER_MAP_UPDATE);
}

/// Rewrites the destination to the relay address and the port at
/// `port_field` of the config, then allows.
fn redirect(asm: &mut Asm, v6: bool, port_field: i16) {
    asm.ldx_w(R1, R7, CFG_RELAY_IP);
    asm.stx_w(R6, ip_offset(v6), R1);
    asm.ldx_w(R1, R7, port_field);
    asm.stx_w(R6, SA_USER_PORT, R1);
    asm.ret(1);
}

/// `connect4/6` and `sendmsg4/6`.
fn outbound_program(maps: &Maps, v6: bool) -> Vec<u8> {
    let mut asm = Asm::default();
    let allow = asm.label();
    let reject = asm.label();
    let not_dns = asm.label();
    let not_fake = asm.label();
    let default = asm.label();
    let redirect_tcp = asm.label();
    let host = asm.label();
    let host_not_dns = asm.label();

    asm.mov64(R6, R1);
    if v6 {
        require_mapped(&mut asm, allow);
    }
    load_config(&mut asm, maps, allow);
    asm.ldx_w(R1, R7, CFG_FLAGS);
    asm.and32_imm(R1, FLAG_ENABLED);
    asm.jeq32_imm(R1, 0, allow);
    asm.ldx_w(R8, R6, ip_offset(v6));
    asm.ldx_w(R9, R6, SA_USER_PORT);
    // Containers below; the helper's own namespace at `host`.
    asm.mov64(R1, R6);
    asm.call(HELPER_NETNS_COOKIE);
    asm.ldx_dw(R1, R7, CFG_NETNS);
    asm.jeq(R0, R1, host);

    // DNS, except to the container's own loopback (Docker's 127.0.0.11).
    asm.jne32_imm(R9, port_word(53), not_dns);
    asm.mov32(R1, R8);
    asm.and32_imm(R1, u32::from_ne_bytes([0xff, 0, 0, 0]));
    asm.jeq32_imm(R1, u32::from_ne_bytes([127, 0, 0, 0]), allow);
    asm.ldx_w(R1, R7, CFG_FLAGS);
    asm.and32_imm(R1, FLAG_DNS);
    asm.jeq32_imm(R1, 0, not_dns);
    record_original(&mut asm, maps);
    redirect(&mut asm, v6, CFG_DNS_PORT);

    asm.bind(not_dns);
    asm.ldx_w(R1, R7, CFG_FAKE_MASK);
    asm.mov32(R2, R8);
    asm.and32(R2, R1);
    asm.ldx_w(R1, R7, CFG_FAKE_NET);
    asm.jne32(R2, R1, not_fake);
    asm.ldx_w(R1, R6, SA_PROTOCOL);
    asm.jeq32_imm(R1, IPPROTO_UDP, reject);
    asm.jne32_imm(R1, IPPROTO_TCP, allow);
    asm.ja(redirect_tcp);

    asm.bind(not_fake);
    asm.ldx_w(R1, R6, SA_PROTOCOL);
    asm.jne32_imm(R1, IPPROTO_TCP, allow);
    // IP_RULES longest-prefix lookup: {prefixlen = 32, address}.
    asm.st_w(FP, -16, 32);
    asm.stx_w(FP, -12, R8);
    asm.ld_map(R1, maps.ip_rules);
    asm.mov64(R2, FP);
    asm.add64_imm(R2, -16);
    asm.call(HELPER_MAP_LOOKUP);
    asm.jeq_imm(R0, 0, default);
    asm.ldx_b(R1, R0, 0);
    asm.jeq32_imm(R1, ACTION_PROXY, redirect_tcp);
    asm.jeq32_imm(R1, ACTION_REJECT, reject);
    asm.ja(allow);

    asm.bind(default);
    asm.ldx_w(R1, R7, CFG_FLAGS);
    asm.and32_imm(R1, FLAG_DEFAULT_PROXY);
    asm.jeq32_imm(R1, 0, allow);

    asm.bind(redirect_tcp);
    record_original(&mut asm, maps);
    redirect(&mut asm, v6, CFG_RELAY_PORT);

    // Host namespace: DNS from dockerd (forwarded for containers by its
    // embedded resolver), not to loopback.
    asm.bind(host);
    asm.jne32_imm(R9, port_word(53), host_not_dns);
    asm.mov32(R1, R8);
    asm.and32_imm(R1, u32::from_ne_bytes([0xff, 0, 0, 0]));
    asm.jeq32_imm(R1, u32::from_ne_bytes([127, 0, 0, 0]), allow);
    asm.ldx_w(R1, R7, CFG_FLAGS);
    asm.and32_imm(R1, FLAG_DNS);
    asm.jeq32_imm(R1, 0, allow);
    asm.mov64(R1, FP);
    asm.add64_imm(R1, -48);
    asm.mov64_imm(R2, 16);
    asm.call(HELPER_CURRENT_COMM);
    asm.ldx_dw(R1, FP, -48);
    asm.ld_imm64(R2, u64::from_ne_bytes(*b"dockerd\0"));
    asm.jne(R1, R2, allow);
    record_original(&mut asm, maps);
    redirect(&mut asm, v6, CFG_DNS_PORT);
    // Host namespace: TCP to a fake address (e.g. dockerd's own lookups
    // answered with one) goes to the relay; anything else is untouched.
    asm.bind(host_not_dns);
    asm.ldx_w(R1, R7, CFG_FAKE_MASK);
    asm.mov32(R2, R8);
    asm.and32(R2, R1);
    asm.ldx_w(R1, R7, CFG_FAKE_NET);
    asm.jne32(R2, R1, allow);
    asm.ldx_w(R1, R6, SA_PROTOCOL);
    asm.jne32_imm(R1, IPPROTO_TCP, allow);
    record_original(&mut asm, maps);
    redirect(&mut asm, v6, CFG_RELAY_PORT);

    asm.bind(reject);
    asm.ret(0);
    asm.bind(allow);
    asm.ret(1);
    asm.finish()
}

/// `recvmsg4/6`: replies from the DNS server show the original server.
fn recvmsg_program(maps: &Maps, v6: bool) -> Vec<u8> {
    let mut asm = Asm::default();
    let allow = asm.label();
    asm.mov64(R6, R1);
    if v6 {
        require_mapped(&mut asm, allow);
    }
    load_config(&mut asm, maps, allow);
    asm.ldx_w(R1, R6, ip_offset(v6));
    asm.ldx_w(R2, R7, CFG_RELAY_IP);
    asm.jne32(R1, R2, allow);
    asm.ldx_w(R1, R6, SA_USER_PORT);
    asm.ldx_w(R2, R7, CFG_DNS_PORT);
    asm.jne32(R1, R2, allow);
    asm.mov64(R1, R6);
    asm.call(HELPER_SOCKET_COOKIE);
    asm.stx_dw(FP, -24, R0);
    asm.ld_map(R1, maps.orig);
    asm.mov64(R2, FP);
    asm.add64_imm(R2, -24);
    asm.call(HELPER_MAP_LOOKUP);
    asm.jeq_imm(R0, 0, allow);
    asm.ldx_w(R1, R0, 0);
    asm.stx_w(R6, ip_offset(v6), R1);
    asm.ldx_w(R1, R0, 4);
    asm.stx_w(R6, SA_USER_PORT, R1);
    asm.bind(allow);
    asm.ret(1);
    asm.finish()
}

/// `sock_ops`: publishes `{source ip, source port} -> original` for
/// redirected TCP sockets once the source port is known.
fn sock_ops_program(maps: &Maps) -> Vec<u8> {
    let mut asm = Asm::default();
    let out = asm.label();
    let have_ip = asm.label();
    let not_v4 = asm.label();
    asm.mov64(R6, R1);
    asm.ldx_w(R1, R6, SO_OP);
    asm.jne32_imm(R1, SOCK_OPS_TCP_CONNECT_CB, out);
    asm.mov64(R1, R6);
    asm.call(HELPER_SOCKET_COOKIE);
    asm.stx_dw(FP, -8, R0);
    asm.ld_map(R1, maps.orig);
    asm.mov64(R2, FP);
    asm.add64_imm(R2, -8);
    asm.call(HELPER_MAP_LOOKUP);
    asm.jeq_imm(R0, 0, out);
    asm.mov64(R7, R0);
    asm.ldx_w(R1, R6, SO_FAMILY);
    asm.jne32_imm(R1, AF_INET, not_v4);
    asm.ldx_w(R8, R6, SO_LOCAL_IP4);
    asm.ja(have_ip);
    asm.bind(not_v4);
    asm.jne32_imm(R1, AF_INET6, out);
    // Dual-stack socket talking IPv4: the mapped address's last word.
    asm.ldx_w(R8, R6, SO_LOCAL_IP6 + 12);
    asm.bind(have_ip);
    asm.stx_w(FP, -16, R8);
    asm.ldx_w(R1, R6, SO_LOCAL_PORT);
    asm.stx_w(FP, -12, R1);
    asm.ldx_dw(R1, R7, 0);
    asm.stx_dw(FP, -24, R1);
    asm.ld_map(R1, maps.tuples);
    asm.mov64(R2, FP);
    asm.add64_imm(R2, -16);
    asm.mov64(R3, FP);
    asm.add64_imm(R3, -24);
    asm.mov64_imm(R4, 0);
    asm.call(HELPER_MAP_UPDATE);
    asm.bind(out);
    asm.ret(1);
    asm.finish()
}

fn load_program(kind: u32, attach: u32, name: &str, code: &[u8]) -> io::Result<OwnedFd> {
    const LICENSE: &[u8] = b"Apache-2.0\0";
    let attempt = |log: Option<&mut Vec<u8>>| {
        let mut attr = [0u8; ATTR_SIZE];
        put_u32(&mut attr, 0, kind);
        put_u32(&mut attr, 4, (code.len() / 8) as u32);
        put_u64(&mut attr, 8, code.as_ptr() as u64);
        put_u64(&mut attr, 16, LICENSE.as_ptr() as u64);
        if let Some(log) = log {
            put_u32(&mut attr, 24, 1);
            put_u32(&mut attr, 28, log.len() as u32);
            put_u64(&mut attr, 32, log.as_mut_ptr() as u64);
        }
        let bytes = name.as_bytes();
        let length = bytes.len().min(15);
        attr[48..48 + length].copy_from_slice(&bytes[..length]);
        put_u32(&mut attr, 68, attach);
        bpf(BPF_PROG_LOAD, &mut attr)
    };
    match attempt(None) {
        Ok(fd) => Ok(owned(fd)),
        Err(error) => {
            // Load again with the verifier log for a useful message.
            let mut log = vec![0u8; 64 * 1024];
            let _ = attempt(Some(&mut log));
            let end = log.iter().position(|&byte| byte == 0).unwrap_or(0);
            let text = String::from_utf8_lossy(&log[..end]);
            let lines: Vec<&str> = text.lines().collect();
            let text = lines[lines.len().saturating_sub(6)..].join(" | ");
            Err(io::Error::new(
                error.kind(),
                format!("加载 eBPF 程序 {name} 失败：{error} {text}"),
            ))
        }
    }
}

fn link(program: &OwnedFd, cgroup: &File, attach: u32) -> io::Result<OwnedFd> {
    let mut attr = [0u8; ATTR_SIZE];
    put_u32(&mut attr, 0, program.as_raw_fd() as u32);
    put_u32(&mut attr, 4, cgroup.as_raw_fd() as u32);
    put_u32(&mut attr, 8, attach);
    bpf(BPF_LINK_CREATE, &mut attr).map(owned)
}

/// Mount point of the cgroup v2 hierarchy.
fn cgroup2_root() -> io::Result<String> {
    let mounts = std::fs::read_to_string("/proc/self/mounts")?;
    mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let _source = fields.next()?;
            let target = fields.next()?;
            let kind = fields.next()?;
            (kind == "cgroup2").then(|| target.replace("\\040", " "))
        })
        .min_by_key(|target| target.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "未挂载 cgroup v2"))
}

/// Network namespace cookie of this process (`SO_NETNS_COOKIE`, 5.14+).
pub fn netns_cookie() -> io::Result<u64> {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0")?;
    let mut cookie = 0u64;
    let mut length = 8u32;
    // SAFETY: valid socket and an 8-byte output buffer with its length.
    let result = unsafe {
        getsockopt(
            socket.as_raw_fd(),
            SOL_SOCKET,
            SO_NETNS_COOKIE,
            (&mut cookie as *mut u64).cast(),
            &mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cookie)
}

/// Loaded and attached programs plus the maps userspace talks to. Dropping
/// it (or exiting) detaches everything.
pub struct Datapath {
    config: Map,
    ip_rules: Map,
    tuples: Map,
    _orig: Map,
    _programs: Vec<OwnedFd>,
    _links: Vec<OwnedFd>,
}

impl Datapath {
    pub fn load(config: &Config) -> io::Result<Self> {
        let config_map = Map::create(MAP_ARRAY, 4, CONFIG_SIZE, 1, 0)?;
        let ip_rules = Map::create(MAP_LPM_TRIE, 8, 1, 4096, F_NO_PREALLOC)?;
        // cookie -> {ip, port}
        let orig = Map::create(MAP_LRU_HASH, 8, 8, 65536, 0)?;
        // {source ip, source port} -> {ip, port}
        let tuples = Map::create(MAP_LRU_HASH, 8, 8, 65536, 0)?;
        config_map.update(&0u32.to_ne_bytes(), &config.encode())?;

        let maps = Maps {
            config: &config_map,
            ip_rules: &ip_rules,
            orig: &orig,
            tuples: &tuples,
        };
        let specs: [(&str, u32, u32, Vec<u8>); 7] = [
            (
                "rusker_conn4",
                PROG_CGROUP_SOCK_ADDR,
                ATTACH_INET4_CONNECT,
                outbound_program(&maps, false),
            ),
            (
                "rusker_conn6",
                PROG_CGROUP_SOCK_ADDR,
                ATTACH_INET6_CONNECT,
                outbound_program(&maps, true),
            ),
            (
                "rusker_send4",
                PROG_CGROUP_SOCK_ADDR,
                ATTACH_UDP4_SENDMSG,
                outbound_program(&maps, false),
            ),
            (
                "rusker_send6",
                PROG_CGROUP_SOCK_ADDR,
                ATTACH_UDP6_SENDMSG,
                outbound_program(&maps, true),
            ),
            (
                "rusker_recv4",
                PROG_CGROUP_SOCK_ADDR,
                ATTACH_UDP4_RECVMSG,
                recvmsg_program(&maps, false),
            ),
            (
                "rusker_recv6",
                PROG_CGROUP_SOCK_ADDR,
                ATTACH_UDP6_RECVMSG,
                recvmsg_program(&maps, true),
            ),
            (
                "rusker_sockops",
                PROG_SOCK_OPS,
                ATTACH_SOCK_OPS,
                sock_ops_program(&maps),
            ),
        ];
        let mut programs = Vec::new();
        let mut loaded = Vec::new();
        for (name, kind, attach, code) in &specs {
            let program = load_program(*kind, *attach, name, code)?;
            loaded.push((program, *attach, *name));
        }
        let root = cgroup2_root()?;
        let cgroup = File::open(&root)?;
        let mut links = Vec::new();
        // sock_ops first, so no redirected connection misses its tuple entry.
        loaded.sort_by_key(|(_, attach, _)| *attach != ATTACH_SOCK_OPS);
        for (program, attach, name) in loaded {
            let attached = link(&program, &cgroup, attach).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("挂载 eBPF 程序 {name} 到 {root} 失败：{error}"),
                )
            })?;
            links.push(attached);
            programs.push(program);
        }
        Ok(Self {
            config: config_map,
            ip_rules,
            tuples,
            _orig: orig,
            _programs: programs,
            _links: links,
        })
    }

    pub fn set_config(&self, config: &Config) -> io::Result<()> {
        self.config.update(&0u32.to_ne_bytes(), &config.encode())
    }

    fn rule_key(network: Ipv4Addr, prefix: u8) -> [u8; 8] {
        let mut key = [0u8; 8];
        key[..4].copy_from_slice(&u32::from(prefix).to_ne_bytes());
        key[4..].copy_from_slice(&network.octets());
        key
    }

    pub fn set_rule(&self, network: Ipv4Addr, prefix: u8, code: u8) -> io::Result<()> {
        self.ip_rules
            .update(&Self::rule_key(network, prefix), &[code])
    }

    pub fn remove_rule(&self, network: Ipv4Addr, prefix: u8) {
        self.ip_rules.delete(&Self::rule_key(network, prefix));
    }

    /// Original destination of a redirected connection accepted from
    /// `peer`, consumed once read.
    pub fn take_original(&self, peer: std::net::SocketAddrV4) -> Option<std::net::SocketAddrV4> {
        let mut key = [0u8; 8];
        key[..4].copy_from_slice(&ip_word(*peer.ip()).to_ne_bytes());
        key[4..].copy_from_slice(&u32::from(peer.port()).to_ne_bytes());
        let value = self.tuples.lookup(&key)?;
        self.tuples.delete(&key);
        let ip = Ipv4Addr::from([value[0], value[1], value[2], value[3]]);
        let port =
            u16::from_be(u32::from_ne_bytes([value[4], value[5], value[6], value[7]]) as u16);
        Some(std::net::SocketAddrV4::new(ip, port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_maps() -> (Map, Map, Map, Map) {
        // Never handed to the kernel: only the fd numbers are embedded.
        let fake = |key: usize, value: usize| Map {
            fd: File::open("/dev/null").unwrap().into(),
            key_size: key,
            value_size: value,
        };
        (fake(4, 32), fake(8, 1), fake(8, 8), fake(8, 8))
    }

    fn opcodes(code: &[u8]) -> Vec<u8> {
        code.chunks(8).map(|insn| insn[0]).collect()
    }

    #[test]
    fn programs_are_well_formed() {
        let (config, ip_rules, orig, tuples) = fake_maps();
        let maps = Maps {
            config: &config,
            ip_rules: &ip_rules,
            orig: &orig,
            tuples: &tuples,
        };
        let fds = [config.raw(), ip_rules.raw(), orig.raw(), tuples.raw()];
        for code in [
            outbound_program(&maps, false),
            outbound_program(&maps, true),
            recvmsg_program(&maps, false),
            recvmsg_program(&maps, true),
            sock_ops_program(&maps),
        ] {
            assert_eq!(code.len() % 8, 0);
            let ops = opcodes(&code);
            // Ends with `mov r0, imm; exit`.
            assert_eq!(&ops[ops.len() - 2..], &[0xb7, 0x95]);
            // Every jump lands inside the program and not inside ld_imm64.
            let count = ops.len() as i64;
            for (at, insn) in code.chunks(8).enumerate() {
                let class = insn[0] & 0x07;
                let is_jump = (class == 0x05 || class == 0x06) && !matches!(insn[0], 0x85 | 0x95);
                if is_jump {
                    let off = i16::from_le_bytes([insn[2], insn[3]]) as i64;
                    let target = at as i64 + 1 + off;
                    assert!(target > at as i64 && target < count, "jump at {at}");
                    assert_ne!(ops[target as usize - 1], 0x18, "jump into ld_imm64");
                }
            }
            // Map references point at the maps' fds.
            for insn in code
                .chunks(8)
                .filter(|insn| insn[0] == 0x18 && insn[1] >> 4 != 0)
            {
                assert_eq!(insn[1] >> 4, PSEUDO_MAP_FD);
                let fd = i32::from_le_bytes([insn[4], insn[5], insn[6], insn[7]]);
                assert!(fds.contains(&fd));
            }
        }
    }

    #[test]
    fn host_namespace_matches_dockerd_only() {
        let (config, ip_rules, orig, tuples) = fake_maps();
        let maps = Maps {
            config: &config,
            ip_rules: &ip_rules,
            orig: &orig,
            tuples: &tuples,
        };
        let code = outbound_program(&maps, false);
        let insns: Vec<&[u8]> = code.chunks(8).collect();
        let at = insns
            .iter()
            .position(|insn| insn[0] == 0x18 && insn[1] >> 4 == 0)
            .expect("comm constant");
        let mut value = [0u8; 8];
        value[..4].copy_from_slice(&insns[at][4..8]);
        value[4..].copy_from_slice(&insns[at + 1][4..8]);
        assert_eq!(&value, b"dockerd\0");
        // get_current_comm is called right before the comparison.
        assert!(insns[..at]
            .iter()
            .any(|insn| insn[0] == 0x85 && insn[4] == HELPER_CURRENT_COMM as u8));
    }

    #[test]
    fn config_uses_load_order() {
        let config = Config {
            flags: FLAG_ENABLED | FLAG_DNS,
            relay_ip: Ipv4Addr::new(198, 19, 0, 1),
            relay_port: 23129,
            dns_port: 23053,
            host_netns: 7,
            fake_net: Ipv4Addr::new(198, 18, 0, 0),
            fake_prefix: 16,
        };
        let value = config.encode();
        assert_eq!(&value[4..8], &[198, 19, 0, 1]);
        assert_eq!(&value[8..10], &23129u16.to_be_bytes());
        assert_eq!(&value[24..28], &[198, 18, 0, 0]);
        assert_eq!(&value[28..32], &[255, 255, 0, 0]);
        assert_eq!(port_word(53).to_ne_bytes()[..2], [0, 53]);
    }
}
