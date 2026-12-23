// BSD 3-Clause License
//
// Copyright (c) 2024, Parallel Systems Architecture Laboratory (PARSA), EPFL.
// All rights reserved.
//
// Redistribution and use in source and binary forms, with or without
// modification, are permitted provided that the following conditions are met:
//
// 1. Redistributions of source code must retain the above copyright notice, this
//    list of conditions and the following disclaimer.
//
// 2. Redistributions in binary form must reproduce the above copyright notice,
//    this list of conditions and the following disclaimer in the documentation
//    and/or other materials provided with the distribution.
//
// 3. Neither the name of the PARSA, EPFL
//    nor the names of its contributors may be used to endorse or promote
//    products derived from this software without specific prior written
//    permission.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
// AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
// IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
// DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
// FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
// DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
// SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
// CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
// OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
// OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

// Separate TLB model for gem5, enabled by parameter::GEM5_COMPATIBILITY.
// Unlike the default model, each entry keeps its real page size, and a hit compares
// only the VPN at that page size and the ASID (as gem5's TlbEntry::match does).
//
// The L2 TLB is what gem5 restores (cpu.mmu.l2_shared). The L1 ITLB and DTLB are
// there to filter its accesses: like gem5's, the L2 TLB only sees L1 misses, so its
// LRU order would be wrong without them.

use serde::{Deserialize, Serialize};

use super::{MMUFlushMode, tlb::AddressSpaceID};
use crate::arch::{self, MiscRegs};

// Page-size shifts, in the order gem5 looks them up (smallest first).
const PAGE_SHIFTS: [u8; 3] = [12, 21, 30];

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Gem5TLBEntry {
    pub valid: bool,
    pub ts: u64,
    pub asid: AddressSpaceID,
    pub vpn: u64,
    pub ppn: u64,
    pub n: u8,
    pub misc_regs: MiscRegs,
}

impl Gem5TLBEntry {
    fn covers(&self, va: u64) -> bool {
        (va >> self.n) == self.vpn
    }

    fn covers_any_4k_page(&self, start_vpn: u64, page_count: u64) -> bool {
        let first = self.vpn << (self.n - 12);
        let pages = 1 << (self.n - 12);
        first < start_vpn + page_count && start_vpn < first + pages
    }

    fn is_flushed_by(&self, mode: &MMUFlushMode) -> bool {
        match *mode {
            MMUFlushMode::All => true,
            MMUFlushMode::ByASID(asid) => self.asid == asid,
            MMUFlushMode::ByVPN(vpn, page_count) => self.covers_any_4k_page(vpn, page_count),
            // As in ARM (TLBI VAE1) and gem5: global entries for the page are
            // removed too, so match the ASID the way a lookup does.
            MMUFlushMode::ByVPNAndASID(vpn, page_count, asid) => {
                self.asid.check(&asid) && self.covers_any_4k_page(vpn, page_count)
            }
            // As gem5's range TLBIs (TLBIRMVA::matchEntry): only entries of the
            // level in the TTL hint. Level 3 maps 4 KiB, 2 maps 2 MiB, 1 maps 1 GiB.
            MMUFlushMode::ByVPNAtLevel(vpn, page_count, asid, level) => {
                let entry_level = match self.n {
                    12 => 3,
                    21 => 2,
                    _ => 1,
                };
                entry_level == level
                    && asid.map_or(true, |asid| self.asid.check(&asid))
                    && self.covers_any_4k_page(vpn, page_count)
            }
        }
    }

    fn walk<ARCH: arch::ISA>(va: u64, asid: AddressSpaceID, ts: u64) -> Self {
        let walk = ARCH::ptw(va);
        let n: u8 = match walk.page_size {
            arch::PageSize::_4KB => 12,
            arch::PageSize::_2MB => 21,
            arch::PageSize::_1GB => 30,
        };

        Self {
            valid: true,
            ts,
            asid: if walk.is_global {
                AddressSpaceID::Global
            } else {
                asid
            },
            vpn: va >> n,
            ppn: walk.paddr >> n,
            n,
            misc_regs: ARCH::get_misc_regs(),
        }
    }
}

