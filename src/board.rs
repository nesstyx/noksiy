// Bitboard representation for maximum performance
//
// Ключевое изменение: у доски есть поле `hash` (Zobrist), которое поддерживается
// ИНКРЕМЕНТАЛЬНО в make_move. Поиск больше не пересчитывает хэш с нуля в каждом
// узле. Клетка en passant ставится только когда взятие на проходе реально
// возможно (рядом есть пешка соперника) — это делает позиции, отличающиеся
// лишь «мёртвой» ep-клеткой, идентичными для TT и детекции повторений.
pub type Bitboard = u64;

const FILE_A: u64 = 0x0101010101010101;
const FILE_H: u64 = 0x8080808080808080;

// Маска прав на рокировку: какие права остаются, если ход затрагивает клетку
fn castle_mask(sq: u8) -> u8 {
    match sq {
        4 => !0b0011u8,
        0 => !0b0010u8,
        7 => !0b0001u8,
        60 => !0b1100u8,
        56 => !0b1000u8,
        63 => !0b0100u8,
        _ => 0xFF,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece {
    Pawn,
    Knight,
    Bishop,
    Rook,
    Queen,
    King,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    White,
    Black,
}

impl Color {
    pub fn opposite(&self) -> Color {
        match self {
            Color::White => Color::Black,
            Color::Black => Color::White,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Move {
    pub from: u8,
    pub to: u8,
    pub piece: Piece,
    pub captured: Option<Piece>,
    pub promotion: Option<Piece>,
    pub is_castle: bool,
    pub is_en_passant: bool,
}

impl Move {
    /// Заглушка для инициализации буферов (не является реальным ходом).
    pub const NONE: Move = Move {
        from: 0,
        to: 0,
        piece: Piece::Pawn,
        captured: None,
        promotion: None,
        is_castle: false,
        is_en_passant: false,
    };

    /// v1.3.1: компактное 16-битное представление хода для TT:
    /// from (6 бит) | to (6 бит) | превращение (3 бита: 0 = нет, иначе 1 + индекс фигуры).
    /// У реального хода from != to, поэтому packed == 0 однозначно означает «хода нет».
    #[inline]
    pub fn packed(self) -> u16 {
        (self.from as u16)
            | ((self.to as u16) << 6)
            | ((self.promotion.map_or(0u16, |p| 1 + p as u16)) << 12)
    }
}

/// v1.3.1: максимальное число ходов в позиции (переборные позиции не превышают ~218).
pub const MAX_MOVES: usize = 256;

/// v1.3.1: список ходов на стеке — вместо Vec<Move> в каждом узле поиска.
/// Устраняет аллокации в горячем пути: генерация заполняет буфер, а сортировка
/// выполняется ленивым выбором максимума (pick_next) поверх параллельного
/// массива оценок. Эквивалентно стабильной сортировке по убыванию оценки:
/// pick_next всегда выбирает ПЕРВЫЙ максимум, как это делает стабильная сортировка.
#[derive(Clone, Copy)]
pub struct MoveList {
    pub moves: [Move; MAX_MOVES],
    pub scores: [i32; MAX_MOVES],
    len: usize,
}

impl MoveList {
    pub fn new() -> Self {
        Self {
            moves: [Move::NONE; MAX_MOVES],
            scores: [0; MAX_MOVES],
            len: 0,
        }
    }

    /// v1.3.1: дешёвый сброс для переиспользуемых пулов (без зануления массивов).
    #[inline]
    pub fn reset(&mut self) {
        self.len = 0;
    }

    #[inline]
    pub fn push(&mut self, mv: Move) {
        if self.len < MAX_MOVES {
            self.moves[self.len] = mv;
            self.len += 1;
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Move> {
        self.moves[..self.len].iter()
    }

    /// Оставляет только ходы, для которых `keep` возвращает true (порядок сохраняется).
    pub fn retain(&mut self, mut keep: impl FnMut(&Move) -> bool) {
        let mut w = 0usize;
        for i in 0..self.len {
            if keep(&self.moves[i]) {
                self.moves[w] = self.moves[i];
                self.scores[w] = self.scores[i];
                w += 1;
            }
        }
        self.len = w;
    }

    /// Оценка хода с индексом `idx`.
    #[inline]
    pub fn score(&self, idx: usize) -> i32 {
        self.scores[idx]
    }

    #[inline]
    pub fn set_score(&mut self, idx: usize, score: i32) {
        self.scores[idx] = score;
    }

    /// Ленивый выбор хода: ищет максимум оценки в суффиксе [start..len),
    /// ставит его на позицию `start` (swap) и возвращает новый индекс.
    /// Выбирается первый максимум слева — как в стабильной сортировке.
    #[inline]
    pub fn pick_next(&mut self, start: usize) -> usize {
        let mut best = start;
        let mut best_score = self.scores[start];
        for i in (start + 1)..self.len {
            if self.scores[i] > best_score {
                best_score = self.scores[i];
                best = i;
            }
        }
        self.moves.swap(start, best);
        self.scores.swap(start, best);
        best
    }
}

impl Default for MoveList {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Board {
    // Bitboards for each piece of each color
    pub pieces: [[Bitboard; 6]; 2], // [color][piece_type]
    pub occupied: [Bitboard; 2],    // [color]
    pub all_occupied: Bitboard,

    pub side_to_move: Color,
    pub castling_rights: u8, // KQkq encoded as bits
    pub en_passant_square: Option<u8>,
    pub halfmove_clock: u16,
    pub fullmove_number: u16,

    /// Инкрементальный Zobrist-хэш позиции (обновляется в make_move).
    pub hash: u64,

    /// v1.2.0: инкрементальный Zobrist-хэш ТОЛЬКО пешек (обоих цветов).
    /// Ключ для кэша пешечной структуры в оценке: пешки меняются редко,
    /// а их оценка (сдвоенные/изолированные/проходные/отсталые) — самая
    /// дорогая часть evaluate(). Поддерживается в make_move так же,
    /// как и основной хэш.
    pub pawn_hash: u64,
}

impl Board {
    pub fn new() -> Self {
        Self::from_fen("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1")
    }

    pub fn from_fen(fen: &str) -> Self {
        let mut board = Board {
            pieces: [[0; 6]; 2],
            occupied: [0; 2],
            all_occupied: 0,
            side_to_move: Color::White,
            castling_rights: 0,
            en_passant_square: None,
            halfmove_clock: 0,
            fullmove_number: 1,
            hash: 0,
            pawn_hash: 0,
        };

        let parts: Vec<&str> = fen.split_whitespace().collect();
        if parts.is_empty() {
            return board;
        }

        // Parse position
        let mut square = 56; // Start at a8
        for ch in parts[0].chars() {
            match ch {
                '/' => square -= 16,
                '1'..='8' => square += ch.to_digit(10).unwrap() as u8,
                _ => {
                    let (piece, color) = Self::piece_from_char(ch);
                    if let Some(p) = piece {
                        let bb = 1u64 << square;
                        board.pieces[color as usize][p as usize] |= bb;
                        board.occupied[color as usize] |= bb;
                        board.all_occupied |= bb;
                    }
                    square += 1;
                }
            }
        }

        // Parse side to move
        if parts.len() > 1 {
            board.side_to_move = if parts[1] == "w" { Color::White } else { Color::Black };
        }

        // Parse castling rights
        if parts.len() > 2 && parts[2] != "-" {
            for ch in parts[2].chars() {
                match ch {
                    'K' => board.castling_rights |= 0b0001,
                    'Q' => board.castling_rights |= 0b0010,
                    'k' => board.castling_rights |= 0b0100,
                    'q' => board.castling_rights |= 0b1000,
                    _ => {}
                }
            }
        }

        // Parse en passant
        if parts.len() > 3 && parts[3] != "-" {
            board.en_passant_square = Self::square_from_algebraic(parts[3]);
        }

        // Parse halfmove clock
        if parts.len() > 4 {
            board.halfmove_clock = parts[4].parse().unwrap_or(0);
        }

        // Parse fullmove number
        if parts.len() > 5 {
            board.fullmove_number = parts[5].parse().unwrap_or(1);
        }

        // Нормализация en passant: оставляем ep-клетку только если взятие
        // на проходе реально возможно. Иначе «мёртвая» ep-клетка порождает
        // разные хэши у одинаковых позиций (провал TT и детекции повторений).
        if let Some(ep) = board.en_passant_square {
            let side = board.side_to_move;
            let attackers = Self::pawn_attacks_bb(ep as usize, side.opposite())
                & board.pieces[side as usize][Piece::Pawn as usize];
            if attackers == 0 {
                board.en_passant_square = None;
            }
        }

        board.hash = crate::zobrist::Zobrist::hash(&board);
        board.pawn_hash = crate::zobrist::Zobrist::pawn_hash(&board);
        board
    }

    fn piece_from_char(ch: char) -> (Option<Piece>, Color) {
        let color = if ch.is_uppercase() { Color::White } else { Color::Black };
        let piece = match ch.to_ascii_lowercase() {
            'p' => Some(Piece::Pawn),
            'n' => Some(Piece::Knight),
            'b' => Some(Piece::Bishop),
            'r' => Some(Piece::Rook),
            'q' => Some(Piece::Queen),
            'k' => Some(Piece::King),
            _ => None,
        };
        (piece, color)
    }

    fn square_from_algebraic(s: &str) -> Option<u8> {
        let bytes = s.as_bytes();
        if bytes.len() != 2 {
            return None;
        }
        let file = bytes[0] as i8 - b'a' as i8;
        let rank = bytes[1] as i8 - b'1' as i8;
        if (0..8).contains(&file) && (0..8).contains(&rank) {
            Some((rank * 8 + file) as u8)
        } else {
            None
        }
    }

    pub fn make_move(&mut self, mv: Move) {
        let keys = crate::zobrist::ZobristKeys::get();
        let from_bb = 1u64 << mv.from;
        let to_bb = 1u64 << mv.to;
        let us = self.side_to_move as usize;
        let them = self.side_to_move.opposite() as usize;
        let mut hash = self.hash;
        // v1.2.0: пешечный хэш обновляется теми же событиями, что и основной,
        // но только для пешек (взятия/продвижения/ходы пешек).
        let mut pawn_hash = self.pawn_hash;

        // Старая ep-клетка выпадает из хэша (если была)
        if let Some(ep) = self.en_passant_square {
            hash ^= keys.en_passant_key((ep % 8) as usize);
        }

        // Убираем фигуру с исходной клетки
        self.pieces[us][mv.piece as usize] &= !from_bb;
        self.occupied[us] &= !from_bb;
        self.all_occupied &= !from_bb;
        hash ^= keys.piece_key(us, mv.piece as usize, mv.from as usize);
        if mv.piece == Piece::Pawn {
            pawn_hash ^= keys.piece_key(us, mv.piece as usize, mv.from as usize);
        }

        // Взятие (включая en passant)
        if let Some(captured) = mv.captured {
            let cap_sq: u8 = if mv.is_en_passant {
                if us == 0 { mv.to - 8 } else { mv.to + 8 }
            } else {
                mv.to
            };
            let cap_bb = 1u64 << cap_sq;
            self.pieces[them][captured as usize] &= !cap_bb;
            self.occupied[them] &= !cap_bb;
            self.all_occupied &= !cap_bb;
            hash ^= keys.piece_key(them, captured as usize, cap_sq as usize);
            if captured == Piece::Pawn {
                pawn_hash ^= keys.piece_key(them, Piece::Pawn as usize, cap_sq as usize);
            }
            self.halfmove_clock = 0;
        }

        // Ставим фигуру (с учётом превращения)
        let final_piece = mv.promotion.unwrap_or(mv.piece);
        self.pieces[us][final_piece as usize] |= to_bb;
        self.occupied[us] |= to_bb;
        self.all_occupied |= to_bb;
        hash ^= keys.piece_key(us, final_piece as usize, mv.to as usize);
        // Пешка дошла до последней горизонтали и превратилась — пешкой быть
        // перестала: в пешечном хэше остаётся только её уход с `from`.
        if mv.piece == Piece::Pawn && mv.promotion.is_none() {
            pawn_hash ^= keys.piece_key(us, Piece::Pawn as usize, mv.to as usize);
        }

        // Рокировка: двигаем ладью
        if mv.is_castle {
            let (rf, rt) = match mv.to {
                6 => (7u8, 5u8),
                2 => (0, 3),
                62 => (63, 61),
                58 => (56, 59),
                _ => (0, 0),
            };
            let rb = (1u64 << rf) | (1u64 << rt);
            self.pieces[us][Piece::Rook as usize] ^= rb;
            self.occupied[us] ^= rb;
            self.all_occupied ^= rb;
            hash ^= keys.piece_key(us, Piece::Rook as usize, rf as usize)
                ^ keys.piece_key(us, Piece::Rook as usize, rt as usize);
        }

        // Права на рокировку
        let old_rights = self.castling_rights;
        self.castling_rights &= castle_mask(mv.from) & castle_mask(mv.to);
        hash ^= keys.castling_key(old_rights) ^ keys.castling_key(self.castling_rights);

        // Клетка en passant: ставим только если рядом есть пешка соперника,
        // которая реально может взять на проходе
        self.en_passant_square = if mv.piece == Piece::Pawn
            && (mv.to as i16 - mv.from as i16).abs() == 16
        {
            let ep = (mv.from + mv.to) / 2;
            let ep_attackers =
                Self::pawn_attacks_bb(ep as usize, self.side_to_move)
                    & self.pieces[them][Piece::Pawn as usize];
            if ep_attackers != 0 {
                Some(ep)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(ep) = self.en_passant_square {
            hash ^= keys.en_passant_key((ep % 8) as usize);
        }

        // Счётчики
        if mv.piece == Piece::Pawn {
            self.halfmove_clock = 0;
        } else if mv.captured.is_none() {
            self.halfmove_clock += 1;
        }

        self.side_to_move = self.side_to_move.opposite();
        if self.side_to_move == Color::White {
            self.fullmove_number += 1;
        }

        hash ^= keys.side_key();
        self.hash = hash;
        self.pawn_hash = pawn_hash;
    }

    fn pawn_attacks_bb(sq: usize, color: Color) -> Bitboard {
        let bb = 1u64 << sq;
        if color == Color::White {
            ((bb << 7) & !FILE_H) | ((bb << 9) & !FILE_A)
        } else {
            ((bb >> 7) & !FILE_A) | ((bb >> 9) & !FILE_H)
        }
    }

    fn knight_attacks_bb(sq: usize) -> Bitboard {
        let (r, f) = ((sq / 8) as i32, (sq % 8) as i32);
        let mut a = 0u64;
        for (dr, df) in [(-2, -1), (-2, 1), (-1, -2), (-1, 2), (1, -2), (1, 2), (2, -1), (2, 1)] {
            let (nr, nf) = (r + dr, f + df);
            if (0..8).contains(&nr) && (0..8).contains(&nf) {
                a |= 1u64 << (nr * 8 + nf);
            }
        }
        a
    }

    fn king_attacks_bb(sq: usize) -> Bitboard {
        let (r, f) = ((sq / 8) as i32, (sq % 8) as i32);
        let mut a = 0u64;
        for dr in -1..=1 {
            for df in -1..=1 {
                if dr == 0 && df == 0 {
                    continue;
                }
                let (nr, nf) = (r + dr, f + df);
                if (0..8).contains(&nr) && (0..8).contains(&nf) {
                    a |= 1u64 << (nr * 8 + nf);
                }
            }
        }
        a
    }

    pub fn is_square_attacked(&self, square: u8, by_color: Color) -> bool {
        let magic = crate::magic::MagicBitboards::get();
        let b = by_color as usize;
        let sq = square as usize;
        let occ = self.all_occupied;

        if Self::pawn_attacks_bb(sq, by_color.opposite()) & self.pieces[b][Piece::Pawn as usize] != 0 {
            return true;
        }
        if Self::knight_attacks_bb(sq) & self.pieces[b][Piece::Knight as usize] != 0 {
            return true;
        }
        if Self::king_attacks_bb(sq) & self.pieces[b][Piece::King as usize] != 0 {
            return true;
        }

        let diag = self.pieces[b][Piece::Bishop as usize] | self.pieces[b][Piece::Queen as usize];
        if magic.get_bishop_attacks(sq, occ) & diag != 0 {
            return true;
        }
        let orth = self.pieces[b][Piece::Rook as usize] | self.pieces[b][Piece::Queen as usize];
        if magic.get_rook_attacks(sq, occ) & orth != 0 {
            return true;
        }

        false
    }

    pub fn in_check(&self) -> bool {
        let color = self.side_to_move as usize;
        let king_bb = self.pieces[color][Piece::King as usize];
        if king_bb == 0 {
            return false;
        }
        let king_square = king_bb.trailing_zeros() as u8;
        self.is_square_attacked(king_square, self.side_to_move.opposite())
    }
}

impl Default for Board {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::movegen::MoveGenerator;
    use crate::zobrist::Zobrist;
    fn perft(board: &Board, gen: &MoveGenerator, depth: u8) -> u64 {
        if depth == 0 {
            return 1;
        }
        let mut nodes = 0u64;
        let mut list = MoveList::new();
        gen.generate_moves(board, &mut list);
        for i in 0..list.len() {
            let mut b = *board;
            b.make_move(list.moves[i]);
            nodes += perft(&b, gen, depth - 1);
        }
        nodes
    }

    #[test]
    fn perft_startpos() {
        let gen = MoveGenerator::get();
        let b = Board::new();
        assert_eq!(perft(&b, gen, 1), 20);
        assert_eq!(perft(&b, gen, 2), 400);
        assert_eq!(perft(&b, gen, 3), 8_902);
        assert_eq!(perft(&b, gen, 4), 197_281);
    }

    #[test]
    #[ignore] // медленно в debug: cargo test --release -- --ignored
    fn perft_startpos_d5() {
        let gen = MoveGenerator::get();
        let b = Board::new();
        assert_eq!(perft(&b, gen, 5), 4_865_609);
    }

    #[test]
    fn perft_kiwipete() {
        let gen = MoveGenerator::get();
        let b = Board::from_fen(
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
        );
        assert_eq!(perft(&b, gen, 1), 48);
        assert_eq!(perft(&b, gen, 2), 2_039);
        assert_eq!(perft(&b, gen, 3), 97_862);
    }

    #[test]
    #[ignore]
    fn perft_kiwipete_d4() {
        let gen = MoveGenerator::get();
        let b = Board::from_fen(
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
        );
        assert_eq!(perft(&b, gen, 4), 4_085_603);
    }

    #[test]
    fn perft_position3() {
        // ep-взятия, pinned-пешки
        let gen = MoveGenerator::get();
        let b = Board::from_fen("8/2p5/3p4/KP5r/1R3p1k/8/4P1P1/8 w - - 0 1");
        assert_eq!(perft(&b, gen, 1), 14);
        assert_eq!(perft(&b, gen, 2), 191);
        assert_eq!(perft(&b, gen, 3), 2_812);
        assert_eq!(perft(&b, gen, 4), 43_238);
    }

    #[test]
    fn perft_position4() {
        // превращения и шахи
        let gen = MoveGenerator::get();
        let b = Board::from_fen(
            "r3k2r/Pppp1ppp/1b3nbN/nP6/BBP1P3/q4N2/Pp1P2PP/R2Q1RK1 w kq - 0 1",
        );
        assert_eq!(perft(&b, gen, 1), 6);
        assert_eq!(perft(&b, gen, 2), 264);
        assert_eq!(perft(&b, gen, 3), 9_467);
    }

    // v1.1.0: две дополнительные эталонные perft-позиции CPW —
    // нагрузка на новые маски шаха/связок в легальной генерации.
    #[test]
    fn perft_position5() {
        // превращения, шахи, рокировки (сложный узел)
        let gen = MoveGenerator::get();
        let b = Board::from_fen("rnbq1k1r/pp1Pbppp/2p5/8/2B5/8/PPP1NnPP/RNBQK2R w KQ - 1 8");
        assert_eq!(perft(&b, gen, 1), 44);
        assert_eq!(perft(&b, gen, 2), 1_486);
        assert_eq!(perft(&b, gen, 3), 62_379);
    }

    #[test]
    fn perft_position6() {
        // сбалансированная миттельшпильная позиция со взятиями и шахами
        let gen = MoveGenerator::get();
        let b = Board::from_fen(
            "r4rk1/1pp1qppp/p1np1n2/2b1p1B1/2B1P1b1/P1NP1N2/1PP1QPPP/R4RK1 w - - 0 10",
        );
        assert_eq!(perft(&b, gen, 1), 46);
        assert_eq!(perft(&b, gen, 2), 2_079);
        assert_eq!(perft(&b, gen, 3), 89_890);
    }

    #[test]
    fn incremental_hash_matches_recompute() {
        // Случайные партии из разных стартовых позиций: после КАЖДОГО хода
        // инкрементальный хэш обязан совпадать с полным пересчётом.
        let gen = MoveGenerator::get();
        let starts = [
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
            "8/2p5/3p4/KP5r/1R3p1k/8/4P1P1/8 w - - 0 1",
            "r3k2r/Pppp1ppp/1b3nbN/nP6/BBP1P3/q4N2/Pp1P2PP/R2Q1RK1 w kq - 0 1",
        ];
        let mut rng = 0x1234_5678_9ABC_DEF0u64;
        for fen in starts {
            let mut board = Board::from_fen(fen);
            for _ in 0..160 {
                let mut list = MoveList::new();
                gen.generate_moves(&board, &mut list);
                if list.is_empty() {
                    break;
                }
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let mv = list.moves[(rng as usize) % list.len()];
                board.make_move(mv);
                assert_eq!(
                    board.hash,
                    Zobrist::hash(&board),
                    "hash mismatch after {:?} in {}",
                    mv,
                    fen
                );
            }
        }
    }

    #[test]
    fn incremental_pawn_hash_matches_recompute() {
        // v1.2.0: пешечный хэш тоже обязан совпадать с полным пересчётом
        // после каждого хода (включая взятия пешек, en passant и превращения).
        let gen = MoveGenerator::get();
        let starts = [
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1",
            "r3k2r/p1ppqpb1/bn2pnp1/3PN3/1p2P3/2N2Q1p/PPPBBPPP/R3K2R w KQkq - 0 1",
            "r3k2r/Pppp1ppp/1b3nbN/nP6/BBP1P3/q4N2/Pp1P2PP/R2Q1RK1 w kq - 0 1",
            "rnbq1k1r/pp1Pbppp/2p5/8/2B5/8/PPP1NnPP/RNBQK2R w KQ - 1 8",
        ];
        let mut rng = 0x0FED_CBA9_8765_4321u64;
        for fen in starts {
            let mut board = Board::from_fen(fen);
            for _ in 0..160 {
                let mut list = MoveList::new();
                gen.generate_moves(&board, &mut list);
                if list.is_empty() {
                    break;
                }
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let mv = list.moves[(rng as usize) % list.len()];
                board.make_move(mv);
                assert_eq!(
                    board.pawn_hash,
                    Zobrist::pawn_hash(&board),
                    "pawn hash mismatch after {:?} in {}",
                    mv,
                    fen
                );
            }
        }
    }

    #[test]
    fn en_passant_normalized() {
        // ep-клетка без пешки соперника рядом — «мёртвая», должна сбрасываться
        let b = Board::from_fen("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1");
        assert_eq!(b.en_passant_square, None, "нет чёрных пешек d4/f4 — ep некому брать");

        // а здесь взять можно: пешка e5 может взять чёрную пешку d5 на проходе
        let b2 = Board::from_fen("rnbqkbnr/ppp1pppp/8/3pP3/8/8/PPPP1PPP/RNBQKBNR w KQkq d6 0 3");
        assert!(b2.en_passant_square.is_some(), "пешка e5 может взять на d6");
    }
}
