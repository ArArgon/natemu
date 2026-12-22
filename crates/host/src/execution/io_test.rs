//! Opt-in private scheduling controls, absent from ordinary host builds. No guest RAM access.
use super::*;
pub use cache::io_test::*;
fn word(memory: &Memory, v: usize, at: usize) -> &AtomicU64 {
    global_u64(memory, BASE + v * STRIDE + at)
}
/// One-shot tagged hold; one driver controller owns arming/release. Drop releases every hold.
pub struct Hooks<'a> {
    backing: &'a Backing,
    sequence: std::cell::Cell<u64>,
}
impl<'a> Hooks<'a> {
    pub fn new(backing: &'a Backing) -> Self {
        Self {
            backing,
            sequence: std::cell::Cell::new(
                (0..=HOST)
                    .map(|v| word(&backing.memory, v, RELEASE).load(SeqCst) >> 8)
                    .max()
                    .unwrap_or(0),
            ),
        }
    }
    pub fn arm(&self, v: usize, point: u64) -> Result<u64> {
        if v > HOST
            || !matches!(
                point,
                BEFORE_QUIET
                    | AFTER_WITHDRAW
                    | AFTER_ACK
                    | BEFORE_SPLIT
                    | BEFORE_GRANT
                    | AFTER_GRANT
                    | AFTER_PRECHECK
                    | BEFORE_RECHECK
                    | BEFORE_PUBLISH
                    | MISS_FAST_CHECK
                    | MAPPED_BEFORE_INSTALL
                    | SPLIT_BEFORE_ASK
                    | IN_SPLIT_LOCK
                    | SPLIT_WAITED
                    | HOST_FLUSH_AFTER_REQUEST
                    | BEFORE_SERVE_DROPS
                    | AFTER_STORE_RETRY
                    | BEFORE_STORE_FALLBACK
                    | BEFORE_LINKER_SOURCE
                    | POOLED_BEFORE_DRAIN
            )
        {
            return Err("invalid I/O test hook".into());
        }
        let sequence = self.sequence.get() + 1;
        self.sequence.set(sequence);
        let tag = sequence * 256 + point;
        if word(&self.backing.memory, v, ARM)
            .compare_exchange(0, tag, SeqCst, SeqCst)
            .is_err()
        {
            return Err("I/O test hook already armed".into());
        }
        Ok(tag)
    }
    pub fn get(&self, v: usize, at: usize) -> u64 {
        assert!(v <= HOST && at < STRIDE && at % 8 == 0);
        word(&self.backing.memory, v, at).load(SeqCst)
    }
    pub fn release(&self, v: usize, tag: u64) {
        word(&self.backing.memory, v, RELEASE).fetch_max(tag, SeqCst);
    }
    /// Fast-miss tests: posts `event` to vCPU `v` without ringing its doorbell (a ring taken at the `eret` would hide a fast path
    /// that skipped its event check).
    pub fn post_quiet(&self, v: usize, event: u64) -> bool {
        super::post(&self.backing.memory, v, event, false)
    }
    /// Leaves vCPU `v` a Hyper-V global flush to serve, as a peer's `HvCallFlushVirtualAddressSpace` does, without
    /// ringing its doorbell.
    pub fn post_global_flush(&self, v: usize) {
        self.hv_tlb(v, std::mem::offset_of!(cache::HvTlb, req_global)).fetch_add(1, SeqCst);
        record_word(&self.backing.memory, v, None).fetch_or(cache::HV_TLB, SeqCst);
    }
    pub fn global_flush_served(&self, v: usize) -> bool {
        let at = |field| self.hv_tlb(v, field).load(SeqCst);
        at(std::mem::offset_of!(cache::HvTlb, ack_global)) >= at(std::mem::offset_of!(cache::HvTlb, req_global))
    }
    fn hv_tlb(&self, v: usize, field: usize) -> &AtomicU64 {
        let vcpu = std::mem::offset_of!(cache::HvGlobal, vcpus) + v * std::mem::size_of::<cache::HvVcpu>();
        global_u64(&self.backing.memory, cache::HV_MSRS + vcpu + std::mem::offset_of!(cache::HvVcpu, tlb) + field)
    }
    /// Fast-miss tests: writes `bytes` at guest-physical `gpa`, then posts each page it touches to the vCPUs holding translations of
    /// it with no doorbell (as a peer's store or a device's windowless copy posts, minus the kick).
    pub fn rewrite_quiet(&self, gpa: u64, bytes: &[u8]) -> bool {
        let Some(at) = self.backing.ram.range(gpa, bytes.len() as u64) else {
            return false;
        };
        // SAFETY: `range` checked the span lies in installed RAM; the vCPU is held at a test point and no peer runs.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at, bytes.len()) };
        std::sync::atomic::fence(SeqCst);
        for page in (gpa >> 12)..=((gpa + bytes.len() as u64 - 1) >> 12) {
            let peers = super::io::clear_marks(&self.backing.memory, page as usize);
            super::io::store_bump_begin(&self.backing.memory, self.backing.store_offset, self.backing.store);
            if super::io::store_bump_gen(&self.backing.memory, self.backing.store_offset, self.backing.store, page as usize) {
                self.backing.host_flush();
            }
            if peers != 0 {
                super::io::post_page(&self.backing.memory, page as usize, peers, self.backing.n);
            }
            super::io::store_bump_end(&self.backing.memory, self.backing.store_offset, self.backing.store);
        }
        true
    }
    /// A guest-physical doubleword (the test programs' signal and acknowledgement words).
    pub fn guest_u64(&self, gpa: u64) -> Option<u64> {
        self.backing.ram.read::<u64>(gpa)
    }
    pub fn set_guest_u64(&self, gpa: u64, value: u64) -> bool {
        self.backing.ram.write::<u64>(gpa, value)
    }
    pub fn shadows(&self, v: usize) -> bool {
        record_word(&self.backing.memory, v, None).load(SeqCst) & cache::SHADOWS != 0
    }
    pub fn resets(&self, v: usize) -> u64 {
        global_u64(&self.backing.memory, cache::RESETS + v * 8).load(SeqCst)
    }
    pub fn split_gen(&self, gpa: u64) -> u64 {
        let stripe = ((gpa >> 12) as usize) & (cache::SPLIT_GEN_LEN - 1);
        global_u64(&self.backing.memory, cache::SPLIT_GEN + stripe * 8).load(SeqCst)
    }
    pub fn holding(&self, v: usize) -> u64 {
        global_u64(&self.backing.memory, cache::SPLIT + (3 + v) * 8).load(SeqCst)
    }
    pub fn writers(&self, v: usize, gpa: u64) -> bool {
        let page = (gpa >> 12) as usize;
        let (index, shift) = cache::mask_location(page);
        let word = global_u64(&self.backing.memory, cache::WRITABLE_PAGES + index * 8).load(SeqCst);
        (cache::mask_peers(word, shift) & (1 << v)) != 0
    }
    pub fn code_marked(&self, v: usize, gpa: u64) -> bool {
        let page = (gpa >> 12) as usize;
        let (index, shift) = cache::mask_location(page);
        let word = global_u64(&self.backing.memory, cache::CODE_PAGES + index * 8).load(SeqCst);
        (cache::mask_peers(word, shift) & (1 << v)) != 0
    }
    pub fn stale_marked(&self, v: usize, gpa: u64) -> bool {
        let page = (gpa >> 12) as usize;
        (record_word(&self.backing.memory, v, Some(page / 64)).load(SeqCst) & (1 << (page % 64))) != 0
    }
    pub fn page_block_head(&self, v: usize, gpa: u64) -> u32 {
        let page = (gpa >> 12) as usize;
        let head = self
            .backing
            .vcpu(v)
            .read_record::<u32>(cache::LOOKUP_OFFSET + cache::PAGE_L1_HEADS + 4 * page);
        if head == 0 {
            return head;
        }
        self.backing
            .vcpu(v)
            .read_record::<cache::L1FrameItem>(
                cache::LOOKUP_OFFSET
                    + cache::L1_ARENA
                    + (head as usize - 1) * std::mem::size_of::<cache::L1FrameItem>(),
            )
            .block_id
    }
    pub fn block_flags_and_state(&self, v: usize, id: u32) -> (u32, u32) {
        let meta = u64::from(id) << 4;
        let b: cache::Block = self
            .backing
            .vcpu(v)
            .read_record(cache::META_OFFSET + meta as usize);
        (b.flags, b.state)
    }
    pub fn drop_slot(&self, v: usize, slot: usize) -> u64 {
        assert!(v < self.backing.n && slot < cache::DROP_SLOTS);
        global_u64(
            &self.backing.memory,
            cache::RECORDS
                + v * std::mem::size_of::<cache::Record>()
                + std::mem::offset_of!(cache::Record, drops)
                + slot * 8,
        )
        .load(SeqCst)
    }
    pub fn abort(&self) {
        for v in 0..=HOST {
            word(&self.backing.memory, v, ARM).store(0, SeqCst);
            word(&self.backing.memory, v, RELEASE)
                .fetch_max(self.sequence.get() * 256 + 255, SeqCst);
        }
    }
}
impl Drop for Hooks<'_> {
    fn drop(&mut self) {
        self.abort();
    }
}
pub(super) fn point(memory: &Memory, point: u64) {
    let tag = word(memory, HOST, ARM).load(SeqCst);
    if tag & 255 != point
        || word(memory, HOST, ARM)
            .compare_exchange(tag, 0, SeqCst, SeqCst)
            .is_err()
    {
        return;
    }
    word(memory, HOST, HITS).fetch_add(1, SeqCst);
    word(memory, HOST, REACHED).store(tag, SeqCst);
    let began = Instant::now();
    while word(memory, HOST, RELEASE).load(SeqCst) < tag {
        if began.elapsed() > Duration::from_secs(5) {
            word(memory, HOST, TIMEOUT).store(tag, SeqCst);
            break;
        }
        std::thread::yield_now();
    }
}