// One set: WAYS slots, like gem5's ways. An empty slot holds an entry with
// `valid == false`, as in gem5's TlbEntry. An invalidated entry leaves its
// slot empty and nothing moves; a new entry takes the lowest empty slot, and
// in a full set the least recently used entry, the lowest slot on a tie. The
// slot number is then gem5's way number, and LRU ties are broken as in gem5
// (LRU::getVictim keeps the first of equal stamps, and an empty way has stamp
// 0, older than any entry). `empty` counts the empty slots, so that a full
// set does not search for one.
#[derive(Debug, Clone)]
struct Gem5TLBSet<const WAYS: usize> {
    slots: Vec<Gem5TLBEntry>,
    empty: usize,
}

const EMPTY_SLOT: Gem5TLBEntry = Gem5TLBEntry {
    valid: false,
    ts: 0,
    asid: AddressSpaceID::Global,
    vpn: 0,
    ppn: 0,
    n: 12,
    misc_regs: MiscRegs {
        cpsr: 0,
        sctlr_el1: 0,
        tcr_el1: 0,
        ttbr0_el1: 0,
        ttbr1_el1: 0,
        mair_el1: 0,
    },
};

impl<const WAYS: usize> Default for Gem5TLBSet<WAYS> {
    fn default() -> Self {
        Self {
            slots: vec![EMPTY_SLOT; WAYS],
            empty: WAYS,
        }
    }
}

impl<const WAYS: usize> Gem5TLBSet<WAYS> {
    fn iter(&self) -> impl Iterator<Item = &Gem5TLBEntry> {
        self.slots.iter().filter(|e| e.valid)
    }

    fn insert(&mut self, entry: Gem5TLBEntry) {
        debug_assert!(entry.valid);
        let slot = if self.empty > 0 {
            self.empty -= 1;
            self.slots.iter().position(|e| !e.valid).unwrap()
        } else {
            // min_by_key returns the first of equal minimums: the lowest slot.
            (0..WAYS).min_by_key(|&i| self.slots[i].ts).unwrap()
        };
        self.slots[slot] = entry;
    }

    fn flush(&mut self, mode: &MMUFlushMode) {
        for e in self.slots.iter_mut() {
            if e.valid && e.is_flushed_by(mode) {
                e.valid = false;
                self.empty += 1;
            }
        }
    }
}

// Saved nested like the TLBs in mmus-N.json, which is the format gem5's
// ArmVATranslator::parseJSON reads: {"entries": [...]}, only the filled slots,
// least recently used first. A reload puts them into slots 0, 1, 2... in that
// order, which is the layout gem5's TLBRestorer gives the same file (it
// inserts the least recently used entry first into an empty TLB).
#[derive(Serialize)]
struct SavedSetRef<'a> {
    entries: Vec<&'a Gem5TLBEntry>,
}

#[derive(Deserialize)]
struct SavedSet {
    entries: Vec<Gem5TLBEntry>,
}

impl<const WAYS: usize> Serialize for Gem5TLBSet<WAYS> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut entries: Vec<&Gem5TLBEntry> = self.iter().collect();
        // Stable: equal timestamps keep their slot order.
        entries.sort_by_key(|e| e.ts);
        SavedSetRef { entries }.serialize(serializer)
    }
}

impl<'de, const WAYS: usize> Deserialize<'de> for Gem5TLBSet<WAYS> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut saved = SavedSet::deserialize(deserializer)?;
        if saved.entries.len() > WAYS {
            return Err(serde::de::Error::custom(format!(
                "a TLB set of {WAYS} ways holds {} entries in the file",
                saved.entries.len()
            )));
        }
        saved.entries.sort_by_key(|e| e.ts);
        let mut set = Self::default();
        for (slot, entry) in saved.entries.into_iter().enumerate() {
            set.slots[slot] = entry;
        }
        set.empty = set.slots.iter().filter(|e| !e.valid).count();
        Ok(set)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Gem5L1TLB<const ENTRIES: usize> {
    entries: Vec<Gem5TLBSet<ENTRIES>>,
}

impl<const ENTRIES: usize> Default for Gem5L1TLB<ENTRIES> {
    fn default() -> Self {
        Self {
            entries: vec![Gem5TLBSet::default()],
        }
    }
}

