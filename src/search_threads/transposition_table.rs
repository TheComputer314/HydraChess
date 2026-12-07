use crate::move_generation::mov::Move;
use crate::search_threads::is_mate_score;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

// Three 16-byte entries plus the packed-keys word fill one 64-byte cache line.
const BUCKET_SIZE: usize = 3;

// The generation counter is crammed into the top 6 bits
const AGE_BITS: u8 = 6;
const AGE_MASK: u8 = (1 << AGE_BITS) - 1; // 0x3F

// Each entry's low key bits are packed into the bucket's `keys` word so a probe can locate
// the matching entry with bit arithmetic instead of scanning entries. (Stockfish style)
const KEY_BITS: u32 = 21;
const KEY_MASK: u64 = (1 << KEY_BITS) - 1;
const KEY_LSB: u64 = 1 | (1 << KEY_BITS) | (1 << (2 * KEY_BITS));
const KEY_MSB: u64 = KEY_LSB << (KEY_BITS - 1);

#[derive(Debug)]
struct Entry {
    zobrist_key_xor_data: AtomicU64,
    data: AtomicU64,
}

impl Entry {
    /// Data layout, from LSB:
    ///   move (16) | search score (16) | static score (16) | depth (8) | node type (2) | age (6)
    fn data_from_entry_result(entry_result: EntryResult, search_plies: u8, age: u8) -> u64 {
        entry_result.best_move.data as u64
            | ((score_to_tt(entry_result.search_score, search_plies) as u16 as u64) << 16)
            | ((score_to_tt(entry_result.static_score, search_plies) as u16 as u64) << 32)
            | ((entry_result.depth as u64) << 48)
            | (((entry_result.node_type as u64) & 0b11) << 56)
            | (((age & AGE_MASK) as u64) << 58)
    }
}

#[repr(align(64))]
struct Bucket {
    keys: AtomicU64,
    entries: [Entry; BUCKET_SIZE],
}

impl Bucket {
    fn new() -> Self {
        Self {
            keys: AtomicU64::new(0),
            entries: std::array::from_fn(|_| Entry {
                zobrist_key_xor_data: AtomicU64::new(0),
                data: AtomicU64::new(0),
            }),
        }
    }

    #[inline(always)]
    fn slot_key(key: u64) -> u64 {
        key & KEY_MASK
    }
}

fn score_to_tt(score: i16, search_plies: u8) -> i16 {
    if is_mate_score(score) {
        score + (search_plies as i16) * score.signum()
    } else {
        score
    }
}

