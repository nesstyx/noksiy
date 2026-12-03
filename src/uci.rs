// UCI protocol implementation.
//
// v1.3.1: архитектура переработана для устранения переполнения стека на
// Windows (дефолтный стек главного потока там всего 1 МБ, а рекурсия поиска
// с крупными локальными структурами в неё не помещается):
//   * main() запускает UCI-цикл в отдельном потоке со стеком 64 МБ;
//   * поиск исполняется в ПОСТОЯННОМ рабочем потоке со стеком 256 МБ —
//     там же живёт вся структура Search (таблицы истории/PV/LMR);
//   * обмен через каналы (mpsc), без мьютексов и блокировок в горячем пути;
//   * команда "stop" теперь реально прерывает поиск (AtomicBool, проверяется
//     раз в 2048 узлов), как требует спецификация UCI.
//
// Формат вывода протокола не изменился.

use crate::board::{Board, Move};
use crate::search::Search;
use std::io::{self, BufRead};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

/// Стек рабочего потока поиска: рекурсия search/qsearch (глубина до 64 пли
/// с шаховыми продлениями) с крупными локальными буферами MoveList,
/// плюс сама структура Search (~300 КБ таблиц). 256 МБ резерва гарантируют
/// отсутствие переполнения при любой глубине; память выделяется лениво.
const SEARCH_STACK_BYTES: usize = 256 * 1024 * 1024;

/// Запрос рабочему потоку поиска.
pub enum SearchRequest {
    Go {
        board: Board,
        depth: u8,
        time_limit: Option<Duration>,
        history: Vec<u64>,
        stop: Arc<AtomicBool>,
    },
    SetHash(usize),
    Clear,
}

/// Ответ рабочего потока.
pub enum SearchReply {
    BestMove(Option<Move>),
    Done,
}

/// Запуск постоянного потока поиска с увеличенным стеком.
fn spawn_search_worker() -> (Sender<SearchRequest>, Receiver<SearchReply>) {
    let (req_tx, req_rx) = channel::<SearchRequest>();
    let (rep_tx, rep_rx) = channel::<SearchReply>();

    let _handle = std::thread::Builder::new()
        .name("noksiy-search".to_string())
        .stack_size(SEARCH_STACK_BYTES)
        .spawn(move || {
            let mut search = Search::new();
            while let Ok(req) = req_rx.recv() {
                match req {
                    SearchRequest::Go {
                        board,
                        depth,
                        time_limit,
                        history,
                        stop,
                    } => {
                        let best =
                            search.find_best_move(&board, depth, time_limit, &history, Some(stop));
                        let _ = rep_tx.send(SearchReply::BestMove(best));
                    }
                    SearchRequest::SetHash(mb) => {
                        search.set_hash_size(mb);
                        let _ = rep_tx.send(SearchReply::Done);
                    }
                    SearchRequest::Clear => {
                        search.clear_tt();
                        let _ = rep_tx.send(SearchReply::Done);
                    }
                }
            }
        })
        .expect("не удалось запустить поток поиска");

    (req_tx, rep_rx)
}

pub struct UciEngine {
    board: Board,
    /// Хэши всех позиций текущей партии (включая корень) — для детекции повторений
    history: Vec<u64>,
    req_tx: Sender<SearchRequest>,
    rep_rx: Receiver<SearchReply>,
    /// Флаг завершения (команда quit, в том числе во время поиска)
    quit: bool,
}

impl UciEngine {
    pub fn new() -> Self {
        let board = Board::new();
        let history = vec![board.hash];
        let (req_tx, rep_rx) = spawn_search_worker();
        Self {
            board,
            history,
            req_tx,
            rep_rx,
            quit: false,
        }
    }

