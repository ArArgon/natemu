//! The recorded admission corpus (`tests/admission-corpus`, built by `tools/fexc/admission_corpus.py` from one recorded
//! boot's requests): admission's every result on it, digested, must be the digest kept beside it. So a change meant to
//! leave admission's answers alone (a faster form of the same checks) is shown to: each object is admitted under the modes
//! admission tells apart (the code-shape check off, as in production, and on; for 32-bit code the CPL-3 and limited-FS/GS
//! variants), and so is each of a set of mutants of it (bytes of its header, tables and code and of its guest bytes
//! changed, PC entries and site fields moved, a literal slot fallen or branched into or moved into the code region), most of
//! them refused: a result is the admitted form (object, link points and
//! every other field) or the refusal's message.
//!
//! A change meant to alter what admission admits or refuses, or how it says so, reseeds the digests:
//! `NATEMU_ADMISSION_CORPUS_RESEED=1 cargo test -p natemu-host --lib recorded_corpus` rewrites the file (and fails, so a
//! reseed is never a silent pass); the change says why in its commit.
use super::{Admitted, User32, admit_user, record};
use natemu_abi::code_object::{self as object, Header, Reloc, Site};
use std::io::Read;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/admission-corpus");

struct Entry {
    flags: u8,
    rip: u64,
    source: Vec<u8>,
    object: Vec<u8>,
}

fn entries() -> Vec<Entry> {
    let packed = std::fs::read(format!("{DIR}/boot.corpus")).unwrap();
    let mut b = Vec::new();
    flate2::read::ZlibDecoder::new(&packed[..]).read_to_end(&mut b).unwrap();
    assert_eq!(&b[..8], b"NATADMC1");
    let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as usize;
    let (n, mut o) = (u32_at(8), 12);
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let (flags, rip) = (b[o], u64::from_le_bytes(b[o + 1..o + 9].try_into().unwrap()));
        let (s, j) = (u32_at(o + 9), u32_at(o + 13));
        o += 17;
        out.push(Entry { flags, rip, source: b[o..o + s].to_vec(), object: b[o + s..o + s + j].to_vec() });
        o += s + j;
    }
    assert_eq!(o, b.len());
    out
}

/// FNV-1a, 64 bits: a digest that never changes with the toolchain.
fn fnv(h: &mut u64, bytes: &[u8]) {
    for &x in bytes {
        *h = (*h ^ u64::from(x)).wrapping_mul(0x0100_0000_01b3);
    }
}

fn digest(h: &mut u64, r: &Result<Admitted, String>) {
    match r {
        Ok(a) => {
            // (Every field, by name: a field added to Admitted must be added here.)
            let Admitted { object, guest_bytes, guest_insns, end_reason, links, dispatch_exit, rep_self, sti_first, bulk, last } = a;
            fnv(h, b"ok");
            fnv(h, object);
            let rest = format!("{guest_bytes} {guest_insns} {end_reason} {links:?} {dispatch_exit:?} {rep_self:?} {sti_first} {bulk} {last}");
            fnv(h, rest.as_bytes());
        }
        Err(e) => {
            fnv(h, b"refused");
            fnv(h, e.as_bytes());
        }
    }
}

/// A small deterministic generator (the mutants depend on the object alone).
struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n.max(1)
    }
}

