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

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use std::collections::VecDeque;

use super::MMUFlushMode;

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Copy, Eq, Hash)]
pub enum AddressSpaceID {
    Global,
    NonGlobal(u16),
}

impl AddressSpaceID {
    #[inline]
    pub fn check(&self, other: &AddressSpaceID) -> bool {
        match self {
            // The hit condition is calculated from the following rule:
            // - If the entry is global, it is a hit.
            // - If the entry is not global, it is a hit if the ASID matches.
            AddressSpaceID::Global => true,
            AddressSpaceID::NonGlobal(_) => self == other,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TLBEntry {
    pub valid: bool,
    pub ts: u64,
    pub asid: AddressSpaceID,
    pub vpn: u64,
    pub ppn: u64,
    pub is_instruction: bool,
}

#[serde_as]
#[derive(Debug, Serialize, Deserialize, Clone)]
struct TLBSet<const ASSO: usize> {
    #[serde_as(as = "[_; ASSO]")]
    entries: [TLBEntry; ASSO],
    current_pointer: usize,
}

impl<const ASSO: usize> TLBSet<ASSO> {
    pub fn new() -> Self {
        Self {
            entries: std::array::from_fn(|_| TLBEntry {
                valid: false,
                ts: 0,
                asid: AddressSpaceID::Global,
                vpn: 0,
                ppn: 0,
                is_instruction: false,
            }),
            current_pointer: 0,
        }
    }

    pub fn lookup(
        &mut self,
        vpn: u64,
        asid: AddressSpaceID,
        ts: u64,
        is_instruction: bool,
    ) -> Option<u64> {
        // TODO: This function is badly implemented. Currently its algorithm complexity is O(n).
        // This will be a problem for 64 entry TLB sets, but whatever. A good design will be implemented later.
        for entry in self.entries.iter_mut() {
            if entry.valid && entry.vpn == vpn && entry.asid.check(&asid) {
                assert!(
                    entry.ts <= ts,
                    "TLB entry is older than the current timestamp.",
                );
                // assert!(entry.is_instruction == is_instruction);
                entry.ts = ts;
                entry.is_instruction = is_instruction;
                return Some(entry.ppn);
            }
        }
        None
    }

    pub fn insert(
        &mut self,
        vpn: u64,
        asid: AddressSpaceID,
        ppn: u64,
        ts: u64,
        is_instruction: bool,
    ) {
        if self.current_pointer < ASSO {
            self.entries[self.current_pointer].valid = true;
            self.entries[self.current_pointer].ts = ts;
            self.entries[self.current_pointer].asid = asid;
            self.entries[self.current_pointer].vpn = vpn;
            self.entries[self.current_pointer].ppn = ppn;
            self.entries[self.current_pointer].is_instruction = is_instruction;
            self.current_pointer += 1;
        } else {
            // find a victim.
            let mut victim_idx = 0;
            for i in 0..ASSO {
                if self.entries[i].ts < self.entries[victim_idx].ts {
                    victim_idx = i;
                }
            }
            self.entries[victim_idx].valid = true;
            self.entries[victim_idx].ts = ts;
            self.entries[victim_idx].asid = asid;
            self.entries[victim_idx].vpn = vpn;
            self.entries[victim_idx].ppn = ppn;
            self.entries[victim_idx].is_instruction = is_instruction;
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TLB<const SET_COUNT: usize, const ASSO: usize> {
    entries: Vec<TLBSet<ASSO>>,
}

impl<const SET_COUNT: usize, const ASSO: usize> TLB<SET_COUNT, ASSO> {
    pub fn new() -> Self {
        Self {
            entries: (0..SET_COUNT).map(|_| TLBSet::new()).collect(),
        }
    }

    pub fn peek(
        &mut self,
        vpn: u64,
        asid: AddressSpaceID,
    ) -> Option<(u64, AddressSpaceID, &mut u64)> {
        let set_index = vpn % SET_COUNT as u64;
        let set = &mut self.entries[set_index as usize];
        for entry in set.entries.iter_mut() {
            if entry.valid && entry.vpn == vpn && entry.asid.check(&asid) {
                return Some((entry.ppn, entry.asid, &mut entry.ts));
            }
        }
        None
    }

    pub fn lookup(
        &mut self,
        vpn: u64,
        asid: AddressSpaceID,
        ts: u64,
        is_instruction: bool,
    ) -> Option<u64> {
        let set_index = vpn % SET_COUNT as u64;
        let set = &mut self.entries[set_index as usize];
        set.lookup(vpn, asid, ts, is_instruction)
    }

    pub fn insert(
        &mut self,
        vpn: u64,
        asid: AddressSpaceID,
        ppn: u64,
        ts: u64,
        is_instruction: bool,
    ) {
        let set_index = vpn % SET_COUNT as u64;
        let set = &mut self.entries[set_index as usize];
        set.insert(vpn, asid, ppn, ts, is_instruction);
    }

    /// Invalidates the entries of pages [vpn, vpn + page_count) whose ASID
    /// passes `asid_matches`. A range larger than the TLB is done in one pass
    /// over all entries instead of one lookup per page.
    fn flush_pages(&mut self, vpn: u64, page_count: u64, asid_matches: impl Fn(&AddressSpaceID) -> bool) {
        let mut invalidate = |entry: &mut TLBEntry| {
            if entry.vpn.wrapping_sub(vpn) < page_count && asid_matches(&entry.asid) {
                entry.valid = false;
                entry.ts = 0;
            }
        };
        if page_count > SET_COUNT as u64 {
            for set in self.entries.iter_mut() {
                set.entries.iter_mut().for_each(&mut invalidate);
            }
        } else {
            for each_page in 0..page_count {
                let set_index = vpn.wrapping_add(each_page) % SET_COUNT as u64;
                self.entries[set_index as usize].entries.iter_mut().for_each(&mut invalidate);
            }
        }
    }

    pub fn flush(&mut self, mode: MMUFlushMode) {
        match mode {
            MMUFlushMode::All => {
                // clean all TLB entries.
                for set in self.entries.iter_mut() {
                    for entry in set.entries.iter_mut() {
                        entry.valid = false;
                        entry.ts = 0;
                    }
                }
            }
            MMUFlushMode::ByASID(address_space_id) => {
                // clean all TLB entries with the given ASID.
                for set in self.entries.iter_mut() {
                    for entry in set.entries.iter_mut() {
                        if entry.asid == address_space_id {
                            entry.valid = false;
                            entry.ts = 0;
                        }
                    }
                }
            }
            // Every entry of the pages, whatever its ASID.
            MMUFlushMode::ByVPN(vpn, page_count) => {
                self.flush_pages(vpn, page_count, |_| true);
            }
            // The entries of the pages for that ASID, and the global ones (TLBI VAE1).
            MMUFlushMode::ByVPNAndASID(vpn, page_count, address_space_id) => {
                self.flush_pages(vpn, page_count, |asid| asid.check(&address_space_id));
            }
            // The level hint is ignored: these entries are all 4 KiB.
            mode @ MMUFlushMode::ByVPNAtLevel(..) => self.flush(mode.without_level()),
        }
    }
}

impl<const SET_COUNT: usize, const ASSO: usize> Default for TLB<SET_COUNT, ASSO> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tlbset_new() {
        let tlbset: TLBSet<4> = TLBSet::new();
        assert_eq!(tlbset.current_pointer, 0);
        assert_eq!(tlbset.entries.len(), 4);
    }

    #[test]
    fn test_tlbset_insert_and_lookup() {
        let mut tlbset: TLBSet<4> = TLBSet::new();
        tlbset.insert(1, AddressSpaceID::NonGlobal(1), 1, 1, false);
        assert_eq!(
            tlbset.lookup(1, AddressSpaceID::NonGlobal(1), 2, false),
            Some(1)
        );
    }

    // The TLBI rules: a TLBI by ASID keeps global entries; a TLBI by VA (all
    // ASIDs) removes every entry of the page; a TLBI by VA and ASID removes
    // that ASID's entry and the global one (as gem5 and the architecture).
    fn three_entries_of_page_5() -> TLB<4, 4> {
        let mut tlb: TLB<4, 4> = TLB::new();
        tlb.insert(5, AddressSpaceID::NonGlobal(1), 10, 1, false);
        tlb.insert(5, AddressSpaceID::NonGlobal(2), 20, 2, false);
        tlb.insert(6, AddressSpaceID::Global, 30, 3, false);
        tlb
    }

    #[test]
    fn tlb_flush_by_asid_keeps_global_and_other_asids() {
        let mut tlb = three_entries_of_page_5();
        tlb.flush(MMUFlushMode::ByASID(AddressSpaceID::NonGlobal(1)));
        assert_eq!(tlb.lookup(5, AddressSpaceID::NonGlobal(1), 9, false), None);
        assert_eq!(tlb.lookup(5, AddressSpaceID::NonGlobal(2), 9, false), Some(20));
        assert_eq!(tlb.lookup(6, AddressSpaceID::NonGlobal(1), 9, false), Some(30));
    }

    #[test]
    fn tlb_flush_by_vpn_removes_every_asid() {
        let mut tlb = three_entries_of_page_5();
        tlb.flush(MMUFlushMode::ByVPN(5, 1));
        assert_eq!(tlb.lookup(5, AddressSpaceID::NonGlobal(1), 9, false), None);
        assert_eq!(tlb.lookup(5, AddressSpaceID::NonGlobal(2), 9, false), None);
        assert_eq!(tlb.lookup(6, AddressSpaceID::NonGlobal(1), 9, false), Some(30));
    }

    #[test]
    fn tlb_flush_by_vpn_and_asid_removes_the_global_entry_too() {
        let mut tlb: TLB<4, 4> = TLB::new();
        tlb.insert(5, AddressSpaceID::Global, 30, 1, false);
        tlb.insert(5, AddressSpaceID::NonGlobal(2), 20, 2, false);
        tlb.flush(MMUFlushMode::ByVPNAndASID(5, 1, AddressSpaceID::NonGlobal(1)));
        // The global entry is gone; ASID 2's entry of the same page stays.
        assert_eq!(tlb.lookup(5, AddressSpaceID::NonGlobal(1), 9, false), None);
        assert_eq!(tlb.lookup(5, AddressSpaceID::NonGlobal(2), 9, false), Some(20));
    }

    #[test]
    fn tlb_range_flush_larger_than_the_tlb() {
        let mut tlb: TLB<4, 4> = TLB::new();
        for vpn in 0..12 {
            tlb.insert(vpn, AddressSpaceID::NonGlobal(1), vpn, 1, false);
        }
        tlb.flush(MMUFlushMode::ByVPNAndASID(2, 1000, AddressSpaceID::NonGlobal(1)));
        let left: Vec<u64> = (0..12)
            .filter(|&v| tlb.lookup(v, AddressSpaceID::NonGlobal(1), 9, false).is_some())
            .collect();
        assert_eq!(left, vec![0, 1]);
        // The level hint is ignored by this TLB.
        tlb.flush(MMUFlushMode::ByVPNAtLevel(0, 1, None, 2));
        assert_eq!(tlb.lookup(0, AddressSpaceID::NonGlobal(1), 9, false), None);
    }

    #[test]
    fn test_tlb_new() {
        let tlb: TLB<4, 4> = TLB::new();
        assert_eq!(tlb.entries.len(), 4);
    }

    #[test]
    fn test_tlb_insert_and_lookup() {
        let mut tlb: TLB<4, 4> = TLB::new();
        tlb.insert(1, AddressSpaceID::NonGlobal(1), 1, 1, false);
        assert_eq!(
            tlb.lookup(1, AddressSpaceID::NonGlobal(1), 2, false),
            Some(1)
        );
    }

    #[test]
    fn test_tlbset_replacement_policy() {
        let mut tlbset: TLBSet<4> = TLBSet::new();
        tlbset.insert(1, AddressSpaceID::NonGlobal(1), 1, 1, false);
        tlbset.insert(2, AddressSpaceID::NonGlobal(2), 2, 2, false);
        tlbset.insert(3, AddressSpaceID::NonGlobal(3), 3, 3, false);
        tlbset.insert(4, AddressSpaceID::NonGlobal(4), 4, 4, false);
        tlbset.insert(5, AddressSpaceID::NonGlobal(5), 5, 5, false); // This should replace the first entry

        // The first entry should be replaced, so the lookup should return None
        assert_eq!(
            tlbset.lookup(1, AddressSpaceID::NonGlobal(1), 2, false),
            None
        );
    }

    #[test]
    fn test_tlb_replacement_policy() {
        let mut tlb: TLB<2, 4> = TLB::new();

        // Insert 16 entries, causing multiple replacements
        for i in 0..16 {
            tlb.insert(i, AddressSpaceID::NonGlobal(i as u16), i, i, false);
        }

        // The first 4 entries should have been replaced in each set, so their lookups should return None
        for i in 0..4 {
            assert_eq!(
                tlb.lookup(i, AddressSpaceID::NonGlobal(i as u16), 100 + 1, false),
                None
            );
        }

        // The last 4 entries in each set should still be in the TLB, so their lookups should return their values
        for i in 12..16 {
            assert_eq!(
                tlb.lookup(i, AddressSpaceID::NonGlobal(i as u16), 200 + i, false),
                Some(i)
            );
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FullyAssociativeTLBEntry {
    pub ts: u64,
    pub ppn: u64,
}

#[serde_as]
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FullyAssociativeTLB {
    pub elements: FxHashMap<u64, FullyAssociativeTLBEntry>,
    associativity: usize,
    deferred_elements_exist: bool,
}

impl FullyAssociativeTLB {
    pub fn new(asso: usize) -> Self {
        Self {
            elements: FxHashMap::default(),
            associativity: asso,
            deferred_elements_exist: false,
        }
    }

    #[inline]
    pub fn pack_hash(vpn: u64, asid: AddressSpaceID) -> u64 {
        // We have 48-bit VA and 16-bit ASID.
        // The VPN has been removed from the page offset, which is 12 bits. As a result, the VPN is 36 bits.
        // We need one additional bit for the kernel, so 37 bits in the VPN
        // ASID has to be 16 bits. One additional bit for the global state, so 17 bits.
        // So in total, we have 54 bits.
        // Hash[0]: global
        // Hash[37:1]: VPN
        // Hash[53:38]: ASID

        let vpn = vpn & 0x1FFFFFFFFF;
        match asid {
            AddressSpaceID::Global => (vpn << 1) | 0x1,
            AddressSpaceID::NonGlobal(asid) => (vpn << 1) | ((asid as u64) << 38),
        }
    }

    #[inline]
    pub fn unpack_hash(hash: u64) -> (u64, AddressSpaceID) {
        let vpn = (hash >> 1) & 0x1FFFFFFFFF;
        // run sign extension of 37th bit
        let vpn = if (vpn & (1 << 36)) != 0 {
            vpn | 0xF_FFFF_FFFF_0000 // stay 48 bits
        } else {
            vpn
        };

        let asid = match hash & 0x1 {
            0 => AddressSpaceID::NonGlobal((hash >> 38) as u16),
            1 => AddressSpaceID::Global,
            _ => unreachable!(),
        };
        (vpn, asid)
    }

    #[inline]
    pub fn lookup(&mut self, vpn: u64, asid: u16, ts: u64) -> Option<u64> {
        assert!(!self.deferred_elements_exist);
        let is_os = vpn >> 51 == 1;

        let hash = if is_os {
            Self::pack_hash(vpn, AddressSpaceID::Global)
        } else {
            Self::pack_hash(vpn, AddressSpaceID::NonGlobal(asid))
        };

        if let Some(entry) = self.elements.get_mut(&hash) {
            entry.ts = ts;
            return Some(entry.ppn);
        }

        if !is_os {
            // We try the global ASID
            let hash = Self::pack_hash(vpn, AddressSpaceID::Global);
            if let Some(entry) = self.elements.get_mut(&hash) {
                entry.ts = ts;
                return Some(entry.ppn);
            }
        }

        None
    }

    // conservative insertion. It should be only used for testing.
    #[inline]
    pub fn insert(
        &mut self,
        vpn: u64,
        asid: AddressSpaceID,
        ts: u64,
        ppn: u64,
    ) {
        assert!(!self.deferred_elements_exist);
        let hash = Self::pack_hash(vpn, asid);
        if let Some(entry) = self.elements.get_mut(&hash) {
            entry.ts = ts;
            return;
        }

        self.elements
            .insert(hash, FullyAssociativeTLBEntry { ts, ppn });

        self.run_lru();
    }

    #[inline]
    pub fn deferred_insert(
        &mut self,
        vpn: u64,
        asid: AddressSpaceID,
        ts: u64,
        ppn: u64,
    ) -> bool {
        let hash = Self::pack_hash(vpn, asid);
        if self
            .elements
            .insert(hash, FullyAssociativeTLBEntry { ts, ppn })
            .is_none()
        {
            self.deferred_elements_exist = true;
            return false;
        }
        true
    }

    #[inline]
    pub fn run_lru(&mut self) {
        self.deferred_elements_exist = false;

        if self.elements.len() <= self.associativity {
            return;
        }

        // Keep the most recent `asso` entries.
        let mut ts_stack = VecDeque::new();
        for (_, entry) in self.elements.iter() {
            ts_stack.push_back(entry.ts);
        }

        ts_stack.make_contiguous().sort_unstable();

        let threshold = ts_stack[ts_stack.len() - self.associativity];

        self.elements.retain(|_, entry| entry.ts >= threshold);

        assert!(self.elements.len() <= self.associativity);
    }

    pub fn flush(&mut self, mode: MMUFlushMode) {
        match mode {
            MMUFlushMode::All => {
                self.elements.clear();
            }
            MMUFlushMode::ByASID(required_asid) => {
                self.elements
                    .retain(|hash, _| Self::unpack_hash(*hash).1 != required_asid);
            }
            // Every entry of the pages, whatever its ASID.
            MMUFlushMode::ByVPN(vpn, page_count) => {
                self.elements.retain(|hash, _| {
                    let entry_vpn = (hash >> 1) & 0x1FFFFFFFFF;
                    entry_vpn.wrapping_sub(vpn & 0x1FFFFFFFFF) & 0x1FFFFFFFFF >= page_count
                });
            }
            // The entries of the pages for that ASID, and the global ones (TLBI VAE1).
            MMUFlushMode::ByVPNAndASID(vpn, page_count, address_space_id) => {
                self.elements.retain(|hash, _| {
                    let entry_vpn = (hash >> 1) & 0x1FFFFFFFFF;
                    let in_range =
                        entry_vpn.wrapping_sub(vpn & 0x1FFFFFFFFF) & 0x1FFFFFFFFF < page_count;
                    !(in_range && Self::unpack_hash(*hash).1.check(&address_space_id))
                });
            }
            // The level hint is ignored: these entries are all 4 KiB.
            mode @ MMUFlushMode::ByVPNAtLevel(..) => self.flush(mode.without_level()),
        }
    }
}

#[cfg(test)]
mod fa_tlb_tests {
    use super::*;

    #[test]
    fn test_fa_tlbset_insert_and_lookup() {
        let mut tlbset: FullyAssociativeTLB = FullyAssociativeTLB::new(4);
        tlbset.insert(1, AddressSpaceID::NonGlobal(1), 1, 1);
        assert_eq!(tlbset.lookup(1, 1, 2), Some(1));
    }

    fn fa_entries() -> FullyAssociativeTLB {
        let mut tlb = FullyAssociativeTLB::new(8);
        tlb.insert(1, AddressSpaceID::NonGlobal(1), 1, 10);
        tlb.insert(1, AddressSpaceID::NonGlobal(2), 2, 20);
        tlb.insert(3, AddressSpaceID::Global, 3, 30);
        tlb
    }

    #[test]
    fn fa_flush_by_asid_keeps_global_and_other_asids() {
        let mut tlb = fa_entries();
        tlb.flush(MMUFlushMode::ByASID(AddressSpaceID::NonGlobal(1)));
        assert_eq!(tlb.lookup(1, 1, 9), None);
        assert_eq!(tlb.lookup(1, 2, 9), Some(20));
        assert_eq!(tlb.lookup(3, 1, 9), Some(30));
    }

    #[test]
    fn fa_flush_by_vpn_removes_every_asid() {
        let mut tlb = fa_entries();
        tlb.flush(MMUFlushMode::ByVPN(1, 1));
        assert_eq!(tlb.lookup(1, 1, 9), None);
        assert_eq!(tlb.lookup(1, 2, 9), None);
        assert_eq!(tlb.lookup(3, 1, 9), Some(30));
    }

    #[test]
    fn fa_flush_by_vpn_and_asid_removes_the_global_entry_too() {
        let mut tlb = fa_entries();
        tlb.flush(MMUFlushMode::ByVPNAndASID(1, 3, AddressSpaceID::NonGlobal(1)));
        assert_eq!(tlb.lookup(1, 1, 9), None);
        assert_eq!(tlb.lookup(1, 2, 9), Some(20));
        assert_eq!(tlb.lookup(3, 2, 9), None);
    }

    #[test]
    fn fa_flush_by_asid_with_a_kernel_page_and_asid_0() {
        // The global bit is bit 0 of the key; high VPN bits must not be read as an ASID.
        let mut tlb = FullyAssociativeTLB::new(8);
        tlb.insert(0x1F_FFFF_FFF0, AddressSpaceID::Global, 1, 10);
        tlb.insert(5, AddressSpaceID::NonGlobal(0), 2, 20);
        tlb.flush(MMUFlushMode::ByASID(AddressSpaceID::NonGlobal(0)));
        assert_eq!(tlb.lookup(0x1F_FFFF_FFF0, 3, 9), Some(10));
        assert_eq!(tlb.lookup(5, 0, 9), None);
    }

    #[test]
    fn test_fa_tlbset_replacement_policy() {
        let mut tlbset: FullyAssociativeTLB = FullyAssociativeTLB::new(4);
        tlbset.insert(1, AddressSpaceID::NonGlobal(1), 1, 1);
        tlbset.insert(2, AddressSpaceID::NonGlobal(2), 2, 2);
        tlbset.insert(3, AddressSpaceID::NonGlobal(3), 3, 3);
        tlbset.insert(4, AddressSpaceID::NonGlobal(4), 4, 4);
        tlbset.insert(5, AddressSpaceID::NonGlobal(5), 5, 5); // This should replace the first entry

        // The first entry should be replaced, so the lookup should return None
        assert_eq!(tlbset.lookup(1, 1, 2), None);
    }

    #[test]
    fn test_deferred_insertion() {
        let mut tlbset: FullyAssociativeTLB = FullyAssociativeTLB::new(4);
        tlbset.deferred_insert(1, AddressSpaceID::NonGlobal(1), 1, 1);
        tlbset.deferred_insert(2, AddressSpaceID::NonGlobal(2), 2, 2);
        tlbset.deferred_insert(3, AddressSpaceID::NonGlobal(3), 3, 3);
        tlbset.deferred_insert(4, AddressSpaceID::NonGlobal(4), 4, 4);
        tlbset.deferred_insert(5, AddressSpaceID::NonGlobal(5), 5, 5);

        tlbset.run_lru();

        assert_eq!(tlbset.lookup(1, 1, 2), None);

        assert_eq!(tlbset.lookup(2, 2, 2), Some(2));
    }

    #[test]
    fn test_fa_tlb_lru_promotion() {
        let mut tlbset: FullyAssociativeTLB = FullyAssociativeTLB::new(4);

        tlbset.insert(1, AddressSpaceID::NonGlobal(1), 1, 1);
        tlbset.insert(2, AddressSpaceID::NonGlobal(2), 2, 2);
        tlbset.insert(3, AddressSpaceID::NonGlobal(3), 3, 3);
        tlbset.insert(4, AddressSpaceID::NonGlobal(4), 4, 4);

        // Access the first entry to promote it to the MRU position
        tlbset.lookup(1, 1, 5);

        // Insert a new entry, causing the first entry to be replaced
        tlbset.insert(5, AddressSpaceID::NonGlobal(5), 6, 5);

        // The second entry should have been replaced, so the lookup should return None
        assert_eq!(tlbset.lookup(2, 2, 2), None);
    }

    #[test]
    fn test_fa_tlb_hash() {
        // We start with a simple 48-bit VPN and 16-bit ASID.
        // It is a userspace address, so the global bit is 0.
        let hash = FullyAssociativeTLB::pack_hash(0x0FFFFFFFFF, AddressSpaceID::NonGlobal(0x3333));
        let (vpn, asid) = FullyAssociativeTLB::unpack_hash(hash);
        assert_eq!(vpn, 0x0FFFFFFFFF);
        assert_eq!(asid, AddressSpaceID::NonGlobal(0x3333));

        // Then, test an kernel address, with high 16bit set to 1.
        let hash = FullyAssociativeTLB::pack_hash(0xFFFFFFFFFFFFF, AddressSpaceID::Global);
        let (vpn, asid) = FullyAssociativeTLB::unpack_hash(hash);
        assert_eq!(vpn, 0xFFFFFFFFFFFFF);
        assert_eq!(asid, AddressSpaceID::Global);
    }

    #[test]
    fn test_fa_tlb_hit_insertion() {
        let mut tlbset = FullyAssociativeTLB::new(4);

        tlbset.insert(1, AddressSpaceID::NonGlobal(1), 1, 1);
        tlbset.insert(2, AddressSpaceID::NonGlobal(2), 2, 2);
        tlbset.insert(3, AddressSpaceID::NonGlobal(3), 3, 3);
        tlbset.insert(4, AddressSpaceID::NonGlobal(4), 4, 4);

        // Insert an existing entry.
        tlbset.insert(2, AddressSpaceID::NonGlobal(2), 5, 5);

        // Is vpn 1 still a hit?
        assert_eq!(tlbset.lookup(1, 1, 6), Some(1));
    }
}
