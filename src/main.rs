mod move_generation;
mod nnue;
mod search_threads;

use crate::search_threads::{SearchThreads, Signals};
use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::{process, thread};

fn main() {
    if cfg!(not(debug_assertions)) {
        std::panic::set_hook(Box::new(|panic_info| {
            eprintln!("Critical engine panic: {panic_info}");

            // Immediate termination of the entire engine process
            // We want a fast exit instead of unwinding through the engine.
            process::exit(1);
        }));
    }

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut stdin_lines = stdin.lock().lines();

    let (cmd_tx, cmd_rx) = channel::<EngineCommand>();
    let stop_signal = Arc::new(AtomicBool::new(false));
    let ready_signal = Arc::new(AtomicBool::new(true));
    let ponder_signal = Arc::new(AtomicBool::new(false));

    let stop_signal_clone = stop_signal.clone();
    let ready_signal_clone = ready_signal.clone();
    let ponder_signal_clone = ponder_signal.clone();
    let main_thread = thread::current();
    let search_thread_handle = thread::spawn(move || {
        search_loop(
            cmd_rx,
            &Signals {
                stop_signal: stop_signal_clone,
                ready_signal: ready_signal_clone,
                ponder_signal: ponder_signal_clone,
                main_thread,
            },
        )
    });

    // UCI main loop: read commands from stdin line by line.
    while let Some(Ok(line)) = stdin_lines.next() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let parts: Vec<&str> = line.split_whitespace().collect();
        let command = parts.first().copied().unwrap_or("");

        match command {
            "uci" => {
                let mut out = stdout.lock();
                writeln!(out, "id name HydraChessV19").unwrap();
                writeln!(out, "id author Hydra").unwrap();
                writeln!(
                    out,
                    "option name Threads type spin default {} min 1 max 1024",
                    search_threads::DEFAULT_SEARCH_THREADS
                )
                .unwrap();
                writeln!(
                    out,
                    "option name Hash type spin default {} min 1 max 65536",
                    search_threads::DEFAULT_HASH_MB
                )
                .unwrap();
                writeln!(out, "option name SyzygyPath type string default <empty>").unwrap();
                writeln!(out, "option name Ponder type check default false").unwrap();
                writeln!(
                    out,
                    "option name Move Overhead type spin default {} min 0 max 1000",
                    search_threads::DEFAULT_OVERHEAD_MS
                )
                .unwrap();
                writeln!(out, "uciok").unwrap();
                out.flush().unwrap();
            }
            "isready" => {
                while !ready_signal.load(Ordering::Acquire) {
                    thread::park();
                }
                let mut out = stdout.lock();
                writeln!(out, "readyok").unwrap();
                out.flush().unwrap();
            }
            "ucinewgame" => {
                cmd_tx.send(EngineCommand::NewGame).unwrap();
            }
            "position" => {
                let position = parts[1..].join(" ");
                cmd_tx.send(EngineCommand::Position { position }).unwrap();
            }
            "go" => {
                stop_signal.store(false, Relaxed);
                let mut ponder = false;
                let (
                    white_time_left_ms,
                    white_increment,
                    black_time_left_ms,
                    black_increment,
                    max_depth,
                ) = if parts.len() < 2 || parts[1] == "infinite" {
                    (u64::MAX, 0, u64::MAX, 0, None)
                } else {
                    let mut temp_white_time_left_ms = u64::MAX;
                    let mut temp_white_increment = 0;
                    let mut temp_black_time_left_ms = u64::MAX;
                    let mut temp_black_increment = 0;
                    let mut temp_max_depth = None;

                    let mut i = 1;
                    loop {
                        if i >= parts.len() {
                            break;
                        }
                        if parts[i] == "ponder" {
                            ponder = true;
                            i += 1;
                            continue;
                        }
                        if parts[i] == "depth" {
                            temp_max_depth = parts[i + 1].parse::<u8>().ok();
                            i += 2;
                            continue;
                        }
                        if parts[i] == "wtime" {
                            temp_white_time_left_ms = parts[i + 1].parse().unwrap_or(u64::MAX);
                            i += 2;
                            continue;
                        } else if parts[i] == "winc" {
                            temp_white_increment = parts[i + 1].parse().unwrap_or(0);
                            i += 2;
                            continue;
                        } else if parts[i] == "btime" {
                            temp_black_time_left_ms = parts[i + 1].parse().unwrap_or(u64::MAX);
                            i += 2;
                            continue;
                        } else if parts[i] == "binc" {
                            temp_black_increment = parts[i + 1].parse().unwrap_or(0);
                            i += 2;
                            continue;
                        } else {
                            i += 1;
                        }
                    }
                    (
                        temp_white_time_left_ms,
                        temp_white_increment,
                        temp_black_time_left_ms,
                        temp_black_increment,
                        temp_max_depth,
                    )
                };

                ponder_signal.store(ponder, Ordering::Release);
                cmd_tx
                    .send(EngineCommand::Go {
                        white_time_left_ms,
                        white_increment,
                        black_time_left_ms,
                        black_increment,
                        max_depth,
                    })
                    .unwrap();
            }
            "setoption" => {
                // parts[1] == "name"
                match parts[2] {
                    "Threads" => {
                        // parts[3] == "value"
                        let threads = parts[4].parse::<usize>().unwrap();
                        stop_signal.store(true, Ordering::Relaxed);
                        cmd_tx.send(EngineCommand::SetThreads(threads)).unwrap();
                    }
                    "Hash" => {
                        // parts[3] == "value"
                        let size_mb = parts[4].parse::<usize>().unwrap();
                        ready_signal.store(false, Ordering::Release);
                        cmd_tx.send(EngineCommand::SetHash(size_mb)).unwrap();
                    }
                    "SyzygyPath" => {
                        // parts[3] == "value"
                        let path = parts[4].to_string();
                        ready_signal.store(false, Ordering::Release);
                        cmd_tx.send(EngineCommand::SetTablebasePath(path)).unwrap();
                    }
                    "Move" => {
                        if parts[3] == "Overhead" {
                            let overhead_ms = parts[5].parse::<u64>().unwrap();
                            ready_signal.store(false, Ordering::Release);
                            cmd_tx
                                .send(EngineCommand::SetMoveOverhead(overhead_ms))
                                .unwrap();
                        }
                    }
                    _ => {}
                }
            }
            "debug" => {
                cmd_tx.send(EngineCommand::Debug).unwrap();
            }
            "ponderhit" => {
                ponder_signal.store(false, Ordering::Release);
            }
            "stop" => {
                stop_signal.store(true, Ordering::Relaxed);
            }
            "quit" => {
                stop_signal.store(true, Ordering::Relaxed);
                cmd_tx.send(EngineCommand::Quit).unwrap();
                search_thread_handle.join().unwrap();
                break;
            }
            _ => {
                // Ignore unknown commands silently (common in UCI).
            }
        }
    }
}