/// The mutants of `e`: (object, source) pairs.
fn mutants(e: &Entry) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut seed = 0xcbf2_9ce4_8422_2325;
    fnv(&mut seed, &e.object);
    let mut rng = Rng(seed);
    let o = &e.object;
    let mut out = Vec::new();
    if o.len() < size_of::<Header>() {
        return out;
    }
    let h: Header = record(o, 0);
    let (code, code_end) = (h.code_offset as usize, (h.code_offset + h.code_size) as usize);
    let flip = |o: &[u8], at: usize, rng: &mut Rng| {
        let mut m = o.to_vec();
        m[at] ^= (rng.below(255) + 1) as u8;
        m
    };
    // Bytes anywhere in the header, the code and the tables after it.
    let mut regions = vec![(0, size_of::<Header>()), (code, code_end), (code_end, o.len()), (code_end, o.len())];
    regions.retain(|&(lo, hi)| lo < hi && hi <= o.len());
    for (lo, hi) in regions {
        for _ in 0..2 {
            let at = lo + rng.below(hi - lo);
            out.push((flip(o, at, &mut rng), e.source.clone()));
        }
    }
    // A PC entry (FEX's RIP stream, rewritten in its encoding) or a field of a site moved by a small amount (the PC entries'
    // and the sites' offsets, which the scans and searches over them read).
    let mut pcs = 0;
    let stream = object::pc_entries(o.get(code..code_end).unwrap_or(&[]), h.code_region_end, |_| pcs += 1).is_ok();
    if stream && pcs != 0 {
        for _ in 0..3 {
            let (k, guest) = (rng.below(pcs), rng.below(2) == 1);
            let delta = [1u32, 4, u32::MAX, u32::MAX - 3][rng.below(4)];
            let m = super::with_pc_entries(o, |p| {
                let f = if guest { &mut p[k].guest_offset } else { &mut p[k].native_offset };
                *f = f.wrapping_add(delta);
            });
            out.push((m, e.source.clone()));
        }
    }
    let (offset, count, size) = (h.sites_offset as usize, h.sites_count as usize, size_of::<Site>());
    if count != 0 && offset + count * size <= o.len() {
        for _ in 0..3 {
            let at = offset + rng.below(count) * size + 4 * rng.below(size.min(16) / 4);
            let mut m = o.clone();
            let v = u32::from_le_bytes(m[at..at + 4].try_into().unwrap());
            let delta = [1u32, 4, u32::MAX, u32::MAX - 3][rng.below(4)];
            m[at..at + 4].copy_from_slice(&v.wrapping_add(delta).to_le_bytes());
            out.push((m, e.source.clone()));
        }
    }
    // The word before a literal slot (data in the code region, never decoded) made a `nop` falling into it, or a `b` to it:
    // both refused (fall-through into data, a branch to no instruction), so the slot's words must read as no instruction.
    let relocs = h.relocs_offset as usize..h.relocs_offset as usize + h.relocs_count as usize * size_of::<Reloc>();
    if relocs.end <= o.len() {
        let slots = (0..h.relocs_count as usize)
            .map(|i| record::<Reloc>(o, relocs.start + i * size_of::<Reloc>()))
            .filter(|r| r.kind == object::RELOC_GUEST_RIP_LITERAL && r.offset >= 4 && code + r.offset as usize + 4 <= code_end);
        for r in slots.take(2) {
            for word in [natemu_abi::execution::NOP, 0x1400_0001] {
                let (mut m, at) = (o.clone(), code + r.offset as usize - 4);
                m[at..at + 4].copy_from_slice(&word.to_le_bytes());
                out.push((m, e.source.clone()));
            }
        }
        // FEX puts the literal slot after the code region; moved inside it (its 8 bytes zeroed there, as a slot is before
        // admission fills it), the slot's words are data among the region's words: the rules around it (what falls or
        // branches into it, the words decoded) run on them.
        let region = h.code_region_end as usize;
        let first = (0..h.relocs_count as usize).find(|&i| record::<Reloc>(o, relocs.start + i * size_of::<Reloc>()).kind == object::RELOC_GUEST_RIP_LITERAL);
        if let Some(i) = first.filter(|_| region >= 16) {
            for _ in 0..2 {
                let k = 4 * (1 + rng.below(region / 4 - 3));
                let mut m = o.clone();
                m[code + k..code + k + 8].fill(0);
                let at = relocs.start + i * size_of::<Reloc>();
                m[at..at + 4].copy_from_slice(&(k as u32).to_le_bytes());
                out.push((m, e.source.clone()));
            }
        }
    }
    // A guest byte changed (branch targets, the CLI/STI/VERW/RDTSC forms, a 32-bit block's FS/GS operands).
    if !e.source.is_empty() {
        let mut s = e.source.clone();
        let at = rng.below(s.len().min(h.guest_bytes as usize).max(1));
        s[at] ^= (rng.below(255) + 1) as u8;
        out.push((o.clone(), s));
    }
    out
}

