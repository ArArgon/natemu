//! Offline analyzer & breakeven simulator for Tier-0 EL0 interpreter dumps (`requests.bin` + `blocks.bin`).
//!
//! Usage:
//!   cargo run --release --example tier0_analyze -p natemu -- --dir OUT/tier0_dump \
//!     [--serial OUT/boot-1.serial] [--export-cold cold_blocks.bin] \
//!     [--c-interp 30.0] [--out-json summary.json]
#![allow(dead_code)]

use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind};
use natemu_abi::execution::cache::{fnv1a64, tier0_kind};
use natemu_abi::execution::context_bits32;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

const BUCKETS: &[(u64, u64, &str)] = &[
    (0, 0, "0"),
    (1, 1, "1"),
    (2, 2, "2"),
    (3, 5, "3-5"),
    (6, 10, "6-10"),
    (11, 20, "11-20"),
    (21, 50, "21-50"),
    (51, 200, "51-200"),
    (201, u64::MAX, ">200"),
];

#[derive(Clone, Debug)]
struct RequestRec {
    req_id: u64,
    vcpu: u8,
    cpl: u8,
    source: u8, // 0=fresh(fexc), 1=mem_hit, 2=disk_hit, 3=other
    relocated: u8,
    dirty_leaf: u8,
    is_block: u8,
    entry: u8, // 0=other (EL1 path), 1=dispatcher miss, 2=svc #LINK, 3=guard miss
    cr3: u64,
    rip: u64,
    context: u64,
    source_gpa: [u64; 2],
    total_ns: u64,
    fexc_ns: u64,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
struct BlockRec {
    epoch: u64,
    req_id: u64,
    cr3: u64,
    rip: u64,
    context: u64,
    source_gpa: [u64; 2],
    execs: u64,
    block_id: u32,
    tier0_slot: u32,
    owner: u32,
    flags: u32,
    guest_bytes: u32,
    baseline_code_bytes: u32,
    baseline_rec_bytes: u32,
    kind: u8,
    killed: u8,
    dirty_leaf: u8,
    parent_id: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Region {
    Kernel,
    Binary,
    Jit,
    OtherUser,
}

impl Region {
    fn as_str(self) -> &'static str {
        match self {
            Region::Kernel => "kernel",
            Region::Binary => "binary",
            Region::Jit => "jit",
            Region::OtherUser => "other_user",
        }
    }
}

#[derive(Clone, Debug)]
struct ProcInfo {
    pid: u32,
    utime: u64,
    stime: u64,
    comm: String,
    cmd: String,
    maps: Vec<MapRange>,
}

#[derive(Clone, Debug)]
struct MapRange {
    start: u64,
    end: u64,
    exec: bool,
    path: String,
    is_binary: bool,
    is_jit: bool,
}

struct SerialInfo {
    procs: HashMap<u32, ProcInfo>,
    wtb_maps: Vec<MapRange>,
    sp_score: Option<f64>,
    sp_wall_ms: Option<f64>,
    wtb_geomean: Option<f64>,
    wtb_uptime_s: Option<f64>,
}

#[derive(Clone)]
struct DecodedBlock {
    insns: usize,
    // For S0..S3, D1: Some(idx) = 0-based index of first disqualifying instruction; None = 100% covered.
    first_complex: [Option<usize>; 5],
    bailout: [Option<String>; 5],
}

#[derive(Clone)]
struct Unit {
    epoch: u64,
    cr3: u64,
    rip: u64,
    cpl: u8,
    context: u64,
    source_gpa: [u64; 2],
    execs: u64,
    kind: u8,
    req_source: Option<u8>, // Some(0)=fresh, Some(1)=mem_hit, etc., None=pool/copy
    entry: Option<u8>,      // the request's entry source (RequestRec::entry), None=no request (pool/copy/share)
    total_ns: u64,
    fexc_ns: u64,
    code_bytes: u64,
    rec_bytes: u64,
    killed: bool,
    region: Region,
    bytes: Vec<u8>,
    decoded: DecodedBlock,
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn read_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn load_requests(path: &Path) -> Vec<RequestRec> {
    let raw = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    assert!(raw.len() >= 8 && &raw[0..8] == b"T0REQ001", "bad requests.bin magic");
    let mut off = 8usize;
    let mut out = Vec::new();
    while off + 76 <= raw.len() {
        let req_id = read_u64(&raw, off);
        let vcpu = raw[off + 8];
        let cpl = raw[off + 9];
        let source = raw[off + 10];
        let relocated = raw[off + 11];
        let dirty_leaf = raw[off + 12];
        let is_block = raw[off + 13];
        let entry = raw[off + 14];
        let cr3 = read_u64(&raw, off + 16);
        let rip = read_u64(&raw, off + 24);
        let context = read_u64(&raw, off + 32);
        let gpa0 = read_u64(&raw, off + 40);
        let gpa1 = read_u64(&raw, off + 48);
        let total_ns = read_u64(&raw, off + 56);
        let fexc_ns = read_u64(&raw, off + 64);
        let blen = read_u32(&raw, off + 72) as usize;
        off += 76;
        if off + blen > raw.len() {
            break;
        }
        let bytes = raw[off..off + blen].to_vec();
        off += blen;
        out.push(RequestRec {
            req_id,
            vcpu,
            cpl,
            source,
            relocated,
            dirty_leaf,
            is_block,
            entry,
            cr3,
            rip,
            context,
            source_gpa: [gpa0, gpa1],
            total_ns,
            fexc_ns,
            bytes,
        });
    }
    out
}

fn load_blocks(path: &Path) -> Vec<BlockRec> {
    let raw = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    assert!(raw.len() >= 8 && &raw[0..8] == b"T0BLK001", "bad blocks.bin magic");
    let mut out = Vec::with_capacity((raw.len() - 8) / 100);
    for chunk in raw[8..].chunks_exact(100) {
        out.push(BlockRec {
            epoch: read_u64(chunk, 0),
            req_id: read_u64(chunk, 8),
            cr3: read_u64(chunk, 16),
            rip: read_u64(chunk, 24),
            context: read_u64(chunk, 32),
            source_gpa: [read_u64(chunk, 40), read_u64(chunk, 48)],
            execs: read_u64(chunk, 56),
            block_id: read_u32(chunk, 64),
            tier0_slot: read_u32(chunk, 68),
            owner: read_u32(chunk, 72),
            flags: read_u32(chunk, 76),
            guest_bytes: read_u32(chunk, 80),
            baseline_code_bytes: read_u32(chunk, 84),
            baseline_rec_bytes: read_u32(chunk, 88),
            kind: chunk[92],
            killed: chunk[93],
            dirty_leaf: chunk[94],
            parent_id: read_u32(chunk, 96),
        });
    }
    out
}

fn parse_map_line(line: &str) -> Option<MapRange> {
    let mut it = line.split_whitespace();
    let range = it.next()?;
    let perms = it.next()?;
    let _off = it.next()?;
    let _dev = it.next()?;
    let inode = it.next()?;
    let path = it.collect::<Vec<_>>().join(" ");
    let (a, b) = range.split_once('-')?;
    let start = u64::from_str_radix(a, 16).ok()?;
    let end = u64::from_str_radix(b, 16).ok()?;
    let exec = perms.as_bytes().get(2) == Some(&b'x');
    let is_anon_marker = path.is_empty()
        || path.starts_with("[anon")
        || path.starts_with("/dev/zero")
        || path.starts_with("anon_inode:")
        || path.contains("memfd:");
    let is_binary = !is_anon_marker && !path.starts_with('[');
    let is_jit = exec && (is_anon_marker || inode == "0");
    Some(MapRange {
        start,
        end,
        exec,
        path,
        is_binary,
        is_jit,
    })
}

fn extract_kv(s: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=");
    let pos = s.find(&needle)?;
    let rest = &s[pos + needle.len()..];
    if rest.starts_with('"') {
        serde_json::from_str::<String>(rest).ok().or_else(|| {
            let mut end = 1;
            let bytes = rest.as_bytes();
            while end < bytes.len() {
                if bytes[end] == b'\\' {
                    end += 2;
                    continue;
                }
                if bytes[end] == b'"' {
                    return serde_json::from_str::<String>(&rest[..=end]).ok();
                }
                end += 1;
            }
            None
        })
    } else {
        Some(rest.split_whitespace().next()?.to_string())
    }
}

fn parse_serial(path: &Path) -> SerialInfo {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut info = SerialInfo {
        procs: HashMap::new(),
        wtb_maps: Vec::new(),
        sp_score: None,
        sp_wall_ms: None,
        wtb_geomean: None,
        wtb_uptime_s: None,
    };
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("SP-PROC ") {
            if let Some(pid_s) = extract_kv(rest, "pid")
                && let Ok(pid) = pid_s.parse::<u32>()
            {
                let utime = extract_kv(rest, "utime").and_then(|s| s.parse().ok()).unwrap_or(0);
                let stime = extract_kv(rest, "stime").and_then(|s| s.parse().ok()).unwrap_or(0);
                let comm = extract_kv(rest, "comm").unwrap_or_default();
                let cmd = extract_kv(rest, "cmd").unwrap_or_default();
                info.procs.insert(
                    pid,
                    ProcInfo {
                        pid,
                        utime,
                        stime,
                        comm,
                        cmd,
                        maps: Vec::new(),
                    },
                );
            }
        } else if let Some(rest) = line.strip_prefix("SP-MAP ") {
            if let Some((pid_s, mline)) = rest.split_once(' ')
                && let Ok(pid) = pid_s.parse::<u32>()
                && let Some(mr) = parse_map_line(mline)
            {
                info.procs.entry(pid).or_insert_with(|| ProcInfo {
                    pid,
                    utime: 0,
                    stime: 0,
                    comm: String::new(),
                    cmd: String::new(),
                    maps: Vec::new(),
                }).maps.push(mr);
            }
        } else if let Some(pos) = line.find("SP /done ") {
            let body = &line[pos + "SP /done ".len()..];
            if let Ok(v) = serde_json::from_str::<Value>(body) {
                info.sp_score = v.get("score").and_then(|x| x.as_f64());
                info.sp_wall_ms = v.get("wallMs").and_then(|x| x.as_f64());
            }
        } else if let Some(rest) = line.strip_prefix("WTB WTB-MAP ").or_else(|| line.strip_prefix("WTB-MAP ")) {
            if let Some(mr) = parse_map_line(rest) {
                info.wtb_maps.push(mr);
            }
        } else if let Some(pos) = line.find("Geometric mean:") {
            let rest = line[pos + "Geometric mean:".len()..].trim();
            if let Some(tok) = rest.split_whitespace().next() {
                info.wtb_geomean = tok.parse::<f64>().ok();
            }
        } else if let Some(rest) = line.strip_prefix("WTB-END uptime=") {
            info.wtb_uptime_s = rest.trim().parse::<f64>().ok();
        }
    }
    for p in info.procs.values_mut() {
        p.maps.sort_by_key(|m| m.start);
    }
    info.wtb_maps.sort_by_key(|m| m.start);
    info
}

fn find_map(maps: &[MapRange], va: u64) -> Option<&MapRange> {
    let idx = maps.partition_point(|m| m.start <= va);
    if idx == 0 {
        return None;
    }
    let m = &maps[idx - 1];
    if va < m.end { Some(m) } else { None }
}

fn is_s0_jcc(m: Mnemonic) -> bool {
    matches!(
        m,
        Mnemonic::Jo
            | Mnemonic::Jno
            | Mnemonic::Jb
            | Mnemonic::Jae
            | Mnemonic::Je
            | Mnemonic::Jne
            | Mnemonic::Jbe
            | Mnemonic::Ja
            | Mnemonic::Js
            | Mnemonic::Jns
            | Mnemonic::Jp
            | Mnemonic::Jnp
            | Mnemonic::Jl
            | Mnemonic::Jge
            | Mnemonic::Jle
            | Mnemonic::Jg
            | Mnemonic::Jrcxz
            | Mnemonic::Jecxz
            | Mnemonic::Jcxz
    )
}

fn is_s1_cmov(m: Mnemonic) -> bool {
    matches!(
        m,
        Mnemonic::Cmovo
            | Mnemonic::Cmovno
            | Mnemonic::Cmovb
            | Mnemonic::Cmovae
            | Mnemonic::Cmove
            | Mnemonic::Cmovne
            | Mnemonic::Cmovbe
            | Mnemonic::Cmova
            | Mnemonic::Cmovs
            | Mnemonic::Cmovns
            | Mnemonic::Cmovp
            | Mnemonic::Cmovnp
            | Mnemonic::Cmovl
            | Mnemonic::Cmovge
            | Mnemonic::Cmovle
            | Mnemonic::Cmovg
    )
}

fn is_s1_setcc(m: Mnemonic) -> bool {
    matches!(
        m,
        Mnemonic::Seto
            | Mnemonic::Setno
            | Mnemonic::Setb
            | Mnemonic::Setae
            | Mnemonic::Sete
            | Mnemonic::Setne
            | Mnemonic::Setbe
            | Mnemonic::Seta
            | Mnemonic::Sets
            | Mnemonic::Setns
            | Mnemonic::Setp
            | Mnemonic::Setnp
            | Mnemonic::Setl
            | Mnemonic::Setge
            | Mnemonic::Setle
            | Mnemonic::Setg
    )
}

fn has_xmm_operand(insn: &iced_x86::Instruction) -> bool {
    (0..insn.op_count()).any(|k| insn.op_kind(k) == OpKind::Register && insn.op_register(k).is_xmm())
}

fn has_ymm_or_zmm(insn: &iced_x86::Instruction) -> bool {
    (0..insn.op_count()).any(|k| {
        insn.op_kind(k) == OpKind::Register
            && (insn.op_register(k).is_ymm() || insn.op_register(k).is_zmm())
    })
}

fn has_mem_operand(insn: &iced_x86::Instruction) -> bool {
    (0..insn.op_count()).any(|k| insn.op_kind(k) == OpKind::Memory)
}

fn classify_instruction(insn: &iced_x86::Instruction) -> ([bool; 5], String) {
    if insn.is_invalid() {
        return ([false; 5], "INVALID".to_string());
    }
    let m = insn.mnemonic();
    if insn.has_lock_prefix() {
        return ([false; 5], format!("LOCK:{m:?}"));
    }
    if insn.has_rep_prefix() || insn.has_repne_prefix() {
        return ([false; 5], format!("REP:{m:?}"));
    }
    if insn.has_xacquire_prefix() || insn.has_xrelease_prefix() {
        return ([false; 5], format!("XACQ:{m:?}"));
    }
    // Disallow control/debug/table/segment register operands (note: FS:/GS: memory prefixes stay allowed as TLS).
    for k in 0..insn.op_count() {
        match insn.op_kind(k) {
            OpKind::Register => {
                let r = insn.op_register(k);
                if r.is_cr() || r.is_dr() || r.is_tr() || r.is_segment_register() {
                    return ([false; 5], format!("{m:?}(sys/seg)"));
                }
            }
            OpKind::FarBranch16 | OpKind::FarBranch32 => {
                return ([false; 5], format!("{m:?}(far)"));
            }
            _ => {}
        }
    }
    if has_ymm_or_zmm(insn) {
        return ([false; 5], format!("AVX:{m:?}"));
    }

    let s0 = matches!(
        m,
        Mnemonic::Mov
            | Mnemonic::Lea
            | Mnemonic::Add
            | Mnemonic::Sub
            | Mnemonic::And
            | Mnemonic::Or
            | Mnemonic::Xor
            | Mnemonic::Cmp
            | Mnemonic::Test
            | Mnemonic::Shl
            | Mnemonic::Shr
            | Mnemonic::Sar
            | Mnemonic::Inc
            | Mnemonic::Dec
            | Mnemonic::Neg
            | Mnemonic::Not
            | Mnemonic::Push
            | Mnemonic::Pop
            | Mnemonic::Jmp
            | Mnemonic::Call
            | Mnemonic::Ret
            | Mnemonic::Movzx
            | Mnemonic::Movsx
            | Mnemonic::Movsxd
            | Mnemonic::Nop
    ) || is_s0_jcc(m);

    // Note: XCHG with a memory operand implies hardware LOCK on x86, so S1 only admits register-register XCHG.
    let s1 = s0
        || is_s1_cmov(m)
        || is_s1_setcc(m)
        || matches!(
            m,
            Mnemonic::Imul
                | Mnemonic::Cdq
                | Mnemonic::Cqo
                | Mnemonic::Cdqe
                | Mnemonic::Cwde
                | Mnemonic::Cbw
                | Mnemonic::Bt
                | Mnemonic::Bts
                | Mnemonic::Btr
                | Mnemonic::Btc
        )
        || (m == Mnemonic::Xchg && !has_mem_operand(insn));

    // Guard `Movsd` carefully so string `movsd` (0 operands) does not match scalar SSE2 `movsd xmm, ...`.
    let scalar_sse2 = has_xmm_operand(insn)
        && matches!(
            m,
            Mnemonic::Movsd
                | Mnemonic::Movss
                | Mnemonic::Movq
                | Mnemonic::Movd
                | Mnemonic::Addsd
                | Mnemonic::Subsd
                | Mnemonic::Mulsd
                | Mnemonic::Divsd
                | Mnemonic::Ucomisd
                | Mnemonic::Comisd
                | Mnemonic::Cvtsi2sd
                | Mnemonic::Cvttsd2si
                | Mnemonic::Xorpd
                | Mnemonic::Pxor
        );
    let s2 = s1 || scalar_sse2;

    let simd_sse2 = has_xmm_operand(insn)
        && matches!(
            m,
            Mnemonic::Movaps
                | Mnemonic::Movups
                | Mnemonic::Movapd
                | Mnemonic::Movupd
                | Mnemonic::Movdqa
                | Mnemonic::Movdqu
                | Mnemonic::Pcmpeqb
                | Mnemonic::Pcmpeqw
                | Mnemonic::Pcmpeqd
                | Mnemonic::Pcmpeqq
                | Mnemonic::Pcmpgtb
                | Mnemonic::Pcmpgtw
                | Mnemonic::Pcmpgtd
                | Mnemonic::Pcmpgtq
                | Mnemonic::Pmovmskb
                | Mnemonic::Pand
                | Mnemonic::Pandn
                | Mnemonic::Por
                | Mnemonic::Paddb
                | Mnemonic::Paddw
                | Mnemonic::Paddd
                | Mnemonic::Paddq
                | Mnemonic::Psubb
                | Mnemonic::Psubw
                | Mnemonic::Psubd
                | Mnemonic::Psubq
                | Mnemonic::Punpcklbw
                | Mnemonic::Punpcklwd
                | Mnemonic::Punpckldq
                | Mnemonic::Punpcklqdq
                | Mnemonic::Punpckhbw
                | Mnemonic::Punpckhwd
                | Mnemonic::Punpckhdq
                | Mnemonic::Punpckhqdq
                | Mnemonic::Pshufd
                | Mnemonic::Pshuflw
                | Mnemonic::Pshufhw
                | Mnemonic::Psrlw
                | Mnemonic::Psrld
                | Mnemonic::Psrlq
                | Mnemonic::Psrldq
                | Mnemonic::Psllw
                | Mnemonic::Pslld
                | Mnemonic::Psllq
                | Mnemonic::Pslldq
                | Mnemonic::Psraw
                | Mnemonic::Psrad
                | Mnemonic::Movhpd
                | Mnemonic::Movlpd
                | Mnemonic::Movhps
                | Mnemonic::Movlps
        );
    let s3 = s2 || simd_sse2;

    let reason = if m == Mnemonic::Xchg && has_mem_operand(insn) {
        "Xchg(mem)".to_string()
    } else if m == Mnemonic::Movsd && !has_xmm_operand(insn) {
        "Movsd(str)".to_string()
    } else {
        format!("{m:?}")
    };
    // D1: the EL0 interpreter design's first set (2026-12-07): S1 plus LEAVE, and ENDBR64 run as a no-op.
    let d1 = s1 || matches!(m, Mnemonic::Leave | Mnemonic::Endbr64);
    ([s0, s1, s2, s3, d1], reason)
}

fn decode_block(bytes: &[u8], rip: u64, context: u64) -> DecodedBlock {
    if bytes.is_empty() {
        return DecodedBlock {
            insns: 0,
            first_complex: [Some(0); 5],
            bailout: std::array::from_fn(|_| Some("EMPTY".to_string())),
        };
    }
    let bitness = if context_bits32(context) { 32 } else { 64 };
    let mut decoder = Decoder::with_ip(bitness, bytes, rip, DecoderOptions::NONE);
    let mut insns = 0usize;
    let mut first_complex = [None; 5];
    let mut bailout: [Option<String>; 5] = Default::default();
    while decoder.can_decode() && decoder.position() < bytes.len() {
        let insn = decoder.decode();
        let (ok, label) = classify_instruction(&insn);
        for t in 0..5 {
            if !ok[t] && first_complex[t].is_none() {
                first_complex[t] = Some(insns);
                bailout[t] = Some(label.clone());
            }
        }
        insns += 1;
    }
    DecodedBlock {
        insns,
        first_complex,
        bailout,
    }
}

fn quantile(sorted: &[usize], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx] as f64
}

