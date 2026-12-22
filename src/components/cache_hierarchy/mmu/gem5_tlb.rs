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

// Nested like the TLBs in mmus-N.json, which is the format gem5's
// ArmVATranslator::parseJSON reads.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
struct Gem5TLBSet {
    entries: Vec<Gem5TLBEntry>,
}

impl Gem5TLBSet {
    fn insert(&mut self, entry: Gem5TLBEntry, ways: usize) {
        let set = &mut self.entries;
        if set.len() < ways {
            set.push(entry);
        } else {
            let victim = (0..set.len()).min_by_key(|&i| set[i].ts).unwrap();
            set[victim] = entry;
        }
    }

    fn flush(&mut self, mode: &MMUFlushMode) {
        self.entries.retain(|e| !e.is_flushed_by(mode));
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Gem5L1TLB<const ENTRIES: usize> {
    entries: Vec<Gem5TLBSet>,
}

impl<const ENTRIES: usize> Default for Gem5L1TLB<ENTRIES> {
    fn default() -> Self {
        Self {
            entries: vec![Gem5TLBSet::default()],
        }
    }
}

impl<const ENTRIES: usize> Gem5L1TLB<ENTRIES> {
    fn set(&mut self) -> &mut Vec<Gem5TLBEntry> {
        &mut self.entries[0].entries
    }

    /// The valid entries, in no particular order (recency is in `ts`).
    pub fn entries(&self) -> &[Gem5TLBEntry] {
        &self.entries[0].entries
    }

    // gem5 scans from its most recent entry and stops at the first match, so
    // when two entries cover the address (e.g. a global and a non-global
    // one), the most recent one wins. Do the same.
    fn lookup(&mut self, va: u64, asid: AddressSpaceID, ts: u64) -> bool {
        let hit = self
            .set()
            .iter_mut()
            .filter(|e| e.covers(va) && e.asid.check(&asid))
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
        self.entries[0].insert(entry, ENTRIES);
    }

    pub fn flush(&mut self, mode: MMUFlushMode) {
        self.entries[0].flush(&mode);
    }
}

// The set of an entry depends on its page size, as in gem5's TLBSetAssociative.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Gem5L2TLB<const SETS: usize, const WAYS: usize> {
    entries: Vec<Gem5TLBSet>,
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
    fn set(&mut self, vpn: u64) -> &mut Gem5TLBSet {
        &mut self.entries[(vpn % SETS as u64) as usize]
    }

    /// The valid entries, in no particular order (recency is in `ts`).
    pub fn entries(&self) -> impl Iterator<Item = &Gem5TLBEntry> {
        self.entries.iter().flat_map(|set| &set.entries)
    }

    // The page size is not known before the lookup, so each one is tried.
    fn lookup(&mut self, va: u64, asid: AddressSpaceID, ts: u64) -> Option<Gem5TLBEntry> {
        for n in PAGE_SHIFTS {
            let hit = self
                .set(va >> n)
                .entries
                .iter_mut()
                .find(|e| e.n == n && e.covers(va) && e.asid.check(&asid));
            if let Some(entry) = hit {
                entry.ts = ts;
                return Some(entry.clone());
            }
        }
        None
    }

    fn insert(&mut self, entry: Gem5TLBEntry) {
        self.set(entry.vpn).insert(entry, WAYS);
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
        assert_eq!(tlbs.dtlb.entries().len(), 1);
        assert_eq!(tlbs.stlb.entries().count(), 1);
        let e = tlbs.stlb.entries().next().unwrap();
        assert_eq!((e.n, e.vpn, e.ppn), (21, 0x4000_0000 >> 21, 0x4000_0000 >> 21));
    }

    #[test]
    fn flush_of_one_4k_page_removes_covering_huge_entry() {
        let mut tlbs = SmallTLBs::default();
        tlbs.access::<HugePageISA>(0x4000_0000, 1, false);
        tlbs.flush(MMUFlushMode::ByVPN((0x4000_0000 + 5 * 4096) >> 12, 1));
        assert!(tlbs.dtlb.entries().is_empty());
        assert_eq!(tlbs.stlb.entries().count(), 0);
    }

    #[test]
    fn full_l1_tlb_evicts_least_recently_used() {
        let mut tlbs = SmallTLBs::default();
        tlbs.access::<HugePageISA>(0, 1, false);
        tlbs.access::<HugePageISA>(PAGE, 2, false);
        tlbs.access::<HugePageISA>(0, 3, false);
        tlbs.access::<HugePageISA>(2 * PAGE, 4, false);
        assert_eq!(vpns(tlbs.dtlb.entries().iter()), vec![0, 2]);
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
        assert_eq!(vpns(tlbs.dtlb.entries().iter()), vec![0, 8]);
        assert_eq!(vpns(tlbs.stlb.entries()), vec![4, 8]);
    }

    #[test]
    fn l2_hit_refreshes_the_l2_entry_and_fills_the_l1() {
        let mut tlbs = SmallTLBs::default();
        tlbs.access::<HugePageISA>(0, 1, false);
        tlbs.access::<HugePageISA>(4 * PAGE, 2, false);
        // The L2 TLB is shared: the ITLB misses, and the L2 hits.
        tlbs.access::<HugePageISA>(0, 3, true);
        assert_eq!(vpns(tlbs.itlb.entries().iter()), vec![0]);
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
        let left: Vec<AddressSpaceID> = tlb.set().iter().map(|e| e.asid).collect();
        assert_eq!(left, vec![AddressSpaceID::NonGlobal(8)]);
    }

    #[test]
    fn flush_by_asid_keeps_global_entry() {
        let mut tlb: Gem5L1TLB<64> = Gem5L1TLB::default();
        tlb.insert(entry(0x10, AddressSpaceID::Global, 1));
        tlb.insert(entry(0x20, AddressSpaceID::NonGlobal(7), 2));
        tlb.flush(MMUFlushMode::ByASID(AddressSpaceID::NonGlobal(7)));
        let left: Vec<AddressSpaceID> = tlb.set().iter().map(|e| e.asid).collect();
        assert_eq!(left, vec![AddressSpaceID::Global]);
    }

    #[test]
    fn l2_set_depends_on_the_page_size() {
        let mut tlb: Gem5L2TLB<4, 2> = Gem5L2TLB::default();
        let va = 7 * PAGE + (2 << 12);
        tlb.insert(Gem5TLBEntry { n: 21, ..entry(va >> 21, AddressSpaceID::Global, 1) });
        tlb.insert(entry((va >> 12) + 1, AddressSpaceID::Global, 2));
        assert_eq!(tlb.entries[3].entries.len(), 2);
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
        let ts: Vec<u64> = tlb.set().iter().map(|e| e.ts).collect();
        assert_eq!(ts, vec![9, 1]);
    }
}