/// The digest of every result of admission for `e` and its mutants; and whether `e` itself is admitted in production.
/// `other`, another entry, is admitted before `e` and before each mutant (its results are its own entry's): so whatever one
/// object could leave behind for the next one is there when `e` is admitted, from an object of another layout.
fn results(e: &Entry, other: &Entry) -> (u64, bool) {
    let (bits32, cpl0) = (e.flags & 1 != 0, e.flags & 2 != 0);
    let recorded = User32 { cpl3: true, limited: [e.flags & 4 != 0, e.flags & 8 != 0] };
    let users: Vec<User32> = if bits32 {
        vec![recorded, User32 { cpl3: true, limited: [true; 2] }, User32 { cpl3: true, limited: [false; 2] }, User32 { cpl3: false, limited: [false; 2] }]
    } else {
        vec![recorded]
    };
    let mut h = 0xcbf2_9ce4_8422_2325;
    let mut admitted = false;
    let mut all = |object: &[u8], source: &[u8], h: &mut u64, first: bool| {
        for shape in [false, true] {
            for &u in &users {
                // (A test build checks arithmetic overflow: admission as the corpus was seeded overflows on some mutants, in the x87
                // stub length it computes before it checks the stub, which a release build wraps and then never reads. A
                // panic is a result like the others: the same one must stay where it was.)
                let r = std::panic::catch_unwind(|| admit_user(object, e.rip, source, u64::MAX, shape, cpl0, bits32, u))
                    .unwrap_or_else(|_| Err("panicked".into()));
                if first && !shape && u == recorded {
                    admitted = r.is_ok();
                }
                digest(h, &r);
            }
        }
    };
    let other = || {
        let bits32 = other.flags & 1 != 0;
        let _ = std::panic::catch_unwind(|| admit_user(&other.object, other.rip, &other.source, u64::MAX, false, other.flags & 2 != 0, bits32, User32 { cpl3: true, limited: [false; 2] }));
    };
    other();
    all(&e.object, &e.source, &mut h, true);
    for (object, source) in mutants(e) {
        other();
        all(&object, &source, &mut h, false);
    }
    (h, admitted)
}

#[test]
fn recorded_corpus() {
    let entries = entries();
    // (Quiet while admission's own panics are caught, then the default hook again for this test's verdict.)
    std::panic::set_hook(Box::new(|_| {}));
    let got: Vec<(u64, bool)> = (0..entries.len()).map(|i| results(&entries[i], &entries[(i + 1) % entries.len()])).collect();
    drop(std::panic::take_hook());
    let text: String = got.iter().enumerate().map(|(i, (d, _))| format!("{i} {d:016x}\n")).collect();
    let path = format!("{DIR}/boot.digests");
    if std::env::var_os("NATEMU_ADMISSION_CORPUS_RESEED").is_some() {
        std::fs::write(&path, &text).unwrap();
        panic!("reseeded {path} ({} entries): run again without NATEMU_ADMISSION_CORPUS_RESEED", entries.len());
    }
    // (The corpus is real code: nearly all of it is admitted as recorded, in production.)
    let admitted = got.iter().filter(|(_, a)| *a).count();
    assert!(admitted * 100 >= entries.len() * 95, "only {admitted} of {} recorded objects admitted", entries.len());
    let want = std::fs::read_to_string(&path).unwrap();
    let differ: Vec<&str> = text.lines().zip(want.lines()).filter(|(a, b)| a != b).map(|(a, _)| a).collect();
    assert!(
        differ.is_empty() && text.lines().count() == want.lines().count(),
        "admission's results differ from the recorded ones for {} of {} corpus entries (index, digest now): {:?}",
        differ.len(),
        entries.len(),
        &differ[..differ.len().min(10)]
    );
}