struct LinearFit {
    n: usize,
    fixed_ns: f64,
    slope_ns_per_insn: f64,
    r2: f64,
}

fn fit_linear(xs: &[f64], ys: &[f64]) -> LinearFit {
    let n = xs.len();
    if n < 2 {
        let mean_y = if n == 1 { ys[0] } else { 0.0 };
        return LinearFit { n, fixed_ns: mean_y, slope_ns_per_insn: 0.0, r2: 0.0 };
    }
    let mx = xs.iter().sum::<f64>() / n as f64;
    let my = ys.iter().sum::<f64>() / n as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        num += (x - mx) * (y - my);
        den += (x - mx) * (x - mx);
    }
    let slope = if den > 0.0 { num / den } else { 0.0 };
    let fixed = my - slope * mx;
    let mut ss_res = 0.0;
    let mut ss_tot = 0.0;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let pred = fixed + slope * x;
        ss_res += (y - pred) * (y - pred);
        ss_tot += (y - my) * (y - my);
    }
    let r2 = if ss_tot > 0.0 { 1.0 - ss_res / ss_tot } else { 0.0 };
    LinearFit { n, fixed_ns: fixed, slope_ns_per_insn: slope, r2 }
}

fn bucket_idx(execs: u64) -> usize {
    BUCKETS.iter().position(|&(lo, hi, _)| execs >= lo && execs <= hi).unwrap()
}