impl<const ENTRIES: usize> Gem5L1TLB<ENTRIES> {
    /// The valid entries, in slot order (recency is in `ts`).
    pub fn entries(&self) -> impl Iterator<Item = &Gem5TLBEntry> {
        self.entries[0].iter()
    }

    /// Every slot, empty ones (`valid == false`) included; slot i is gem5's way i.
    pub fn slots(&self) -> &[Gem5TLBEntry] {
        &self.entries[0].slots
    }

    // gem5 scans from its most recent entry and stops at the first match, so
    // when two entries cover the address (e.g. a global and a non-global
    // one), the most recent one wins. Do the same.
    fn lookup(&mut self, va: u64, asid: AddressSpaceID, ts: u64) -> bool {
        // `covers` first: most slots fail it, so the validity check is rarely needed.
        let hit = self.entries[0]
            .slots
            .iter_mut()
            .filter(|e| e.covers(va) && e.valid && e.asid.check(&asid))
            .max_by_key(|e| e.ts);
        match hit {
            Some(entry) => {
                entry.ts = ts;
                true
            }
            None => false,
        }
    }

    fn insert(&mut self, entry: Gem5TLBEntry) {
        self.entries[0].insert(entry);
    }

    pub fn flush(&mut self, mode: MMUFlushMode) {
        self.entries[0].flush(&mode);
    }
}

// The set of an entry depends on its page size, as in gem5's TLBSetAssociative.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Gem5L2TLB<const SETS: usize, const WAYS: usize> {
    entries: Vec<Gem5TLBSet<WAYS>>,
}

impl<const SETS: usize, const WAYS: usize> Default for Gem5L2TLB<SETS, WAYS> {
    fn default() -> Self {
        Self {
            entries: vec![Gem5TLBSet::default(); SETS],
        }
    }
}

impl<const SETS: usize, const WAYS: usize> Gem5L2TLB<SETS, WAYS> {
    // vpn is the page number at the entry's own page size.
    fn set(&mut self, vpn: u64) -> &mut Gem5TLBSet<WAYS> {
        &mut self.entries[(vpn % SETS as u64) as usize]
    }

    /// The valid entries, set by set in slot order (recency is in `ts`).
    pub fn entries(&self) -> impl Iterator<Item = &Gem5TLBEntry> {
        self.entries.iter().flat_map(|set| set.iter())
    }

    // The page size is not known before the lookup, so each one is tried.
    fn lookup(&mut self, va: u64, asid: AddressSpaceID, ts: u64) -> Option<Gem5TLBEntry> {
        for n in PAGE_SHIFTS {
            let hit = self
                .set(va >> n)
                .slots
                .iter_mut()
                .find(|e| e.n == n && e.covers(va) && e.valid && e.asid.check(&asid));
            if let Some(entry) = hit {
                entry.ts = ts;
                return Some(entry.clone());
            }
        }
        None
    }

    fn insert(&mut self, entry: Gem5TLBEntry) {
        self.set(entry.vpn).insert(entry);
    }

