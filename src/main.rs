mod board;
mod movegen;
mod search;
mod evaluation;
mod uci;
mod zobrist;
mod transposition;
mod magic;
mod see;

use uci::UciEngine;

/// Стек потока, на котором крутится UCI-цикл.
/// ФИКС v1.3.1 падения «thread 'main' has overflowed its stack» на Windows:
/// у главного потока там дефолтный стек 1 МБ, и рекурсия поиска с крупными
/// локальными буферами в него не помещалась. Теперь весь движок живёт в
/// потоке с зарезервированным стеком 64 МБ, а сам поиск — в рабочем потоке
/// со стеком 256 МБ (см. uci.rs). Резерв выделяется лениво, реально
/// расходуется только используемая часть.
const UCI_THREAD_STACK_BYTES: usize = 64 * 1024 * 1024;

fn main() {
    // v1.3.1: ленивая инициализация magic-таблиц генерирует их при ПЕРВОМ
    // поиске (~0.5 с) — это съедало короткий movetime первого хода. Инициализируем
    // заранее, до старта UCI-цикла.
    let _ = crate::magic::MagicBitboards::get();
    let _ = crate::movegen::MoveGenerator::get();

    println!("Noksiy Chess Engine v1.3.1");
    println!("The world's strongest AI-written chess engine in Rust");
    println!("100% AI-generated code");
    println!("Type 'uci' to start UCI protocol");
    println!();

    let handle = std::thread::Builder::new()
        .name("noksiy-uci".to_string())
        .stack_size(UCI_THREAD_STACK_BYTES)
        .spawn(|| {
            let mut engine = UciEngine::new();
            engine.run();
        })
        .expect("не удалось запустить поток UCI");

    handle.join().ok();
}