/// Shared-code plan chunk 3: the private tail's encoder (`natemu_abi::execution::tail_word`) over every object of the
/// corpus that admission admits as recorded, its code placed 1 MiB into the code area and copied into the tail slot as the
/// resident's `cache::tail` copies it (its exit words stop words, every other word moved): no word is refused, so no
/// word of these producer objects requires the fallback at this placement. The runtime's placed split stubs and hot copies
/// are exercised by the system cases. Prints the PC-relative forms encountered and where they point.
#[test]
fn tail_encoder_on_the_corpus() {
    use natemu_abi::execution::{cache, tail_word};
    let entries = entries();
    let (code, to) = ((cache::HEAD_BYTES + (1 << 20)) as u64, cache::TAIL as u64);
    let (mut blocks, mut words, mut refused) = (0, 0, Vec::new());
    let mut forms = std::collections::BTreeMap::<&str, [u64; 2]>::new();
    std::panic::set_hook(Box::new(|_| {}));
    for (i, e) in entries.iter().enumerate() {
        let (bits32, cpl0) = (e.flags & 1 != 0, e.flags & 2 != 0);
        let u = User32 { cpl3: true, limited: [e.flags & 4 != 0, e.flags & 8 != 0] };
        let Ok(Ok(a)) = std::panic::catch_unwind(|| admit_user(&e.object, e.rip, &e.source, u64::MAX, false, cpl0, bits32, u)) else {
            continue;
        };
        let h: Header = record(&a.object, 0);
        let size = u64::from(h.code_region_end.min(h.code_size) & !3);
        let at = h.code_offset as usize;
        let w = |o: u64| u32::from_le_bytes(a.object[at + o as usize..at + o as usize + 4].try_into().unwrap());
        let mut stops: Vec<u64> = a.links.iter().filter(|p| p.offset != 0).flat_map(|p| [u64::from(p.offset), natemu_abi::pic::svc_slot(w, p)]).collect();
        stops.extend(a.dispatch_exit.map(u64::from));
        blocks += 1;
        for o in (0..size).step_by(4).filter(|o| !stops.contains(o)) {
            words += 1;
            let word = w(o);
            let form: Option<&str> = match word {
                x if x & 0xfc00_0000 == 0x1400_0000 => Some("b"),
                x if x & 0xfc00_0000 == 0x9400_0000 => Some("bl"),
                x if x & 0xff00_0000 == 0x5400_0000 => Some("b.cond"),
                x if x & 0x7e00_0000 == 0x3400_0000 => Some("cbz"),
                x if x & 0x7e00_0000 == 0x3600_0000 => Some("tbz"),
                x if x & 0x3b00_0000 == 0x1800_0000 => Some("ldr literal"),
                x if x & 0x9f00_0000 == 0x1000_0000 => Some("adr"),
                x if x & 0x9f00_0000 == 0x9000_0000 => Some("adrp"),
                x if x & 0xfe00_0000 == 0xd600_0000 => Some("register branch"),
                _ => None,
            };
            let out = std::cell::Cell::new(false);
            let map = |t: u64| {
                if t >= code && t < code + size {
                    to + (t - code)
                } else {
                    out.set(true);
                    t
                }
            };
            let moved = tail_word(word, code + o, to + o, map, || {
                (0..h.relocs_count).any(|index| {
                    let reloc: Reloc = record(&a.object, h.relocs_offset as usize + index as usize * size_of::<Reloc>());
                    reloc.kind == object::RELOC_PROBE_BRANCH && u64::from(reloc.offset) == o + 4
                })
            });
            let out = out.get();
            if let Some(form) = form {
                forms.entry(form).or_default()[usize::from(out)] += 1;
            }
            if moved.is_none() {
                refused.push(format!("entry {i} offset {o:#x}: {word:#010x} ({})", form.unwrap_or("other")));
            }
        }
    }
    drop(std::panic::take_hook());
    println!("{blocks} blocks, {words} words copied; PC-relative forms (inside the code, outside): {forms:?}");
    assert!(blocks > 1000, "only {blocks} blocks admitted");
    assert!(refused.is_empty(), "{} words with no tail form: {:?}", refused.len(), &refused[..refused.len().min(10)]);
}
