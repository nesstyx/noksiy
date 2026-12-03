// Transposition Table - stores previously evaluated positions
// Significantly speeds up search by avoiding re-evaluation
//
// v1.3.1: записи упакованы в 16 байт (вдвое плотнее прежних 32+ байт):
//   * полный Zobrist-ключ (u64) — без ложных совпадений;
//   * ход — 16-битная упаковка from|to|promo (Move::packed);
//   * счёт — i32, глубина — u8, тип узла (2 бита) + возраст (6 бит) — один байт.
// Это удваивает ёмкость при том же объёме памяти и укладывает 4 записи
// в одну кэш-линию. Возраст циклически вращается по модулю 64 — прежняя
// схема «age < current» ломалась на переполнении u8 раз в 256 поисков.

use crate::zobrist::ZobristHash;
use crate::board::Move;

const DEFAULT_TT_SIZE_MB: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NodeType {
    Exact = 0,      // PV node - exact score
    LowerBound = 1, // All node - beta cutoff (score >= beta)
    UpperBound = 2, // Cut node - score <= alpha
}

impl NodeType {
    #[inline]
    fn from_bits(bits: u8) -> Self {
        match bits & 0b11 {
            1 => NodeType::LowerBound,
            2 => NodeType::UpperBound,
            _ => NodeType::Exact,
        }
    }

    #[inline]
    fn to_bits(self) -> u8 {
        self as u8
    }
}

/// v1.1.0: полный снимок записи TT — для singular extensions нужен доступ
/// к глубине/типу узла/ходу без повторного лукапа.
/// v1.3.1: ход возвращается в упакованном виде (u16) — для сравнения
/// с генерированными ходами этого достаточно, полная структура не нужна.
#[derive(Clone, Copy)]
pub struct TTData {
    pub depth: u8,
    pub score: i32,
    pub node_type: NodeType,
    /// Упакованный ход (Move::packed), None = ход не сохранён
    pub packed_move: Option<u16>,
}

/// Компактная запись TT: ровно 16 байт (4 записи на кэш-линию).
#[derive(Clone, Copy)]
pub struct TTEntry {
    key: ZobristHash,
    packed_move: u16,
    score: i32,
    depth: u8,
    /// биты 0-1: NodeType; биты 2-7: возраст (по модулю 64)
    meta: u8,
}

const AGE_BITS_SHIFT: u32 = 2;
const AGE_MASK: u8 = 0b1111_1100;
const AGE_WRAP: u8 = 64;

impl TTEntry {
    const EMPTY: TTEntry = TTEntry {
        key: 0,
        packed_move: 0,
        score: 0,
        depth: 0,
        meta: 0,
    };

    #[inline]
    fn age(&self) -> u8 {
        (self.meta & AGE_MASK) >> AGE_BITS_SHIFT
    }
}

// Компиляторная гарантия размера: упаковка не должна «разъехаться»
const _: () = assert!(std::mem::size_of::<TTEntry>() == 16);

pub struct TranspositionTable {
    entries: Vec<TTEntry>,
    size: usize,
    mask: usize, // size всегда степень двойки — индекс по AND вместо дорогого деления
    current_age: u8,
    used: usize, // занятые слоты (для hashfull без полного прохода по таблице)
    hits: u64,
    misses: u64,
}

impl TranspositionTable {
    pub fn new(size_mb: usize) -> Self {
        let wanted = (size_mb.max(1) * 1024 * 1024) / std::mem::size_of::<TTEntry>();
        // Округляем вниз до степени двойки: индексация по AND вместо деления
        let mut size = wanted.next_power_of_two();
        if size > wanted {
            size >>= 1;
        }
        let size = size.max(1);
        Self {
            entries: vec![TTEntry::EMPTY; size],
            size,
            mask: size - 1,
            current_age: 0,
            used: 0,
            hits: 0,
            misses: 0,
        }
    }

    pub fn new_default() -> Self {
        Self::new(DEFAULT_TT_SIZE_MB)
    }

    #[inline]
    fn index(&self, hash: ZobristHash) -> usize {
        (hash as usize) & self.mask
    }

    pub fn probe(&mut self, hash: ZobristHash, depth: u8, alpha: i32, beta: i32) -> Option<i32> {
        let idx = self.index(hash);
        let entry = &self.entries[idx];

        if entry.key == hash && entry.depth >= depth {
            self.hits += 1;

            match entry.node_type_from_meta() {
                NodeType::Exact => return Some(entry.score),
                NodeType::LowerBound => {
                    if entry.score >= beta {
                        // Возвращаем сохранённый счёт (а не beta): так сохраняется
                        // матовая дистанция, закодированная при записи
                        return Some(entry.score);
                    }
                }
                NodeType::UpperBound => {
                    if entry.score <= alpha {
                        return Some(entry.score);
                    }
                }
            }
        } else {
            self.misses += 1;
        }

        None
    }

    /// v1.1.0: полный probe без проверки границ — возвращает запись, если ключ совпал.
    /// Границы узел проверяет сам (ему нужна ещё и глубина записи для singular).
    pub fn probe_full(&mut self, hash: ZobristHash) -> Option<TTData> {
        let idx = self.index(hash);
        let entry = &self.entries[idx];

        if entry.key == hash {
            self.hits += 1;
            Some(TTData {
                depth: entry.depth,
                score: entry.score,
                node_type: entry.node_type_from_meta(),
                packed_move: if entry.packed_move != 0 {
                    Some(entry.packed_move)
                } else {
                    None
                },
            })
        } else {
            self.misses += 1;
            None
        }
    }