    pub fn flush(&mut self, mode: MMUFlushMode) {
        match mode {
            MMUFlushMode::All | MMUFlushMode::ByASID(_) => {
                for set in self.entries.iter_mut() {
                    set.flush(&mode);
                }
            }
            // Only visit the sets that can hold an entry for these pages.
            MMUFlushMode::ByVPN(vpn, page_count)
            | MMUFlushMode::ByVPNAndASID(vpn, page_count, _)
            | MMUFlushMode::ByVPNAtLevel(vpn, page_count, _, _) => {
                for n in PAGE_SHIFTS {
                    let first = vpn >> (n - 12);
                    let last = (vpn + page_count).saturating_sub(1) >> (n - 12);
                    for page in first..=last.min(first + SETS as u64 - 1) {
                        self.set(page).flush(&mode);
                    }
                }
            }
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Gem5TLBs<const I: usize, const D: usize, const S_SETS: usize, const S_WAYS: usize> {
    pub itlb: Gem5L1TLB<I>,
    pub dtlb: Gem5L1TLB<D>,
    pub stlb: Gem5L2TLB<S_SETS, S_WAYS>,
}

impl<const I: usize, const D: usize, const S_SETS: usize, const S_WAYS: usize>
    Gem5TLBs<I, D, S_SETS, S_WAYS>
{
    // As gem5's TLB::multiLookup and multiInsert: an L1 hit does not reach the L2
    // TLB, an L2 hit is copied into the L1 TLB, and a walk fills both.
    pub fn access<ARCH: arch::ISA>(&mut self, va: u64, ts: u64, is_instruction: bool) {
        let asid = AddressSpaceID::NonGlobal(ARCH::get_asid());
        let l1_hit = if is_instruction {
            self.itlb.lookup(va, asid, ts)
        } else {
            self.dtlb.lookup(va, asid, ts)
        };
        if l1_hit {
            return;
        }

        let entry = self.stlb.lookup(va, asid, ts).unwrap_or_else(|| {
            let entry = Gem5TLBEntry::walk::<ARCH>(va, asid, ts);
            self.stlb.insert(entry.clone());
            entry
        });

        if is_instruction {
            self.itlb.insert(entry);
        } else {
            self.dtlb.insert(entry);
        }
    }

    pub fn flush(&mut self, mode: MMUFlushMode) {
        self.itlb.flush(mode);
        self.dtlb.flush(mode);
        self.stlb.flush(mode);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::arch::{ISA, PageSize, TranslationResult};

    thread_local! {
        static CPSR: Cell<u64> = const { Cell::new(0) };
    }

    // Identity-mapped 2 MiB pages.
    struct HugePageISA;

    impl ISA for HugePageISA {
        fn get_asid() -> u16 {
            1
        }

        fn get_misc_regs() -> MiscRegs {
            MiscRegs {
                cpsr: CPSR.with(|c| c.get()),
                ..Default::default()
            }
        }

        fn ptw(va: u64) -> TranslationResult {
            TranslationResult {
                paddr: va,
                is_global: false,
                page_size: PageSize::_2MB,
                traces: [0; 4],
                cacheable: true,
            }
        }
    }

    // 2-entry L1 TLBs, and an L2 TLB of 4 sets x 2 ways.
    type SmallTLBs = Gem5TLBs<2, 2, 4, 2>;

    const PAGE: u64 = 1 << 21;

    fn vpns<'a>(entries: impl Iterator<Item = &'a Gem5TLBEntry>) -> Vec<u64> {
        let mut vpns: Vec<u64> = entries.map(|e| e.vpn).collect();
        vpns.sort();
        vpns
    }

    #[test]
    fn huge_page_is_one_entry_even_when_cpsr_changes() {
        let mut tlbs = SmallTLBs::default();
        for i in 0..512u64 {
            CPSR.with(|c| c.set(i << 28));
            tlbs.access::<HugePageISA>(0x4000_0000 + i * 4096, i + 1, false);
        }
        assert_eq!(tlbs.dtlb.entries().count(), 1);
        assert_eq!(tlbs.stlb.entries().count(), 1);
        let e = tlbs.stlb.entries().next().unwrap();
        assert_eq!((e.n, e.vpn, e.ppn), (21, 0x4000_0000 >> 21, 0x4000_0000 >> 21));
    }

    #[test]
    fn flush_of_one_4k_page_removes_covering_huge_entry() {
        let mut tlbs = SmallTLBs::default();
        tlbs.access::<HugePageISA>(0x4000_0000, 1, false);
        tlbs.flush(MMUFlushMode::ByVPN((0x4000_0000 + 5 * 4096) >> 12, 1));
        assert!(tlbs.dtlb.entries().next().is_none());
        assert_eq!(tlbs.stlb.entries().count(), 0);
    }

    #[test]
    fn full_l1_tlb_evicts_least_recently_used() {
        let mut tlbs = SmallTLBs::default();
        tlbs.access::<HugePageISA>(0, 1, false);
        tlbs.access::<HugePageISA>(PAGE, 2, false);
        tlbs.access::<HugePageISA>(0, 3, false);
        tlbs.access::<HugePageISA>(2 * PAGE, 4, false);
        assert_eq!(vpns(tlbs.dtlb.entries()), vec![0, 2]);
    }

    #[test]
    fn l1_hits_do_not_refresh_the_l2_entry() {
        let mut tlbs = SmallTLBs::default();
        // Pages 0, 4 and 8 share L2 set 0, which has two ways.
        tlbs.access::<HugePageISA>(0, 1, false);
        tlbs.access::<HugePageISA>(4 * PAGE, 2, false);
        tlbs.access::<HugePageISA>(0, 3, false);
        // Page 0 is the most recent in the L1 TLB, but the oldest in the L2 TLB.
        tlbs.access::<HugePageISA>(8 * PAGE, 4, false);
        assert_eq!(vpns(tlbs.dtlb.entries()), vec![0, 8]);
        assert_eq!(vpns(tlbs.stlb.entries()), vec![4, 8]);
    }

    #[test]
    fn l2_hit_refreshes_the_l2_entry_and_fills_the_l1() {
        let mut tlbs = SmallTLBs::default();
        tlbs.access::<HugePageISA>(0, 1, false);
        tlbs.access::<HugePageISA>(4 * PAGE, 2, false);
        // The L2 TLB is shared: the ITLB misses, and the L2 hits.
        tlbs.access::<HugePageISA>(0, 3, true);
        assert_eq!(vpns(tlbs.itlb.entries()), vec![0]);
        assert_eq!(tlbs.stlb.entries().count(), 2);
        tlbs.access::<HugePageISA>(8 * PAGE, 4, true);
        assert_eq!(vpns(tlbs.stlb.entries()), vec![0, 8]);
    }

    fn entry(vpn: u64, asid: AddressSpaceID, ts: u64) -> Gem5TLBEntry {
        Gem5TLBEntry {
            valid: true,
            ts,
            asid,
            vpn,
            ppn: vpn,
            n: 12,
            misc_regs: MiscRegs::default(),
        }
    }

    #[test]
    fn flush_by_va_and_asid_removes_global_entry() {
        let mut tlb: Gem5L1TLB<64> = Gem5L1TLB::default();
        tlb.insert(entry(0x10, AddressSpaceID::Global, 1));
        tlb.insert(entry(0x10, AddressSpaceID::NonGlobal(7), 2));
        tlb.insert(entry(0x10, AddressSpaceID::NonGlobal(8), 3));
        tlb.flush(MMUFlushMode::ByVPNAndASID(0x10, 1, AddressSpaceID::NonGlobal(7)));
        let left: Vec<AddressSpaceID> = tlb.entries().map(|e| e.asid).collect();
        assert_eq!(left, vec![AddressSpaceID::NonGlobal(8)]);
    }

    #[test]
    fn flush_by_asid_keeps_global_entry() {
        let mut tlb: Gem5L1TLB<64> = Gem5L1TLB::default();
        tlb.insert(entry(0x10, AddressSpaceID::Global, 1));
        tlb.insert(entry(0x20, AddressSpaceID::NonGlobal(7), 2));
        tlb.flush(MMUFlushMode::ByASID(AddressSpaceID::NonGlobal(7)));
        let left: Vec<AddressSpaceID> = tlb.entries().map(|e| e.asid).collect();
        assert_eq!(left, vec![AddressSpaceID::Global]);
    }

    #[test]
    fn l2_set_depends_on_the_page_size() {
        let mut tlb: Gem5L2TLB<4, 2> = Gem5L2TLB::default();
        let va = 7 * PAGE + (2 << 12);
        tlb.insert(Gem5TLBEntry { n: 21, ..entry(va >> 21, AddressSpaceID::Global, 1) });
        tlb.insert(entry((va >> 12) + 1, AddressSpaceID::Global, 2));
        assert_eq!(tlb.entries[3].iter().count(), 2);
        let asid = AddressSpaceID::NonGlobal(7);
        assert_eq!(tlb.lookup(va, asid, 3).unwrap().n, 21);
        // Covered by both entries: the smallest page size is found first.
        assert_eq!(tlb.lookup(va + 4096, asid, 4).unwrap().n, 12);
    }

    #[test]
    fn l2_range_flush_removes_only_overlapping_entries() {
        let mut tlb: Gem5L2TLB<4, 8> = Gem5L2TLB::default();
        for vpn in 0..16 {
            tlb.insert(entry(vpn, AddressSpaceID::NonGlobal(7), vpn));
        }
        tlb.insert(Gem5TLBEntry { n: 21, ..entry(0, AddressSpaceID::NonGlobal(7), 16) });
        tlb.insert(Gem5TLBEntry { n: 21, ..entry(1, AddressSpaceID::NonGlobal(7), 17) });
        let asid = AddressSpaceID::NonGlobal(7);
        tlb.flush(MMUFlushMode::ByVPNAndASID(3, 10, AddressSpaceID::NonGlobal(8)));
        assert_eq!(tlb.entries().count(), 18);
        tlb.flush(MMUFlushMode::ByVPNAndASID(3, 10, asid));
        let left = |n| vpns(tlb.entries().filter(|e| e.n == n));
        assert_eq!(left(12), vec![0, 1, 2, 13, 14, 15]);
        assert_eq!(left(21), vec![1]);
    }

    #[test]
    fn l2_range_flush_with_a_level_hint() {
        // gem5 (TLBIRMVA::matchEntry): with a TTL level, only entries of that
        // level are removed.
        let mut tlb: Gem5L2TLB<4, 8> = Gem5L2TLB::default();
        let asid = AddressSpaceID::NonGlobal(7);
        for vpn in 0..4 {
            tlb.insert(entry(vpn, asid, vpn));
        }
        tlb.insert(Gem5TLBEntry { n: 21, ..entry(1, asid, 10) }); // 4 KiB pages 512..1023
        tlb.flush(MMUFlushMode::ByVPNAtLevel(0, 1024, Some(asid), 3));
        assert_eq!(vpns(tlb.entries().filter(|e| e.n == 12)), Vec::<u64>::new());
        assert_eq!(vpns(tlb.entries().filter(|e| e.n == 21)), vec![1]);
        tlb.flush(MMUFlushMode::ByVPNAtLevel(0, 1024, Some(AddressSpaceID::NonGlobal(8)), 2));
        assert_eq!(tlb.entries().count(), 1);
        tlb.flush(MMUFlushMode::ByVPNAtLevel(0, 1024, None, 2));
        assert_eq!(tlb.entries().count(), 0);
    }

    #[test]
    fn state_survives_a_snapshot() {
        let mut tlbs = SmallTLBs::default();
        for i in 0..6 {
            tlbs.access::<HugePageISA>(i * PAGE, i + 1, false);
        }
        let json = serde_json::to_value(&tlbs).unwrap();
        let loaded: SmallTLBs = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&loaded).unwrap(), json);
        assert_eq!(vpns(loaded.stlb.entries()), vpns(tlbs.stlb.entries()));
    }

    #[test]
    fn lookup_updates_most_recent_matching_entry() {
        let mut tlb: Gem5L1TLB<64> = Gem5L1TLB::default();
        tlb.insert(entry(0x10, AddressSpaceID::Global, 5));
        tlb.insert(entry(0x10, AddressSpaceID::NonGlobal(7), 1));
        assert!(tlb.lookup(0x10 << 12, AddressSpaceID::NonGlobal(7), 9));
        let ts: Vec<u64> = tlb.entries().map(|e| e.ts).collect();
        assert_eq!(ts, vec![9, 1]);
    }

    // The slot contents of a small L1 TLB, as vpns (None = empty).
    fn slot_vpns<const E: usize>(tlb: &Gem5L1TLB<E>) -> Vec<Option<u64>> {
        tlb.slots()
            .iter()
            .map(|e| e.valid.then_some(e.vpn))
            .collect()
    }

    #[test]
    fn invalidated_slot_is_refilled_first_and_ties_go_to_the_lowest_slot() {
        let asid = AddressSpaceID::NonGlobal(7);
        let mut tlb: Gem5L1TLB<4> = Gem5L1TLB::default();
        // A, B, C, D in slots 0 to 3; C is the oldest.
        for (vpn, ts) in [(0xa, 10), (0xb, 11), (0xc, 3), (0xd, 12)] {
            tlb.insert(entry(vpn, asid, ts));
        }
        // Invalidating B leaves slot 1 empty; nothing moves.
        tlb.flush(MMUFlushMode::ByVPN(0xb, 1));
        assert_eq!(slot_vpns(&tlb), vec![Some(0xa), None, Some(0xc), Some(0xd)]);
        // E takes the empty slot 1, and is as old as C.
        tlb.insert(entry(0xe, asid, 3));
        assert_eq!(
            slot_vpns(&tlb),
            vec![Some(0xa), Some(0xe), Some(0xc), Some(0xd)]
        );
        // C and E tie as the oldest: gem5 evicts the lower way, slot 1 (E).
        tlb.insert(entry(0xf, asid, 20));
        assert_eq!(
            slot_vpns(&tlb),
            vec![Some(0xa), Some(0xf), Some(0xc), Some(0xd)]
        );
    }

    #[test]
    fn slots_match_a_plain_model_of_gem5_ways() {
        // gem5's rule written out plainly: an invalidated way becomes empty, a new
        // entry takes the lowest empty way, else the way with the smallest
        // stamp, the lowest on a tie. Timestamps repeat, so ties are common.
        let asid = AddressSpaceID::NonGlobal(7);
        let mut tlb: Gem5L1TLB<8> = Gem5L1TLB::default();
        let mut ways: Vec<Option<(u64, u64)>> = vec![None; 8]; // (vpn, ts)
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for step in 0..20_000u64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let vpn = x % 24;
            let ts = step / 3; // three operations per timestamp
            if x % 5 == 0 {
                tlb.flush(MMUFlushMode::ByVPN(vpn, 1));
                for w in ways.iter_mut() {
                    if w.is_some_and(|(v, _)| v == vpn) {
                        *w = None;
                    }
                }
            } else if !tlb.lookup(vpn << 12, asid, ts) {
                tlb.insert(entry(vpn, asid, ts));
                let way = match ways.iter().position(Option::is_none) {
                    Some(w) => w,
                    None => (0..8).min_by_key(|&i| ways[i].unwrap().1).unwrap(),
                };
                ways[way] = Some((vpn, ts));
            } else {
                let w = ways.iter_mut().flatten().find(|(v, _)| *v == vpn).unwrap();
                w.1 = ts;
            }
            let want: Vec<Option<u64>> = ways.iter().map(|w| w.map(|(v, _)| v)).collect();
            assert_eq!(slot_vpns(&tlb), want, "step {step}");
            let set = &tlb.entries[0];
            assert_eq!(set.empty, set.slots.iter().filter(|e| !e.valid).count());
        }
    }