enum EngineCommand {
    NewGame,
    Position {
        position: String,
    },
    Go {
        white_time_left_ms: u64,
        white_increment: u64,
        black_time_left_ms: u64,
        black_increment: u64,
        max_depth: Option<u8>,
    },
    SetThreads(usize),
    SetHash(usize),
    SetTablebasePath(String),
    SetMoveOverhead(u64),
    Debug,
    Quit,
}

fn search_loop(cmd_rx: Receiver<EngineCommand>, signals: &Signals) {
    let mut search = SearchThreads::new(signals);
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            EngineCommand::NewGame => {
                signals.ready_signal.store(false, Ordering::Release);
                search.new_game();
                signals.ready_signal.store(true, Ordering::Release);
                signals.main_thread.unpark();
            }
            EngineCommand::Position { position } => {
                search.position(&position);
            }
            EngineCommand::Go {
                white_time_left_ms,
                white_increment,
                black_time_left_ms,
                black_increment,
                max_depth,
            } => {
                search.go(
                    white_time_left_ms,
                    white_increment,
                    black_time_left_ms,
                    black_increment,
                    max_depth,
                );
            }
            EngineCommand::SetThreads(threads) => {
                signals.ready_signal.store(false, Ordering::Release);
                search.set_threads(threads);
                signals.ready_signal.store(true, Ordering::Release);
                signals.main_thread.unpark();
            }
            EngineCommand::SetHash(size_mb) => {
                search.set_hash(size_mb);
                signals.ready_signal.store(true, Ordering::Release);
                signals.main_thread.unpark();
            }
            EngineCommand::SetTablebasePath(path) => {
                search.set_tablebase_path(&path);
                println!("Tablebase path set to: {}", path);
                signals.ready_signal.store(true, Ordering::Release);
                signals.main_thread.unpark();
            }
            EngineCommand::SetMoveOverhead(overhead_ms) => {
                search.set_move_overhead(overhead_ms);
                signals.ready_signal.store(true, Ordering::Release);
                signals.main_thread.unpark();
            }
            EngineCommand::Debug => {
                search.debug();
            }
            EngineCommand::Quit => {
                break;
            }
        }
    }
}