    pub fn store(
        &mut self,
        hash: ZobristHash,
        depth: u8,
        score: i32,
        node_type: NodeType,
        best_move: Option<Move>,
    ) {
        let idx = self.index(hash);
        let entry = &mut self.entries[idx];

        // Replacement strategy: replace if:
        // 1. Empty slot
        // 2. Запись из другого поиска (возраст не совпал; вращается по модулю 64,
        //    поэтому схема не ломается на переполнении, как прежняя «age < current»)
        // 3. Not shallower search (более мелкая запись не вытесняет более глубокую)
        let should_replace = entry.key == 0
            || entry.age() != self.current_age
            || depth >= entry.depth;

        if should_replace {
            if entry.key == 0 {
                self.used += 1;
            }
            *entry = TTEntry {
                key: hash,
                packed_move: best_move.map_or(0, Move::packed),
                score,
                depth,
                meta: node_type.to_bits() | ((self.current_age << AGE_BITS_SHIFT) & AGE_MASK),
            };
        }
    }

    pub fn clear(&mut self) {
        for entry in &mut self.entries {
            *entry = TTEntry::EMPTY;
        }
        self.used = 0;
        self.hits = 0;
        self.misses = 0;
    }

    pub fn new_search(&mut self) {
        self.current_age = (self.current_age + 1) % AGE_WRAP;
    }

    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            (self.hits as f64) / (total as f64) * 100.0
        }
    }

    /// Заполненность таблицы в процентах (0-100). O(1) — счётчик поддерживается при записи.
    pub fn usage(&self) -> f64 {
        (self.used as f64) / (self.size as f64) * 100.0
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> TTStats {
        TTStats {
            size: self.size,
            hits: self.hits,
            misses: self.misses,
            hit_rate: self.hit_rate(),
            usage: self.usage(),
        }
    }
}

impl TTEntry {
    #[inline]
    fn node_type_from_meta(&self) -> NodeType {
        NodeType::from_bits(self.meta)
    }
}

#[derive(Debug)]
pub struct TTStats {
    pub size: usize,
    pub hits: u64,
    pub misses: u64,
    pub hit_rate: f64,
    pub usage: f64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{Piece, Move};

    fn sample_move() -> Move {
        Move {
            from: 12,
            to: 28,
            piece: Piece::Knight,
            captured: None,
            promotion: None,
            is_castle: false,
            is_en_passant: false,
        }
    }

    #[test]
    fn tt_entry_is_16_bytes() {
        assert_eq!(std::mem::size_of::<TTEntry>(), 16);
    }

    #[test]
    fn test_tt_store_and_probe() {
        let mut tt = TranspositionTable::new(1);
        let hash = 12345u64;

        tt.store(hash, 5, 100, NodeType::Exact, None);

        let score = tt.probe(hash, 5, -1000, 1000);
        assert_eq!(score, Some(100));
    }

    #[test]
    fn test_tt_packed_move_roundtrip() {
        let mut tt = TranspositionTable::new(1);
        let hash = 999u64;
        let mv = sample_move();

        tt.store(hash, 3, -50, NodeType::LowerBound, Some(mv));
        let data = tt.probe_full(hash).expect("запись должна быть на месте");
        assert_eq!(data.packed_move, Some(mv.packed()));
        assert_eq!(data.node_type, NodeType::LowerBound);
        assert_eq!(data.score, -50);
    }

    #[test]
    fn test_tt_depth_requirement() {
        let mut tt = TranspositionTable::new(1);
        let hash = 12345u64;

        tt.store(hash, 5, 100, NodeType::Exact, None);

        // Should return score when requesting same or lower depth
        assert_eq!(tt.probe(hash, 5, -1000, 1000), Some(100));
        assert_eq!(tt.probe(hash, 4, -1000, 1000), Some(100));

        // Should not return score when requesting higher depth
        assert_eq!(tt.probe(hash, 6, -1000, 1000), None);
    }

    #[test]
    fn test_tt_clear() {
        let mut tt = TranspositionTable::new(1);
        tt.store(12345, 5, 100, NodeType::Exact, None);

        tt.clear();

        assert_eq!(tt.probe(12345, 5, -1000, 1000), None);
    }

    #[test]
    fn test_age_wraps_without_false_freshness() {
        // Прежняя схема «age < current» ломалась на переполнении u8:
        // после 256 поисков запись казалась «свежей». Теперь возраст вращается
        // по модулю 64 и сравнивается на неравенство.
        let mut tt = TranspositionTable::new(1);
        let hash = 777u64;
        tt.store(hash, 2, 10, NodeType::Exact, None);

        for _ in 0..300 {
            tt.new_search();
        }
        // Возраст записи давно не совпадает с текущим — запись вытесняется даже мелкой
        tt.store(hash, 1, 20, NodeType::Exact, None);
        let data = tt.probe_full(hash).expect("запись должна перезаписаться");
        assert_eq!(data.score, 20);
        assert_eq!(data.depth, 1);
    }
}