fn simulate<'a>(
    units: &[&'a Unit],
    tier: usize,
    k: u64,
    c_interp: f64,
    fresh_fit: &LinearFit,
    allow_prefix: bool,
) -> Value {
    let mut sync_saved_ns = 0.0f64;
    let mut async_ideal_saved_ns = 0.0f64;
    let mut async_bounded_saved_ns = 0.0f64;

    let mut total_code_rec_bytes = 0u64;
    let mut avoided_code_rec_bytes = 0u64;
    let mut total_code_bytes = 0u64;
    let mut avoided_code_bytes = 0u64;
    let mut total_kills = 0u64;
    let mut avoided_kills = 0u64;
    let mut total_gpa_marks = 0u64;
    let mut avoided_gpa_marks = 0u64;

    let mut page_has_compiled: HashMap<(u64, u64), bool> = HashMap::new();

    for u in units {
        let store_bytes = u.code_bytes + u.rec_bytes;
        total_code_rec_bytes += store_bytes;
        total_code_bytes += u.code_bytes;
        if u.killed {
            total_kills += 1;
        }
        let gpas: Vec<u64> = u.source_gpa.iter().copied().filter(|&g| g != u64::MAX).collect();
        total_gpa_marks += gpas.len() as u64;

        let fc = u.decoded.first_complex[tier];
        let full_cov = fc.is_none() && u.decoded.insns > 0;
        let compile_ns = u.total_ns as f64;
        let fexc_ns = u.fexc_ns as f64;
        let mut unit_compiled = true;

        if full_cov {
            if u.execs < k {
                // Never compiles; pays interpreter cost for all execs, saves full compile_ns.
                unit_compiled = false;
                let interp_ns = (u.execs * u.decoded.insns as u64) as f64 * c_interp;
                let d = compile_ns - interp_ns;
                sync_saved_ns += d;
                async_ideal_saved_ns += d;
                async_bounded_saved_ns += d;
                avoided_code_rec_bytes += store_bytes;
                avoided_code_bytes += u.code_bytes;
                if u.killed {
                    avoided_kills += 1;
                }
                avoided_gpa_marks += gpas.len() as u64;
            } else {
                // Triggers compile on execution K (K-1 execs interpreted before compile).
                let pre_interp_ns = ((k - 1) * u.decoded.insns as u64) as f64 * c_interp;
                sync_saved_ns += -pre_interp_ns;
                // Model (b1) Ideal full-overlap async: background fexc_ns is hidden downstream after K-1 pre-execs.
                async_ideal_saved_ns += fexc_ns - pre_interp_ns;
                // Model (b2) Per-block bounded async: during fexc_ns, only this block's remaining execs overlap;
                // if all execs finish in <= compile_ns, we never stall on compile_ns at all.
                let rem_execs = u.execs.saturating_sub(k - 1);
                let total_interp_ns = (u.execs * u.decoded.insns as u64) as f64 * c_interp;
                let rem_interp_ns = (rem_execs * u.decoded.insns as u64) as f64 * c_interp;
                if rem_interp_ns <= fexc_ns {
                    async_bounded_saved_ns += compile_ns - total_interp_ns;
                } else {
                    async_bounded_saved_ns += -pre_interp_ns;
                }
            }
        } else if allow_prefix && let Some(j) = fc && j > 0 && u.req_source == Some(0) && u.decoded.insns > j {
            // Mid-block bailout at instruction j > 0: first j instructions run interpreted (`execs` times if suffix is compiled at j).
            let prefix_interp_ns = (u.execs * j as u64) as f64 * c_interp;
            let suffix_insns = (u.decoded.insns - j) as f64;
            let suffix_total_pred = (fresh_fit.fixed_ns + fresh_fit.slope_ns_per_insn * suffix_insns).clamp(0.0, compile_ns);
            let saved_compile = (compile_ns - suffix_total_pred).max(0.0);
            let net = saved_compile - prefix_interp_ns;
            if net > 0.0 {
                sync_saved_ns += net;
                async_ideal_saved_ns += net;
                async_bounded_saved_ns += net;
            }
        }

        for g in gpas {
            let entry = page_has_compiled.entry((u.epoch, g)).or_insert(false);
            if unit_compiled {
                *entry = true;
            }
        }
    }

    let total_pages = page_has_compiled.len() as u64;
    let avoided_pages = page_has_compiled.values().filter(|&&c| !c).count() as u64;

    json!({
        "K": k,
        "c_interp_ns": c_interp,
        "sync_saved_s": sync_saved_ns / 1e9,
        "async_fexc_hidden_saved_s": async_ideal_saved_ns / 1e9,
        "async_per_block_saved_s": async_bounded_saved_ns / 1e9,
        "avoided_store_pct": if total_code_rec_bytes > 0 { 100.0 * avoided_code_rec_bytes as f64 / total_code_rec_bytes as f64 } else { 0.0 },
        "avoided_code_bytes_pct": if total_code_bytes > 0 { 100.0 * avoided_code_bytes as f64 / total_code_bytes as f64 } else { 0.0 },
        "avoided_kills_pct": if total_kills > 0 { 100.0 * avoided_kills as f64 / total_kills as f64 } else { 0.0 },
        "avoided_gpa_marks_pct": if total_gpa_marks > 0 { 100.0 * avoided_gpa_marks as f64 / total_gpa_marks as f64 } else { 0.0 },
        "avoided_unique_code_pages_pct": if total_pages > 0 { 100.0 * avoided_pages as f64 / total_pages as f64 } else { 0.0 },
    })
}