    /// Точка входа: читает stdin в отдельном потоке-читателе и обрабатывает
    /// команды. Отдельный читатель нужен, чтобы ловить "stop"/"quit" ВО ВРЕМЯ
    /// поиска (синхронное чтение заблокировало бы их до конца перебора).
    pub fn run(&mut self) {
        let (line_tx, line_rx) = channel::<String>();
        let _reader = std::thread::Builder::new()
            .name("noksiy-stdin".to_string())
            .spawn(move || {
                let stdin = io::stdin();
                for line in stdin.lock().lines() {
                    match line {
                        Ok(l) => {
                            if line_tx.send(l).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });

        while let Ok(line) = line_rx.recv() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.is_empty() {
                continue;
            }

            match parts[0] {
                "uci" => self.uci(),
                "isready" => println!("readyok"),
                "ucinewgame" => self.new_game(),
                "position" => self.position(&parts[1..]),
                "go" => self.go(&parts[1..], &line_rx),
                "setoption" => self.setoption(&parts[1..]),
                // Во время поиска "stop" перехватывается в go(); вне поиска — no-op
                "stop" => {}
                "quit" => break,
                "d" | "display" => self.display(),
                "clear" => self.clear_tt(),
                // v1.1.0: perft с делением по корневым ходам — отладка генератора ходов
                "perft" => self.perft(&parts[1..]),
                _ => {}
            }

            if self.quit {
                break;
            }
        }
    }

    /// Разбор одной команды (используется для команд, отложенных на время поиска).
    fn process_line(&mut self, line: &str, line_rx: &Receiver<String>) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.is_empty() {
            return;
        }
        match parts[0] {
            "uci" => self.uci(),
            "isready" => println!("readyok"),
            "ucinewgame" => self.new_game(),
            "position" => self.position(&parts[1..]),
            "go" => self.go(&parts[1..], line_rx),
            "setoption" => self.setoption(&parts[1..]),
            "quit" => self.quit = true,
            "d" | "display" => self.display(),
            "clear" => self.clear_tt(),
            "perft" => self.perft(&parts[1..]),
            _ => {}
        }
    }

    fn uci(&self) {
        println!("id name Noksiy 1.3.1");
        println!("id author nesstyx & Claude & GLM (AI-generated)");
        println!("option name Hash type spin default 128 min 1 max 1024");
        println!("option name Clear Hash type button");
        println!("uciok");
    }

    fn new_game(&mut self) {
        self.board = Board::new();
        self.history.clear();
        self.history.push(self.board.hash);
        let _ = self.req_tx.send(SearchRequest::Clear);
        self.wait_done();
    }

    /// Ждёт ответа Done от рабочего потока (у конфигурационных запросов).
    fn wait_done(&self) {
        loop {
            match self.rep_rx.recv() {
                Ok(SearchReply::Done) => return,
                Ok(_) => continue, // неожиданный BestMove — пропустить
                Err(_) => return,  // поток поиска недоступен — не блокируемся
            }
        }
    }

    /// setoption name <имя> [value <значение>]
    fn setoption(&mut self, args: &[&str]) {
        if args.len() < 2 || args[0] != "name" {
            return;
        }
        let mut i = 1;
        let mut name = String::new();
        while i < args.len() && args[i] != "value" {
            if !name.is_empty() {
                name.push(' ');
            }
            name.push_str(args[i]);
            i += 1;
        }
        let value = if i < args.len() && args[i] == "value" {
            args[i + 1..].join(" ")
        } else {
            String::new()
        };

        match name.as_str() {
            "Hash" => {
                if let Ok(mb) = value.trim().parse::<usize>() {
                    let mb = mb.clamp(1, 1024);
                    let _ = self.req_tx.send(SearchRequest::SetHash(mb));
                    self.wait_done();
                    println!("info string Hash set to {} MB", mb);
                }
            }
            "Clear Hash" => {
                let _ = self.req_tx.send(SearchRequest::Clear);
                self.wait_done();
            }
            _ => {}
        }
    }

    fn clear_tt(&mut self) {
        let _ = self.req_tx.send(SearchRequest::Clear);
        self.wait_done();
        println!("info string Transposition table cleared");
    }

    /// v1.1.0: `perft <depth>` — узлы по всем легальным корневым ходам + сумма.
    /// Утилита проверки генератора ходов (эталоны: perft-позиции CPW).
    fn perft(&self, args: &[&str]) {
        let depth: u8 = match args.first().and_then(|s| s.parse().ok()) {
            Some(d) => d,
            None => {
                println!("info string usage: perft <depth>");
                return;
            }
        };
        let gen = crate::movegen::MoveGenerator::get();
        let start = std::time::Instant::now();
        let mut total = 0u64;
        let mut root_moves = crate::board::MoveList::new();
        gen.generate_moves(&self.board, &mut root_moves);
        for mv in root_moves.iter() {
            let mut b = self.board;
            b.make_move(*mv);
            let nodes = Self::perft_recurse(&b, gen, depth - 1);
            let mut label = format!(
                "{}{}",
                Self::square_to_algebraic(mv.from),
                Self::square_to_algebraic(mv.to)
            );
            if let Some(promo) = mv.promotion {
                label.push(match promo {
                    crate::board::Piece::Queen => 'q',
                    crate::board::Piece::Rook => 'r',
                    crate::board::Piece::Bishop => 'b',
                    crate::board::Piece::Knight => 'n',
                    _ => 'q',
                });
            }
            println!("{}: {}", label, nodes);
            total += nodes;
        }
        let ms = start.elapsed().as_millis();
        let nps = if ms > 0 { total * 1000 / ms as u64 } else { total };
        println!("nodes {} time {}ms nps {}", total, ms, nps);
    }

    fn perft_recurse(board: &Board, gen: &crate::movegen::MoveGenerator, depth: u8) -> u64 {
        if depth == 0 {
            return 1;
        }
        let mut nodes = 0u64;
        let mut list = crate::board::MoveList::new();
        gen.generate_moves(board, &mut list);
        for i in 0..list.len() {
            let mut b = *board;
            b.make_move(list.moves[i]);
            nodes += Self::perft_recurse(&b, gen, depth - 1);
        }
        nodes
    }

    fn position(&mut self, args: &[&str]) {
        if args.is_empty() {
            return;
        }

        match args[0] {
            "startpos" => {
                self.board = Board::new();
                self.history.clear();
                self.history.push(self.board.hash);

                // Check for moves after startpos
                if args.len() > 1 && args[1] == "moves" {
                    self.apply_moves(&args[2..]);
                }
            }
            "fen" => {
                // Collect FEN string (may contain spaces)
                let mut fen_parts = Vec::new();
                let mut i = 1;

                while i < args.len() && args[i] != "moves" {
                    fen_parts.push(args[i]);
                    i += 1;
                }

                let fen = fen_parts.join(" ");
                self.board = Board::from_fen(&fen);
                self.history.clear();
                self.history.push(self.board.hash);

                // Apply moves if present
                if i < args.len() && args[i] == "moves" {
                    self.apply_moves(&args[i + 1..]);
                }
            }
            _ => {}
        }
    }

    fn apply_moves(&mut self, move_strs: &[&str]) {
        let movegen = crate::movegen::MoveGenerator::get();

        for move_str in move_strs {
            let mut legal = crate::board::MoveList::new();
            movegen.generate_moves(&self.board, &mut legal);

            // Parse move in UCI format (e2e4, e7e8q, etc.)
            if let Some(mv) = self.parse_uci_move(move_str, &legal) {
                self.board.make_move(mv);
                // Запоминаем позицию для детекции повторений
                self.history.push(self.board.hash);
            }
        }
    }

    fn parse_uci_move(
        &self,
        move_str: &str,
        legal_moves: &crate::board::MoveList,
    ) -> Option<crate::board::Move> {
        if move_str.len() < 4 {
            return None;
        }

        let from = Self::algebraic_to_square(&move_str[0..2])?;
        let to = Self::algebraic_to_square(&move_str[2..4])?;

        // Find corresponding legal move
        for i in 0..legal_moves.len() {
            let mv = legal_moves.moves[i];
            if mv.from == from && mv.to == to {
                // Check promotion if specified
                if move_str.len() > 4 {
                    let promo_char = move_str.chars().nth(4)?;
                    let expected_promo = match promo_char {
                        'q' => crate::board::Piece::Queen,
                        'r' => crate::board::Piece::Rook,
                        'b' => crate::board::Piece::Bishop,
                        'n' => crate::board::Piece::Knight,
                        _ => return None,
                    };

                    if mv.promotion == Some(expected_promo) {
                        return Some(mv);
                    }
                } else if mv.promotion.is_none() {
                    return Some(mv);
                }
            }
        }

        None
    }

    fn algebraic_to_square(s: &str) -> Option<u8> {
        if s.len() != 2 {
            return None;
        }

        let bytes = s.as_bytes();
        let file = bytes[0] as i8 - b'a' as i8;
        let rank = bytes[1] as i8 - b'1' as i8;

        if (0..8).contains(&file) && (0..8).contains(&rank) {
            Some((rank * 8 + file) as u8)
        } else {
            None
        }
    }

    /// Запуск поиска. Пока перебор идёт в рабочем потоке, читаем входные
    /// строки: "stop"/"quit" отрабатываем немедленно (v1.3.1), остальные
    /// команды копим и обрабатываем после bestmove.
    fn go(&mut self, args: &[&str], line_rx: &Receiver<String>) {
        let mut depth: u8 = 64;
        let mut time_limit = None;
        let (mut wtime, mut btime, mut winc, mut binc) = (None, None, 0u64, 0u64);
        let mut movestogo: Option<u64> = None;
        let mut has_depth = false;

        let mut i = 0;
        while i < args.len() {
            let val = args.get(i + 1).and_then(|s| s.parse::<u64>().ok());
            match args[i] {
                "depth" => {
                    depth = val.unwrap_or(8).min(63) as u8;
                    has_depth = true;
                    i += 2;
                }
                "movetime" => {
                    if let Some(ms) = val {
                        time_limit = Some(Duration::from_millis(ms));
                    }
                    i += 2;
                }
                "wtime" => { wtime = val; i += 2; }
                "btime" => { btime = val; i += 2; }
                "winc" => { winc = val.unwrap_or(0); i += 2; }
                "binc" => { binc = val.unwrap_or(0); i += 2; }
                "movestogo" => { movestogo = val; i += 2; }
                // go ponder / go infinite: поиск до исчерпания глубины/времени
                "ponder" | "infinite" => { if args[i] == "infinite" { depth = 63; } i += 1; }
                _ => i += 1,
            }
        }

        // Управление временем
        if time_limit.is_none() {
            let (t, inc) = if self.board.side_to_move == crate::board::Color::White {
                (wtime, winc)
            } else {
                (btime, binc)
            };
            if let Some(t) = t {
                // Тайм-менеджмент v1.0: база t/20 (агрессивнее старого t/30),
                // плюс 3/4 инкремента и запас на накладные расходы (overhead).
                // Итоговый расход умножается на порог стабильности в поиске
                // (45–80%): устойчивый ход — экономим, скачущий — не бросаем.
                let base = match movestogo {
                    Some(mtg) if mtg > 0 => t / mtg.max(1),
                    _ => t / 20,
                };
                let overhead = 50.max(t / 100) as u64;
                let alloc = (base + inc * 3 / 4)
                    .min(t.saturating_sub(overhead).max(1))
                    .max(10);
                time_limit = Some(Duration::from_millis(alloc));
            } else if !has_depth {
                depth = 8;
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let _ = self.req_tx.send(SearchRequest::Go {
            board: self.board,
            depth: depth.min(63),
            time_limit,
            history: self.history.clone(),
            stop: stop.clone(),
        });

        // Ждём ответ поиска, попутно обрабатывая входные строки
        let mut pending: Vec<String> = Vec::new();
        let mut reply: Option<SearchReply> = None;
        loop {
            match self.rep_rx.recv_timeout(Duration::from_millis(2)) {
                Ok(r) => {
                    reply = Some(r);
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {
                    while let Ok(line) = line_rx.try_recv() {
                        let t = line.trim();
                        if t == "stop" {
                            stop.store(true, Ordering::Relaxed);
                        } else if t == "quit" {
                            stop.store(true, Ordering::Relaxed);
                            self.quit = true;
                        } else if !t.is_empty() {
                            pending.push(line);
                        }
                    }
                    if self.quit {
                        // Отправитель уже прислал quit: поиск вот-вот завершится
                        // по флагу — дожидаемся ответа штатно, но не тянем время
                        if let Ok(r) = self.rep_rx.recv_timeout(Duration::from_secs(5)) {
                            reply = Some(r);
                        }
                        break;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    // Поток поиска упал/закрыт — отдаём безопасный ответ
                    break;
                }
            }
        }

        match reply {
            Some(SearchReply::BestMove(Some(mv))) => println!("bestmove {}", self.format_move(&mv)),
            _ => println!("bestmove 0000"),
        }

        // Отложенные на время поиска команды — после bestmove
        for line in pending.drain(..) {
            self.process_line(&line, line_rx);
            if self.quit {
                break;
            }
        }
    }

    fn format_move(&self, mv: &crate::board::Move) -> String {
        let from = Self::square_to_algebraic(mv.from);
        let to = Self::square_to_algebraic(mv.to);

        if let Some(promo) = mv.promotion {
            let promo_char = match promo {
                crate::board::Piece::Queen => 'q',
                crate::board::Piece::Rook => 'r',
                crate::board::Piece::Bishop => 'b',
                crate::board::Piece::Knight => 'n',
                _ => 'q',
            };
            format!("{}{}{}", from, to, promo_char)
        } else {
            format!("{}{}", from, to)
        }
    }

    fn square_to_algebraic(square: u8) -> String {
        let file = (b'a' + (square % 8)) as char;
        let rank = (b'1' + (square / 8)) as char;
        format!("{}{}", file, rank)
    }

    fn display(&self) {
        println!("\n  +---+---+---+---+---+---+---+---+");
        for rank in (0..8).rev() {
            print!("{} |", rank + 1);
            for file in 0..8 {
                let square = rank * 8 + file;
                let piece_char = self.get_piece_at(square);
                print!(" {} |", piece_char);
            }
            println!("\n  +---+---+---+---+---+---+---+---+");
        }
        println!("    a   b   c   d   e   f   g   h\n");
        println!("Side to move: {:?}", self.board.side_to_move);
        println!("FEN: {}", self.board_to_fen());
    }

    fn get_piece_at(&self, square: u8) -> char {
        let sq_bb = 1u64 << square;

        for color_idx in 0..2 {
            for piece_idx in 0..6 {
                if (self.board.pieces[color_idx][piece_idx] & sq_bb) != 0 {
                    let piece_char = match piece_idx {
                        0 => 'p',
                        1 => 'n',
                        2 => 'b',
                        3 => 'r',
                        4 => 'q',
                        5 => 'k',
                        _ => ' ',
                    };

                    return if color_idx == 0 {
                        piece_char.to_ascii_uppercase()
                    } else {
                        piece_char
                    };
                }
            }
        }

        ' '
    }

    fn board_to_fen(&self) -> String {
        let mut fen = String::new();

        // Board position
        for rank in (0..8).rev() {
            let mut empty = 0;
            for file in 0..8 {
                let square = rank * 8 + file;
                let piece = self.get_piece_at(square);

                if piece == ' ' {
                    empty += 1;
                } else {
                    if empty > 0 {
                        fen.push_str(&empty.to_string());
                        empty = 0;
                    }
                    fen.push(piece);
                }
            }
            if empty > 0 {
                fen.push_str(&empty.to_string());
            }
            if rank > 0 {
                fen.push('/');
            }
        }

        // Side to move
        fen.push(' ');
        fen.push(if self.board.side_to_move == crate::board::Color::White { 'w' } else { 'b' });

        // Castling rights
        fen.push(' ');
        let mut castling = String::new();
        if self.board.castling_rights & 0b0001 != 0 { castling.push('K'); }
        if self.board.castling_rights & 0b0010 != 0 { castling.push('Q'); }
        if self.board.castling_rights & 0b0100 != 0 { castling.push('k'); }
        if self.board.castling_rights & 0b1000 != 0 { castling.push('q'); }
        fen.push_str(if castling.is_empty() { "-" } else { &castling });

        // En passant
        fen.push(' ');
        if let Some(ep) = self.board.en_passant_square {
            fen.push_str(&Self::square_to_algebraic(ep));
        } else {
            fen.push('-');
        }

        // Halfmove clock and fullmove number
        fen.push_str(&format!(" {} {}", self.board.halfmove_clock, self.board.fullmove_number));

        fen
    }
}

impl Default for UciEngine {
    fn default() -> Self {
        Self::new()
    }
}