    #[test]
    fn snapshot_holds_only_the_filled_slots_oldest_first() {
        let asid = AddressSpaceID::NonGlobal(7);
        let mut tlb: Gem5L1TLB<4> = Gem5L1TLB::default();
        for (vpn, ts) in [(1, 5), (2, 1), (3, 9), (4, 3)] {
            tlb.insert(entry(vpn, asid, ts));
        }
        tlb.flush(MMUFlushMode::ByVPN(3, 1));
        // gem5's ArmVATranslator::parseJSON format: {"entries": [{"entries": [...]}]},
        // with entries only: no null for the empty slot.
        let json = serde_json::to_value(&tlb).unwrap();
        let saved = json["entries"][0]["entries"].as_array().unwrap();
        let ts: Vec<u64> = saved.iter().map(|e| e["ts"].as_u64().unwrap()).collect();
        assert_eq!(ts, vec![1, 3, 5]);
        // A reload fills slots 0, 1, 2 least recently used first, as gem5's TLBRestorer does.
        let loaded: Gem5L1TLB<4> = serde_json::from_value(json).unwrap();
        assert_eq!(slot_vpns(&loaded), vec![Some(2), Some(4), Some(1), None]);
    }

    #[test]
    fn snapshot_with_more_entries_than_ways_is_rejected() {
        let asid = AddressSpaceID::NonGlobal(7);
        let mut big: Gem5L1TLB<4> = Gem5L1TLB::default();
        for vpn in 0..3 {
            big.insert(entry(vpn, asid, vpn + 1));
        }
        let json = serde_json::to_value(&big).unwrap();
        assert!(serde_json::from_value::<Gem5L1TLB<2>>(json).is_err());
    }
}