fn summarize_units<'a>(label: &str, units: &[&'a Unit], c_interp_values: &[f64], export_cold_path: Option<&Path>) -> Value {
    let mut bucket_blocks = vec![0u64; BUCKETS.len()];
    let mut bucket_compile_ns = vec![0u64; BUCKETS.len()];
    let mut bucket_fresh_ns = vec![0u64; BUCKETS.len()];
    let mut bucket_mem_ns = vec![0u64; BUCKETS.len()];
    let mut bucket_jit_ns = vec![0u64; BUCKETS.len()];
    let mut bucket_bin_ns = vec![0u64; BUCKETS.len()];
    let mut bucket_kern_ns = vec![0u64; BUCKETS.len()];
    let mut bucket_other_ns = vec![0u64; BUCKETS.len()];
    let mut bucket_dyn_insns = vec![0u128; BUCKETS.len()];

    let mut cold_insns = Vec::new();
    let mut hot_insns = Vec::new();
    let mut cold_insns_by_reg: [Vec<usize>; 4] = Default::default();
    let mut hot_insns_by_reg: [Vec<usize>; 4] = Default::default();

    let mut fresh_xs = Vec::new();
    let mut fresh_ys = Vec::new();
    let mut fresh_fexc_ys = Vec::new();
    let mut mem_xs = Vec::new();
    let mut mem_ys = Vec::new();

    for u in units {
        let b = bucket_idx(u.execs);
        bucket_blocks[b] += 1;
        bucket_compile_ns[b] += u.total_ns;
        match u.req_source {
            Some(0) => {
                bucket_fresh_ns[b] += u.total_ns;
                if u.decoded.insns > 0 {
                    fresh_xs.push(u.decoded.insns as f64);
                    fresh_ys.push(u.total_ns as f64);
                    fresh_fexc_ys.push(u.fexc_ns as f64);
                }
            }
            Some(1) => {
                bucket_mem_ns[b] += u.total_ns;
                if u.decoded.insns > 0 {
                    mem_xs.push(u.decoded.insns as f64);
                    mem_ys.push(u.total_ns as f64);
                }
            }
            _ => {}
        }
        match u.region {
            Region::Jit => bucket_jit_ns[b] += u.total_ns,
            Region::Binary => bucket_bin_ns[b] += u.total_ns,
            Region::Kernel => bucket_kern_ns[b] += u.total_ns,
            Region::OtherUser => bucket_other_ns[b] += u.total_ns,
        }
        bucket_dyn_insns[b] += (u.execs as u128) * (u.decoded.insns as u128);

        let ri = match u.region {
            Region::Jit => 0,
            Region::Binary => 1,
            Region::Kernel => 2,
            Region::OtherUser => 3,
        };
        if u.execs < 20 {
            cold_insns.push(u.decoded.insns);
            cold_insns_by_reg[ri].push(u.decoded.insns);
        } else {
            hot_insns.push(u.decoded.insns);
            hot_insns_by_reg[ri].push(u.decoded.insns);
        }
    }

    cold_insns.sort_unstable();
    hot_insns.sort_unstable();
    for v in &mut cold_insns_by_reg { v.sort_unstable(); }
    for v in &mut hot_insns_by_reg { v.sort_unstable(); }

    let total_blocks: u64 = bucket_blocks.iter().sum();
    let total_compile_ns: u64 = bucket_compile_ns.iter().sum();
    let total_dyn_insns: u128 = bucket_dyn_insns.iter().sum();

    println!("\n=== {label}: execs(b) distribution (blocks={total_blocks}, compile_s={:.3}, dyn_insns={total_dyn_insns}) ===", total_compile_ns as f64 / 1e9);
    println!("{:>8} | {:>9} {:>6} | {:>10} {:>6} | {:>9} {:>9} | {:>9} {:>9} {:>9} | {:>6}",
        "execs", "blocks", "blk%", "comp_ms", "cmp%", "fresh_ms", "mem_ms", "jit_ms", "bin_ms", "kern_ms", "dyn%");
    for (i, &(_, _, name)) in BUCKETS.iter().enumerate() {
        if bucket_blocks[i] == 0 {
            continue;
        }
        println!("{:>8} | {:>9} {:>5.1}% | {:>10.2} {:>5.1}% | {:>9.2} {:>9.2} | {:>9.2} {:>9.2} {:>9.2} | {:>5.2}%",
            name,
            bucket_blocks[i],
            100.0 * bucket_blocks[i] as f64 / total_blocks.max(1) as f64,
            bucket_compile_ns[i] as f64 / 1e6,
            100.0 * bucket_compile_ns[i] as f64 / total_compile_ns.max(1) as f64,
            bucket_fresh_ns[i] as f64 / 1e6,
            bucket_mem_ns[i] as f64 / 1e6,
            bucket_jit_ns[i] as f64 / 1e6,
            bucket_bin_ns[i] as f64 / 1e6,
            bucket_kern_ns[i] as f64 / 1e6,
            100.0 * bucket_dyn_insns[i] as f64 / total_dyn_insns.max(1) as f64,
        );
    }

    let qstats = |v: &[usize]| -> Value {
        let mean = if v.is_empty() { 0.0 } else { v.iter().sum::<usize>() as f64 / v.len() as f64 };
        json!({"count": v.len(), "p10": quantile(v, 0.1), "p50": quantile(v, 0.5), "p90": quantile(v, 0.9), "mean": mean})
    };
    println!("insns(b) cold (<20): n={} p10={:.0} p50={:.0} p90={:.0} mean={:.2}",
        cold_insns.len(), quantile(&cold_insns, 0.1), quantile(&cold_insns, 0.5), quantile(&cold_insns, 0.9),
        if cold_insns.is_empty() { 0.0 } else { cold_insns.iter().sum::<usize>() as f64 / cold_insns.len() as f64 });
    println!("insns(b) hot (>=20): n={} p10={:.0} p50={:.0} p90={:.0} mean={:.2}",
        hot_insns.len(), quantile(&hot_insns, 0.1), quantile(&hot_insns, 0.5), quantile(&hot_insns, 0.9),
        if hot_insns.is_empty() { 0.0 } else { hot_insns.iter().sum::<usize>() as f64 / hot_insns.len() as f64 });

    let fresh_fit = fit_linear(&fresh_xs, &fresh_ys);
    let fresh_fexc_fit = fit_linear(&fresh_xs, &fresh_fexc_ys);
    let mem_fit = fit_linear(&mem_xs, &mem_ys);
    println!("Linear fit fresh total_ns = {:.1} + {:.1} * insns (R2={:.4}, n={}); fexc_ns = {:.1} + {:.1} * insns (R2={:.4})",
        fresh_fit.fixed_ns, fresh_fit.slope_ns_per_insn, fresh_fit.r2, fresh_fit.n,
        fresh_fexc_fit.fixed_ns, fresh_fexc_fit.slope_ns_per_insn, fresh_fexc_fit.r2);
    println!("Linear fit mem_hit total_ns = {:.1} + {:.1} * insns (R2={:.4}, n={})",
        mem_fit.fixed_ns, mem_fit.slope_ns_per_insn, mem_fit.r2, mem_fit.n);

    // Cold-block entries by source: for blocks with a fresh request of their own (PLACE), how the request's trip entered
    // the resident; blocks placed without a request (pool, copy, share) are counted apart.
    let entry_names = ["other(EL1)", "miss(dispatcher)", "link(svc)", "guard"];
    let mut entry_json = serde_json::Map::new();
    for (scope, lim) in [("cold_lt20", 20u64), ("all", u64::MAX)] {
        let mut blk = [0u64; 4];
        let mut ns = [0u64; 4];
        let mut fresh_blk = [0u64; 4];
        let mut fresh_ns = [0u64; 4];
        let mut noreq = 0u64;
        for u in units.iter().filter(|u| u.execs < lim) {
            match u.entry {
                Some(e) => {
                    let e = (e as usize).min(3);
                    blk[e] += 1;
                    ns[e] += u.total_ns;
                    if u.req_source == Some(0) {
                        fresh_blk[e] += 1;
                        fresh_ns[e] += u.total_ns;
                    }
                }
                None => noreq += 1,
            }
        }
        let tb = blk.iter().sum::<u64>().max(1) as f64;
        let tn = ns.iter().sum::<u64>().max(1) as f64;
        let tfb = fresh_blk.iter().sum::<u64>().max(1) as f64;
        let tfn = fresh_ns.iter().sum::<u64>().max(1) as f64;
        println!("Entry sources ({label}, {scope}): requested blocks={} (no request: {noreq})", blk.iter().sum::<u64>());
        let mut rows = Vec::new();
        for e in 0..4 {
            println!("  {:>16}: blocks {:>9} ({:5.1}%) cmp {:>9.1} ms ({:5.1}%) | fresh blocks {:>9} ({:5.1}%) fresh cmp {:>9.1} ms ({:5.1}%)",
                entry_names[e], blk[e], 100.0 * blk[e] as f64 / tb, ns[e] as f64 / 1e6, 100.0 * ns[e] as f64 / tn,
                fresh_blk[e], 100.0 * fresh_blk[e] as f64 / tfb, fresh_ns[e] as f64 / 1e6, 100.0 * fresh_ns[e] as f64 / tfn);
            rows.push(json!({"entry": entry_names[e], "blocks": blk[e], "blocks_pct": 100.0 * blk[e] as f64 / tb,
                "compile_ms": ns[e] as f64 / 1e6, "compile_pct": 100.0 * ns[e] as f64 / tn,
                "fresh_blocks": fresh_blk[e], "fresh_blocks_pct": 100.0 * fresh_blk[e] as f64 / tfb,
                "fresh_compile_ms": fresh_ns[e] as f64 / 1e6, "fresh_compile_pct": 100.0 * fresh_ns[e] as f64 / tfn}));
        }
        entry_json.insert(scope.to_string(), json!({"no_request_blocks": noreq, "by_entry": rows}));
    }

    // Survival curves & bailouts on cold (<20) and all blocks
    let tiers = ["S0", "S1", "S2", "S3", "D1"];
    let cold_units: Vec<&Unit> = units.iter().copied().filter(|u| u.execs < 20).collect();
    let cold_total_blocks = cold_units.len().max(1);
    let cold_total_comp_ns: u64 = cold_units.iter().map(|u| u.total_ns).sum::<u64>().max(1);
    let all_total_comp_ns: u64 = units.iter().map(|u| u.total_ns).sum::<u64>().max(1);

    let mut survival_json = serde_json::Map::new();
    println!("\n--- Survival & Bailouts ({label}) ---");
    for (t, &tname) in tiers.iter().enumerate() {
        let cold_full_blk = cold_units.iter().filter(|u| u.decoded.first_complex[t].is_none() && u.decoded.insns > 0).count();
        let cold_full_ns: u64 = cold_units.iter().filter(|u| u.decoded.first_complex[t].is_none()).map(|u| u.total_ns).sum();
        let cold_idx0_blk = cold_units.iter().filter(|u| u.decoded.first_complex[t] == Some(0)).count();
        let cold_idx0_ns: u64 = cold_units.iter().filter(|u| u.decoded.first_complex[t] == Some(0)).map(|u| u.total_ns).sum();
        let cold_mid_blk = cold_units.iter().filter(|u| matches!(u.decoded.first_complex[t], Some(i) if i > 0)).count();
        let all_full_ns: u64 = units.iter().filter(|u| u.decoded.first_complex[t].is_none()).map(|u| u.total_ns).sum();

        println!("{tname}: cold_full={:.1}% ({cold_full_blk}/{cold_total_blocks}) cold_full_cmp={:.1}% | cold_idx0={:.1}% ({cold_idx0_blk}) cold_idx0_cmp={:.1}% | cold_mid={:.1}% | all_full_cmp={:.1}%",
            100.0 * cold_full_blk as f64 / cold_total_blocks as f64,
            100.0 * cold_full_ns as f64 / cold_total_comp_ns as f64,
            100.0 * cold_idx0_blk as f64 / cold_total_blocks as f64,
            100.0 * cold_idx0_ns as f64 / cold_total_comp_ns as f64,
            100.0 * cold_mid_blk as f64 / cold_total_blocks as f64,
            100.0 * all_full_ns as f64 / all_total_comp_ns as f64,
        );

        let mut idx_hist = [0u64; 5]; // full, 0, 1..3, 4..9, >=10
        let mut bail_by_ns: HashMap<String, (u64, u64)> = HashMap::new(); // (blocks, compile_ns)
        for u in &cold_units {
            match u.decoded.first_complex[t] {
                None => idx_hist[0] += 1,
                Some(0) => idx_hist[1] += 1,
                Some(1..=3) => idx_hist[2] += 1,
                Some(4..=9) => idx_hist[3] += 1,
                Some(_) => idx_hist[4] += 1,
            }
            if let Some(ref lbl) = u.decoded.bailout[t] {
                let e = bail_by_ns.entry(lbl.clone()).or_insert((0, 0));
                e.0 += 1;
                e.1 += u.total_ns;
            }
        }
        let mut top_bail: Vec<(String, u64, u64)> = bail_by_ns.into_iter().map(|(k, (c, ns))| (k, c, ns)).collect();
        top_bail.sort_by(|a, b| b.2.cmp(&a.2).then(b.1.cmp(&a.1)));
        top_bail.truncate(20);
        if t == 0 || t == 1 || t == 4 {
            print!("  {tname} top bailouts (by cold cmp_ms): ");
            for (k, c, ns) in top_bail.iter().take(12) {
                print!("{k}({c},{:.1}ms) ", *ns as f64 / 1e6);
            }
            println!();
        }
        survival_json.insert(tname.to_string(), json!({
            "cold_full_pct": 100.0 * cold_full_blk as f64 / cold_total_blocks as f64,
            "cold_full_compile_pct": 100.0 * cold_full_ns as f64 / cold_total_comp_ns as f64,
            "cold_idx0_pct": 100.0 * cold_idx0_blk as f64 / cold_total_blocks as f64,
            "cold_idx0_compile_pct": 100.0 * cold_idx0_ns as f64 / cold_total_comp_ns as f64,
            "cold_mid_pct": 100.0 * cold_mid_blk as f64 / cold_total_blocks as f64,
            "all_full_compile_pct": 100.0 * all_full_ns as f64 / all_total_comp_ns as f64,
            "first_complex_hist": {"full": idx_hist[0], "idx0": idx_hist[1], "idx1_3": idx_hist[2], "idx4_9": idx_hist[3], "idx10p": idx_hist[4]},
            "top20_bailouts": top_bail.iter().map(|(k, c, ns)| json!({"op": k, "cold_blocks": c, "cold_compile_ms": *ns as f64 / 1e6})).collect::<Vec<_>>(),
        }));
    }

    if let Some(exp_path) = export_cold_path {
        let mut f = BufWriter::new(File::create(exp_path).unwrap());
        f.write_all(b"T0CLD001").unwrap();
        let mut written = 0usize;
        for u in &cold_units {
            if u.decoded.insns == 0 || u.bytes.is_empty() || u.decoded.first_complex[0].is_some() {
                continue;
            }
            let is_s0 = 1u8;
            f.write_all(&u.execs.to_le_bytes()).unwrap();
            f.write_all(&u.rip.to_le_bytes()).unwrap();
            f.write_all(&(u.decoded.insns as u32).to_le_bytes()).unwrap();
            f.write_all(&[is_s0, 0, 0, 0]).unwrap();
            f.write_all(&(u.bytes.len() as u32).to_le_bytes()).unwrap();
            f.write_all(&u.bytes).unwrap();
            written += 1;
            if written >= 12000 {
                break;
            }
        }
        f.flush().unwrap();
        println!("Exported {written} real cold blocks to {}", exp_path.display());
    }

    // Breakeven simulation sweep
    let ks = [1u64, 2, 4, 8, 16, 32, 64];
    let mut sim_results = Vec::new();
    for (t, &tname) in tiers.iter().enumerate() {
        for &c_interp in c_interp_values {
            for &k in &ks {
                let whole = simulate(units, t, k, c_interp, &fresh_fit, false);
                let with_prefix = simulate(units, t, k, c_interp, &fresh_fit, true);
                sim_results.push(json!({
                    "tier": tname,
                    "c_interp": c_interp,
                    "K": k,
                    "whole_block": whole,
                    "prefix_suffix": with_prefix,
                }));
            }
        }
    }

    println!("\n--- Full K Sweep at Primary c_interp={:.1}ns ({label}, whole-block) ---", c_interp_values[0]);
    for t in 0..tiers.len() {
        for row in &sim_results {
            if row["tier"] == tiers[t] && (row["c_interp"].as_f64().unwrap() - c_interp_values[0]).abs() < 1e-6 {
                let kk = row["K"].as_u64().unwrap();
                let w = &row["whole_block"];
                let p = &row["prefix_suffix"];
                println!("  {:2} K={:<2}: sync={:+7.3}s (pfx {:+7.3}s) | async_ideal={:+7.3}s | async_blk={:+7.3}s | store={:4.1}% code={:4.1}% kills={:4.1}% marks={:4.1}% pages={:4.1}%",
                    tiers[t], kk,
                    w["sync_saved_s"].as_f64().unwrap(),
                    p["sync_saved_s"].as_f64().unwrap(),
                    w["async_fexc_hidden_saved_s"].as_f64().unwrap(),
                    w["async_per_block_saved_s"].as_f64().unwrap(),
                    w["avoided_store_pct"].as_f64().unwrap(),
                    w["avoided_code_bytes_pct"].as_f64().unwrap(),
                    w["avoided_kills_pct"].as_f64().unwrap(),
                    w["avoided_gpa_marks_pct"].as_f64().unwrap(),
                    w["avoided_unique_code_pages_pct"].as_f64().unwrap());
            }
        }
    }

    println!("\n--- Breakeven Sweep Highlights ({label}, whole-block vs prefix+suffix, seconds saved) ---");
    for &c_interp in c_interp_values {
        for t in 0..tiers.len() {
            let mut best_sync = (0u64, f64::NEG_INFINITY, 0.0f64);
            let mut best_async = (0u64, f64::NEG_INFINITY, 0.0f64);
            let mut best_ovl = (0u64, f64::NEG_INFINITY);
            for row in &sim_results {
                if row["tier"] == tiers[t] && (row["c_interp"].as_f64().unwrap() - c_interp).abs() < 1e-6 {
                    let kk = row["K"].as_u64().unwrap();
                    let s = row["whole_block"]["sync_saved_s"].as_f64().unwrap();
                    let sp = row["prefix_suffix"]["sync_saved_s"].as_f64().unwrap();
                    let a = row["whole_block"]["async_fexc_hidden_saved_s"].as_f64().unwrap();
                    let ap = row["prefix_suffix"]["async_fexc_hidden_saved_s"].as_f64().unwrap();
                    let o = row["whole_block"]["async_per_block_saved_s"].as_f64().unwrap();
                    if s > best_sync.1 { best_sync = (kk, s, sp); }
                    if a > best_async.1 { best_async = (kk, a, ap); }
                    if o > best_ovl.1 { best_ovl = (kk, o); }
                }
            }
            println!("  c={c_interp:5.1}ns {:2}: sync K={:<2} {:+7.3}s (pfx {:+7.3}s) | async_ideal K={:<2} {:+7.3}s (pfx {:+7.3}s) | async_blk K={:<2} {:+7.3}s",
                tiers[t], best_sync.0, best_sync.1, best_sync.2, best_async.0, best_async.1, best_async.2, best_ovl.0, best_ovl.1);
        }
    }
    println!("\n--- Secondary Savings Avoided ({label}, whole-block %) ---");
    for t in 0..tiers.len() {
        print!("  {:2}:", tiers[t]);
        for row in &sim_results {
            if row["tier"] == tiers[t] && (row["c_interp"].as_f64().unwrap() - c_interp_values[0]).abs() < 1e-6 {
                let kk = row["K"].as_u64().unwrap();
                let w = &row["whole_block"];
                print!(" [K={kk}: store={:.1}%,code={:.1}%,kills={:.1}%,marks={:.1}%,pages={:.1}%]",
                    w["avoided_store_pct"].as_f64().unwrap(),
                    w["avoided_code_bytes_pct"].as_f64().unwrap(),
                    w["avoided_kills_pct"].as_f64().unwrap(),
                    w["avoided_gpa_marks_pct"].as_f64().unwrap(),
                    w["avoided_unique_code_pages_pct"].as_f64().unwrap());
            }
        }
        println!();
    }

    json!({
        "label": label,
        "total_blocks": total_blocks,
        "total_compile_s": total_compile_ns as f64 / 1e9,
        "total_dyn_insns": total_dyn_insns as u64,
        "insns_quantiles": {
            "cold_all": qstats(&cold_insns),
            "hot_all": qstats(&hot_insns),
            "cold_jit": qstats(&cold_insns_by_reg[0]),
            "cold_bin": qstats(&cold_insns_by_reg[1]),
            "hot_jit": qstats(&hot_insns_by_reg[0]),
            "hot_bin": qstats(&hot_insns_by_reg[1]),
        },
        "linear_fit": {
            "fresh_total": {"n": fresh_fit.n, "fixed_ns": fresh_fit.fixed_ns, "slope_ns_per_insn": fresh_fit.slope_ns_per_insn, "r2": fresh_fit.r2},
            "fresh_fexc": {"n": fresh_fexc_fit.n, "fixed_ns": fresh_fexc_fit.fixed_ns, "slope_ns_per_insn": fresh_fexc_fit.slope_ns_per_insn, "r2": fresh_fexc_fit.r2},
            "mem_hit": {"n": mem_fit.n, "fixed_ns": mem_fit.fixed_ns, "slope_ns_per_insn": mem_fit.slope_ns_per_insn, "r2": mem_fit.r2},
        },
        "survival": survival_json,
        "entry_sources": entry_json,
        "sim_sweep": sim_results,
    })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut dump_dir: Option<PathBuf> = None;
    let mut serial_path: Option<PathBuf> = None;
    let mut export_cold: Option<PathBuf> = None;
    let mut out_json: Option<PathBuf> = None;
    let mut c_interp = 30.0f64;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => { i += 1; dump_dir = Some(PathBuf::from(&args[i])); }
            "--serial" => { i += 1; serial_path = Some(PathBuf::from(&args[i])); }
            "--export-cold" => { i += 1; export_cold = Some(PathBuf::from(&args[i])); }
            "--out-json" => { i += 1; out_json = Some(PathBuf::from(&args[i])); }
            "--c-interp" => { i += 1; c_interp = args[i].parse().expect("float"); }
            other => panic!("unknown arg {other}"),
        }
        i += 1;
    }
    let dir = dump_dir.expect("--dir required");
    let reqs = load_requests(&dir.join("requests.bin"));
    let blocks = load_blocks(&dir.join("blocks.bin"));
    let serial = serial_path.as_deref().map(parse_serial);

    let mut req_by_id: HashMap<u64, usize> = HashMap::with_capacity(reqs.len());
    let mut req_by_hash: HashMap<u64, usize> = HashMap::with_capacity(reqs.len());
    let mut total_req_ns = 0u64;
    let mut total_fexc_ns = 0u64;
    let mut req_sources = [0u64; 4];
    let mut step_only_reqs = 0u64;
    let mut step_only_ns = 0u64;
    for (idx, r) in reqs.iter().enumerate() {
        req_by_id.insert(r.req_id, idx);
        if !r.bytes.is_empty() {
            req_by_hash.entry(fnv1a64(&r.bytes)).or_insert(idx);
        }
        total_req_ns += r.total_ns;
        total_fexc_ns += r.fexc_ns;
        req_sources[r.source.min(3) as usize] += 1;
        if r.is_block == 0 {
            step_only_reqs += 1;
            step_only_ns += r.total_ns;
        }
    }

    // Index blocks by (epoch, block_id) and merge SHARE children onto parent records.
    let mut kind_counts = [0u64; 5];
    let mut idx_by_epoch_id: HashMap<(u64, u32), usize> = HashMap::with_capacity(blocks.len());
    for (idx, b) in blocks.iter().enumerate() {
        kind_counts[(b.kind as usize).min(4)] += 1;
        idx_by_epoch_id.insert((b.epoch, b.block_id), idx);
    }

    let mut parent_extra_execs: HashMap<usize, (u64, u64, u64, bool)> = HashMap::new(); // execs, code, rec, killed
    let mut merged_child: Vec<bool> = vec![false; blocks.len()];
    for (idx, b) in blocks.iter().enumerate() {
        if u64::from(b.kind) == tier0_kind::SHARE && b.parent_id != 0
            && let Some(&pidx) = idx_by_epoch_id.get(&(b.epoch, b.parent_id))
        {
            merged_child[idx] = true;
            let e = parent_extra_execs.entry(pidx).or_insert((0, 0, 0, false));
            e.0 = e.0.saturating_add(b.execs);
            e.1 += u64::from(b.baseline_code_bytes);
            e.2 += u64::from(b.baseline_rec_bytes);
            e.3 |= (b.killed & 7) != 0;
        }
    }

    let pgd_of = |cr3: u64| cr3 & 0x000f_ffff_ffff_f000u64;

    // Attribute each PGD (CR3 stripped of PCID/no-flush bits) to a process using serial SP-MAP or WTB-MAP
    let mut cr3_stats: BTreeMap<u64, (u64, u64, HashSet<u64>)> = BTreeMap::new();
    for b in &blocks {
        if (b.context & 3) == 3 {
            let pgd = pgd_of(b.cr3);
            let e = cr3_stats.entry(pgd).or_insert((0, 0, HashSet::new()));
            e.0 += 1;
            e.1 += b.execs;
            if e.2.len() < 4096 {
                e.2.insert(b.rip);
            }
        }
    }

    let mut cr3_to_pid: HashMap<u64, u32> = HashMap::new();
    let mut crit_cr3: Option<u64> = None;
    if let Some(ref ser) = serial {
        if !ser.procs.is_empty() {
            println!("\n=== Top CR3s vs /proc/*/maps ===");
            let mut rows: Vec<(u64, u64, u64, u32, usize, usize, String)> = Vec::new();
            for (&cr3, (nblk, nexec, sample_rips)) in &cr3_stats {
                let mut best: Option<(usize, usize, u64, u32, String)> = None;
                for p in ser.procs.values() {
                    let mut jit_hits = 0usize;
                    let mut all_hits = 0usize;
                    for &rip in sample_rips {
                        if let Some(m) = find_map(&p.maps, rip) {
                            all_hits += 1;
                            if m.is_jit {
                                jit_hits += 1;
                            }
                        }
                    }
                    let cpu = p.utime + p.stime;
                    // Rank primarily by executable VA coverage (`all_hits`), breaking ties on CPU usage (`utime + stime`).
                    let key = (all_hits, cpu, jit_hits);
                    if best.as_ref().map(|b| (b.1, b.2, b.0) < key).unwrap_or(true) {
                        best = Some((jit_hits, all_hits, cpu, p.pid, p.comm.clone()));
                    }
                }
                let (jh, ah, _cpu, pid, comm) = best.unwrap_or((0, 0, 0, 0, "unknown".into()));
                cr3_to_pid.insert(cr3, pid);
                rows.push((cr3, *nblk, *nexec, pid, jh, ah, comm));
            }
            rows.sort_by(|a, b| b.2.cmp(&a.2).then(b.1.cmp(&a.1)));
            for (cr3, nblk, nexec, pid, jh, ah, comm) in rows.iter().take(10) {
                println!("  cr3={cr3:#014x} blocks={nblk:7} execs={nexec:10} pid={pid:4} comm={comm:16} jit_hits={jh:4} map_hits={ah:4}");
            }
            // Pick highest-execs Isolated Web Co (or highest-execs CR3 overall).
            crit_cr3 = rows
                .iter()
                .find(|r| r.6.contains("Isolated Web") || r.6.contains("Web Content"))
                .or_else(|| rows.first())
                .map(|r| r.0);
        } else if !ser.wtb_maps.is_empty() {
            crit_cr3 = cr3_stats.iter().max_by_key(|(_, (_, ex, _))| *ex).map(|(&c, _)| c);
        }
    } else {
        crit_cr3 = cr3_stats.iter().max_by_key(|(_, (_, ex, _))| *ex).map(|(&c, _)| c);
    }

    let classify_region = |cpl: u8, cr3: u64, rip: u64, dirty: u8| -> Region {
        if cpl == 0 || rip >= 0xffff_8000_0000_0000 {
            return Region::Kernel;
        }
        if let Some(ref ser) = serial {
            let maps_opt = cr3_to_pid
                .get(&cr3)
                .and_then(|pid| ser.procs.get(pid))
                .map(|p| p.maps.as_slice())
                .or_else(|| (!ser.wtb_maps.is_empty()).then_some(ser.wtb_maps.as_slice()));
            if let Some(maps) = maps_opt
                && let Some(m) = find_map(maps, rip)
            {
                if m.is_binary {
                    return Region::Binary;
                }
                if m.is_jit {
                    return Region::Jit;
                }
            }
        }
        if dirty != 0 {
            Region::Jit
        } else {
            Region::OtherUser
        }
    };

    // Build logical Units + Decode cache by (context_bits32, rip, bytes) or simply per unit with fnv1a64+rip cache.
    let mut decode_cache: HashMap<(bool, u64, u64), DecodedBlock> = HashMap::new();
    let mut used_reqs: HashSet<u64> = HashSet::with_capacity(reqs.len());
    let mut units: Vec<Unit> = Vec::with_capacity(blocks.len());

    for (idx, b) in blocks.iter().enumerate() {
        if merged_child[idx] {
            continue;
        }
        let (extra_ex, extra_code, extra_rec, extra_kill) =
            parent_extra_execs.get(&idx).copied().unwrap_or((0, 0, 0, false));
        let execs = b.execs.saturating_add(extra_ex);

        let mut req_source = None;
        let mut entry = None;
        let mut total_ns = 0u64;
        let mut fexc_ns = 0u64;
        let mut bytes: Vec<u8> = Vec::new();
        let mut dirty = b.dirty_leaf;

        if u64::from(b.kind) == tier0_kind::POOL {
            if let Some(&ridx) = req_by_hash.get(&b.req_id) {
                bytes = reqs[ridx].bytes.clone();
            }
        } else if let Some(&ridx) = req_by_id.get(&b.req_id) {
            let r = &reqs[ridx];
            bytes = r.bytes.clone();
            dirty |= r.dirty_leaf;
            if u64::from(b.kind) == tier0_kind::PLACE && used_reqs.insert(r.req_id) {
                req_source = Some(r.source);
                entry = Some(r.entry);
                total_ns = r.total_ns;
                fexc_ns = r.fexc_ns;
            }
        }
        if bytes.len() > b.guest_bytes as usize && b.guest_bytes > 0 {
            bytes.truncate(b.guest_bytes as usize);
        }

        let b32 = context_bits32(b.context);
        let h = fnv1a64(&bytes);
        let decoded = decode_cache
            .entry((b32, b.rip, h))
            .or_insert_with(|| decode_block(&bytes, b.rip, b.context))
            .clone();
        let cpl = (b.context & 3) as u8;
        let mut decoded = decoded;
        // D1 (the design's first set) runs only CPL 3 64-bit code: kernel and 32-bit code keep today's path.
        if decoded.first_complex[4].is_none() && (cpl == 0 || b32) {
            decoded.first_complex[4] = Some(0);
            decoded.bailout[4] = Some(if b32 { "COMPAT32" } else { "CPL0" }.to_string());
        }
        let pgd = pgd_of(b.cr3);
        let region = classify_region(cpl, pgd, b.rip, dirty);
        // For PLACE superseded by SHARE, ignore DEAD on t0 itself if SHARE child survived (`extra_ex > 0`).
        let killed = if extra_ex > 0 {
            extra_kill || ((b.killed & 2) != 0)
        } else {
            (b.killed & 7) != 0
        };

        units.push(Unit {
            epoch: b.epoch,
            cr3: pgd,
            rip: b.rip,
            cpl,
            context: b.context,
            source_gpa: b.source_gpa,
            execs,
            kind: b.kind,
            req_source,
            entry,
            total_ns,
            fexc_ns,
            code_bytes: u64::from(b.baseline_code_bytes) + extra_code,
            rec_bytes: u64::from(b.baseline_rec_bytes) + extra_rec,
            killed,
            region,
            bytes,
            decoded,
        });
    }

    let placed_req_ns: u64 = units.iter().map(|u| u.total_ns).sum();
    let unplaced_block_reqs: Vec<&RequestRec> = reqs
        .iter()
        .filter(|r| r.is_block != 0 && !used_reqs.contains(&r.req_id))
        .collect();
    let unplaced_block_ns: u64 = unplaced_block_reqs.iter().map(|r| r.total_ns).sum();

    println!("=== Trace Totals ===");
    println!("requests.bin: {} total (fresh={}, mem_hit={}, disk_hit={}, other={}, step_only={}), total_ns={:.3}s (fexc={:.3}s), step_only_ns={:.3}s",
        reqs.len(), req_sources[0], req_sources[1], req_sources[2], req_sources[3], step_only_reqs,
        total_req_ns as f64 / 1e9, total_fexc_ns as f64 / 1e9, step_only_ns as f64 / 1e9);
    println!("blocks.bin:   {} total (PLACE={}, COPY={}, POOL={}, SHARE={}), logical_units={}, epochs={}",
        blocks.len(), kind_counts[1], kind_counts[2], kind_counts[3], kind_counts[4], units.len(),
        blocks.iter().map(|b| b.epoch).collect::<HashSet<_>>().len());
    println!("join audit:   placed_ns={:.3}s, unplaced_block_reqs={} ({:.3}s)",
        placed_req_ns as f64 / 1e9, unplaced_block_reqs.len(), unplaced_block_ns as f64 / 1e9);
    if let Some(ref ser) = serial {
        if let Some(sc) = ser.sp_score {
            println!("Speedometer serial: score={sc:.3}, wallMs={:?}", ser.sp_wall_ms);
        }
        if let Some(gm) = ser.wtb_geomean {
            println!("Web Tooling serial: geomean={gm:.3} runs/s, uptime={:?}s", ser.wtb_uptime_s);
        }
    }

    // Build c_interp sweep grid: put calibrated c_interp FIRST, then {0.5x, 2x, 15, 30, 60, 100}.
    let mut c_grid = vec![c_interp];
    for c in [0.5 * c_interp, 2.0 * c_interp, 15.0, 30.0, 60.0, 100.0] {
        if !c_grid.iter().any(|&x| (x - c).abs() < 1e-6) {
            c_grid.push(c);
        }
    }

    // Compile waits per vCPU (waits.txt: every translate request, host side, exit to reply).
    let mut waits_json = Vec::new();
    if let Ok(text) = fs::read_to_string(dir.join("waits.txt")) {
        println!("\n=== Translate waits per vCPU (host side; log2-ns buckets) ===");
        for line in text.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 5 {
                continue;
            }
            let (v, kind, count, total): (u64, &str, u64, u64) = (f[0].parse().unwrap(), f[1], f[2].parse().unwrap(), f[3].parse().unwrap());
            let buckets: Vec<u64> = f[4].split(',').map(|x| x.parse().unwrap()).collect();
            // Quantile upper bounds from the buckets (bucket b's upper edge is 2^b ns).
            let q = |p: f64| -> f64 {
                let target = (count as f64 * p).ceil() as u64;
                let mut acc = 0u64;
                for (b, &n) in buckets.iter().enumerate() {
                    acc += n;
                    if acc >= target.max(1) {
                        return (1u64 << b) as f64;
                    }
                }
                0.0
            };
            // Share of total wait time in waits >= 16 us (bucket 15 holds [16384, 32768) ns: an approximation by bucket mid).
            let mut long_ns = 0f64;
            let mut long_n = 0u64;
            for (b, &n) in buckets.iter().enumerate().filter(|(b, _)| *b >= 15) {
                long_n += n;
                long_ns += n as f64 * 0.75 * (1u64 << b) as f64;
            }
            println!("  vcpu {v} {kind:5}: n={count:9} total={:8.3}s mean={:7.2}us p50<={:7.1}us p90<={:7.1}us p99<={:8.1}us p999<={:8.1}us >=16us: n={long_n} (~{:.3}s)",
                total as f64 / 1e9, total as f64 / count.max(1) as f64 / 1e3, q(0.5) / 1e3, q(0.9) / 1e3, q(0.99) / 1e3, q(0.999) / 1e3, long_ns / 1e9);
            let hist: Vec<Value> = buckets.iter().enumerate().filter(|(_, n)| **n > 0)
                .map(|(b, &n)| json!({"lt_ns": 1u64 << b, "n": n})).collect();
            waits_json.push(json!({"vcpu": v, "kind": kind, "count": count, "total_s": total as f64 / 1e9,
                "p50_le_us": q(0.5) / 1e3, "p90_le_us": q(0.9) / 1e3, "p99_le_us": q(0.99) / 1e3, "p999_le_us": q(0.999) / 1e3, "hist": hist}));
        }
    }

    let all_refs: Vec<&Unit> = units.iter().collect();
    let all_json = summarize_units("ALL_UNITS", &all_refs, &c_grid, if crit_cr3.is_none() { export_cold.as_deref() } else { None });

    let mut crit_json = Value::Null;
    if let Some(ccr3) = crit_cr3 {
        let crit_refs: Vec<&Unit> = units.iter().filter(|u| u.cr3 == ccr3).collect();
        let label = format!("CRIT_CR3({ccr3:#x})");
        crit_json = summarize_units(&label, &crit_refs, &c_grid, export_cold.as_deref());
    }

    if let Some(path) = out_json {
        let report = json!({
            "requests_total": reqs.len(),
            "requests_total_s": total_req_ns as f64 / 1e9,
            "requests_fexc_s": total_fexc_ns as f64 / 1e9,
            "blocks_total": blocks.len(),
            "logical_units": units.len(),
            "placed_compile_s": placed_req_ns as f64 / 1e9,
            "unplaced_block_reqs": unplaced_block_reqs.len(),
            "unplaced_block_s": unplaced_block_ns as f64 / 1e9,
            "crit_cr3": crit_cr3.map(|c| format!("{c:#x}")),
            "waits": waits_json,
            "all": all_json,
            "crit": crit_json,
        });
        fs::write(&path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
        println!("Wrote JSON summary to {}", path.display());
    }
}