fn tt_to_score(score: i16, search_plies: u8) -> i16 {
    if is_mate_score(score) {
        score - (search_plies as i16) * score.signum()
    } else {
        score
    }
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub struct EntryResult {
    pub search_score: i16,
    pub static_score: i16,
    pub depth: u8,
    pub node_type: i8,
    pub best_move: Move,
}

impl EntryResult {
    pub fn new(
        depth: u8,
        search_score: i16,
        static_score: i16,
        node_type: i8,
        best_move: Move,
    ) -> Self {
        Self {
            search_score,
            static_score,
            depth,
            node_type,
            best_move,
        }
    }

    fn from_u64(data: u64, search_plies: u8) -> Self {
        // node type is stored as 2-bit two's complement: 0 => exact, 1 => upper, 0b11 => -1 (lower).
        let raw_node_type = (data >> 56) & 0b11;
        Self {
            best_move: Move { data: data as u16 },
            search_score: tt_to_score((data >> 16) as i16, search_plies),
            static_score: tt_to_score((data >> 32) as i16, search_plies),
            depth: ((data >> 48) & 0xFF) as u8,
            node_type: if raw_node_type & 0b10 != 0 {
                (raw_node_type as i8) - 4
            } else {
                raw_node_type as i8
            },
        }
    }
}

pub struct TranspositionTable {
    size: usize,
    table: Vec<Bucket>,
    // Bumped once per search
    age: AtomicU8,
}

impl TranspositionTable {
    pub fn new(size_mb: usize) -> Self {
        let size = (size_mb * 1024 * 1024 / size_of::<Bucket>()).max(1);
        let mut table = Vec::with_capacity(size);
        for _ in 0..size {
            table.push(Bucket::new());
        }
        Self {
            size,
            table,
            age: AtomicU8::new(0),
        }
    }

    pub fn get_filled(&self) -> f64 {
        // Randomly sample across the table to approximate occupancy
        const SAMPLE_BUCKETS: usize = 1000;
        let sampled = self.size.min(SAMPLE_BUCKETS);
        let stride = (self.size / sampled).max(1);
        let mut filled = 0usize;
        let mut counted = 0usize;
        let mut i = 0;
        while counted < sampled && i < self.size {
            for entry in &self.table[i].entries {
                let data = entry.data.load(Ordering::Relaxed);
                let key_xor_data = entry.zobrist_key_xor_data.load(Ordering::Relaxed);
                if data != 0 || key_xor_data != 0 {
                    filled += 1;
                }
            }
            counted += 1;
            i += stride;
        }
        filled as f64 / (counted * BUCKET_SIZE) as f64
    }

    #[inline(always)]
    fn index(&self, zobrist_key: u64) -> usize {
        ((zobrist_key as u128 * self.size as u128) >> 64) as usize
    }

    fn age(&self) -> u8 {
        self.age.load(Ordering::Relaxed) & AGE_MASK
    }

    /// Advances the generation counter. Call once at the start of each search.
    pub fn new_search(&self) {
        let next = self.age.load(Ordering::Relaxed).wrapping_add(1) & AGE_MASK;
        self.age.store(next, Ordering::Relaxed);
    }

    pub fn get(&self, zobrist_key: u64, search_plies: u8) -> Option<EntryResult> {
        let bucket = &self.table[self.index(zobrist_key)];

        // Find the matching slot
        let key_xors =
            bucket.keys.load(Ordering::Acquire) ^ (KEY_LSB * Bucket::slot_key(zobrist_key));
        let matches = (key_xors.wrapping_sub(KEY_LSB)) & !key_xors & KEY_MSB;
        if matches == 0 {
            return None;
        }
        // The lowest set bit is always a genuine chunk match; anything after it can be borrow
        // garbage, so only the first is trusted.
        let slot = ((matches.trailing_zeros() >> 4) - 1) as usize;

        let entry = &bucket.entries[slot];
        let data = entry.data.load(Ordering::Acquire);
        // The packed key is only 21 bits, so verify the full key before trusting the entry.
        if data != 0 && entry.zobrist_key_xor_data.load(Ordering::Acquire) == zobrist_key ^ data {
            Some(EntryResult::from_u64(data, search_plies))
        } else {
            None
        }
    }

    pub fn insert(&self, zobrist_key: u64, mut entry_result: EntryResult, search_plies: u8) {
        let age = self.age();
        let bucket = &self.table[self.index(zobrist_key)];

        let mut empty_slot = None;
        let mut same_slot = None;
        let mut victim_slot = 0;
        let mut victim_value = i32::MAX;

        for (i, entry) in bucket.entries.iter().enumerate() {
            let data = entry.data.load(Ordering::Relaxed);
            let key_xor_data = entry.zobrist_key_xor_data.load(Ordering::Relaxed);

            if data == 0 && key_xor_data == 0 {
                empty_slot.get_or_insert(i);
                continue;
            }
            if key_xor_data == zobrist_key ^ data {
                same_slot = Some(i);
                break;
            }

            // Least valuable victim: shallow entries, then entries from older searches.
            let depth = ((data >> 48) & 0xFF) as i32;
            let entry_age = ((data >> 58) & AGE_MASK as u64) as i32;
            let relative_age = (i32::from(age) - entry_age) & i32::from(AGE_MASK);
            let value = depth - 8 * relative_age;
            if value < victim_value {
                victim_value = value;
                victim_slot = i;
            }
        }

        let slot = if let Some(i) = same_slot {
            let data = bucket.entries[i].data.load(Ordering::Relaxed);
            let existing_depth = ((data >> 48) & 0xFF) as u8;
            // Keep a deeper result for the same position, unless the new one is exact.
            if entry_result.node_type != 0 && existing_depth > entry_result.depth {
                return;
            }
            // If the new entry's best move is null, don't overwrite the existing best move.
            let existing_move = Move { data: data as u16 };
            if entry_result.best_move == Move::null() {
                entry_result.best_move = existing_move;
            }
            i
        } else if let Some(i) = empty_slot {
            i
        } else {
            // Don't let a shallow entry evict a much deeper entry from the current search.
            let data = bucket.entries[victim_slot].data.load(Ordering::Relaxed);
            let victim_depth = ((data >> 48) & 0xFF) as i32;
            let victim_age = ((data >> 58) & AGE_MASK as u64) as i32;
            if entry_result.node_type != 0
                && victim_age == i32::from(age)
                && victim_depth > i32::from(entry_result.depth) + 4
            {
                return;
            }
            victim_slot
        };

        let data = Entry::data_from_entry_result(entry_result, search_plies, age);
        let entry = &bucket.entries[slot];
        entry.data.store(data, Ordering::Release);
        entry
            .zobrist_key_xor_data
            .store(zobrist_key ^ data, Ordering::Release);

        // Publish the packed key last, so a racing probe sees (at worst) a stale key and misses
        // instead of getting a bad entry
        let shift = slot as u32 * KEY_BITS;
        let updated_keys = (bucket.keys.load(Ordering::Relaxed) & !(KEY_MASK << shift))
            | (Bucket::slot_key(zobrist_key) << shift);
        bucket.keys.store(updated_keys, Ordering::Release);
    }

    pub fn clear(&self) {
        for bucket in &self.table {
            bucket.keys.store(0, Ordering::Relaxed);
            for entry in &bucket.entries {
                entry.zobrist_key_xor_data.store(0, Ordering::Relaxed);
                entry.data.store(0, Ordering::Relaxed);
            }
        }
        self.age.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use crate::move_generation::mov::Move;
    use crate::search_threads::searcher::{MAX_PLIES, Search};
    use crate::search_threads::transposition_table::{EntryResult, TranspositionTable};

    #[test]
    fn hashfull_stays_within_range() {
        let table = TranspositionTable::new(1);
        assert_eq!(table.get_filled(), 0.0);

        let entry = EntryResult::new(4, 10, 5, 0, Move::left_en_passant(10));
        for key in 0..table.size as u64 * 3 {
            table.insert(key, entry, 0);
        }

        let filled = table.get_filled();
        assert!(
            filled > 0.0 && filled <= 1.0,
            "hashfull out of range: {filled}"
        );
    }

    #[test]
    fn test_load_unload() {
        let table = TranspositionTable::new(1);
        let entry_result = EntryResult {
            best_move: Move::left_en_passant(10),
            search_score: 10,
            static_score: 5,
            depth: 4,
            node_type: 0,
        };
        table.insert(0, entry_result, 0);
        assert_eq!(table.get(0, 0), Some(entry_result));
        let entry_result = EntryResult {
            best_move: Move::left_en_passant(10),
            search_score: -10,
            static_score: -5,
            depth: 4,
            node_type: 0,
        };
        table.insert(0, entry_result, 0);
        assert_eq!(table.get(0, 0), Some(entry_result));
    }

    #[test]
    fn deeper_entry_is_not_replaced_by_shallower_entry() {
        let table = TranspositionTable::new(1);
        let deep = EntryResult::new(8, 100, 100, 0, Move::left_en_passant(10));
        let shallow = EntryResult::new(4, -100, -100, 1, Move::null());

        table.insert(0, deep, 0);
        table.insert(0, shallow, 0);

        assert_eq!(table.get(0, 0), Some(deep));
    }

    #[test]
    fn mate_scores_round_trip_at_max_search_ply() {
        let table = TranspositionTable::new(1);
        for sign in [1, -1] {
            let score = (Search::IMMEDIATE_MATE_SCORE - 1) * sign;
            let entry = EntryResult::new(1, score, 0, 0, Move::null());
            table.insert(0, entry, MAX_PLIES);
            assert_eq!(table.get(0, MAX_PLIES), Some(entry));
        }
    }

    #[test]
    fn equal_depth_entry_replaces_existing_entry() {
        let table = TranspositionTable::new(1);
        let bound = EntryResult::new(6, 50, 50, 1, Move::null());
        let exact = EntryResult::new(6, 42, 50, 0, Move::left_en_passant(10));

        table.insert(0, bound, 0);
        table.insert(0, exact, 0);

        assert_eq!(table.get(0, 0), Some(exact));
    }
}
