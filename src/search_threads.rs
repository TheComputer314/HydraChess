mod evaluation;
mod searcher;
mod transposition_table;

use super::move_generation;
use super::move_generation::Board;
use crate::move_generation::mov::Move;
use crate::move_generation::move_lookup::SyzygyReader;
use crate::search_threads::searcher::{Search, SearchState};
use crate::search_threads::transposition_table::TranspositionTable;
use arc_swap::ArcSwap;
use minstant::Instant;
use pyrrhic_rs::DtzProbeValue::DtzResult;
use pyrrhic_rs::Piece::Pawn;
use pyrrhic_rs::TableBases;
use pyrrhic_rs::tablebases::WdlProbeResult::*;
use std::cell::Cell;
use std::io::Write;
use std::io::stdout;
use std::sync::Mutex;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::thread::sleep;
use std::time::Duration;

struct SearchResult {
    depth: u8,
    best_ply: u8,
    score: i16,
    best_move: Move,
    // pv: Vec<Move>, // TODO
}

struct SharedState {
    time_left: AtomicU64,
    increment: AtomicU64,
    overhead: AtomicU64,
    start_barrier: Barrier,
    end_barrier: Barrier,
    // Set only by the coordinator when workers must leave for a resize or shutdown.
    quit: AtomicBool,
    root_board: Mutex<Board>,
    transposition_table: ArcSwap<TranspositionTable>,
    tablebase_reader: ArcSwap<Option<TableBases<SyzygyReader>>>,
    results: Vec<Mutex<SearchResult>>,
    nodes_searched: AtomicU64,
    // Max depth for searching
    max_depth: AtomicU64,
    // Bumped on ucinewgame
    new_game_generation: AtomicU64,
    plies_played: AtomicU64,
}

pub struct Signals {
    pub stop_signal: Arc<AtomicBool>,
    pub operations: Arc<AtomicUsize>,
    pub ponder_signal: Arc<AtomicBool>,
    pub main_thread: thread::Thread,
}

impl Signals {
    pub fn ready_ok(&self) {
        if self.operations.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.main_thread.unpark();
        }
    }
}

pub struct SearchThreads {
    shared_state: Arc<SharedState>,
    worker_handles: Vec<thread::JoinHandle<()>>,
    stop_signal: Arc<AtomicBool>,
    ponder_signal: Arc<AtomicBool>,
}

pub(crate) const DEFAULT_SEARCH_THREADS: usize = 1;
pub(crate) const DEFAULT_HASH_MB: usize = 256;
pub(crate) const DEFAULT_OVERHEAD_MS: u64 = 10;

impl SearchThreads {
    pub fn new(signals: &Signals) -> Self {
        // Warm up the LazyLock'd lookups
        move_generation::move_lookup::initialize();

        let shared_state = Arc::new(Self::build_state(DEFAULT_SEARCH_THREADS));
        let mut new = Self {
            shared_state,
            worker_handles: Vec::new(),
            stop_signal: Arc::clone(&signals.stop_signal),
            ponder_signal: Arc::clone(&signals.ponder_signal),
        };

        new.spawn_threads(DEFAULT_SEARCH_THREADS);
        signals.ready_ok();
        new
    }

    /// Set the number of search threads.
    pub fn set_threads(&mut self, threads: usize) {
        if threads == self.worker_handles.len() {
            return;
        }

        // Tell existing workers to quit, then release them from the start barrier.
        self.shared_state.quit.store(true, Ordering::Release);
        self.shared_state.start_barrier.wait();
        // Join them: this drops their Arc clones, restoring unique ownership so we can resize.
        for handle in self.worker_handles.drain(..) {
            handle.join().unwrap();
        }

        let state_mut = Arc::get_mut(&mut self.shared_state)
            .expect("Search threads joined; no other Arc clones should remain");
        state_mut.quit.store(false, Ordering::Release);
        state_mut.start_barrier = Barrier::new(threads + 1);
        state_mut.end_barrier = Barrier::new(threads + 1);
        state_mut.results = Self::empty_results(threads);

        self.spawn_threads(threads);
    }

    pub fn set_hash(&self, size_mb: usize) {
        let size_mb = size_mb.clamp(1, 65_536);
        self.shared_state
            .transposition_table
            .store(Arc::new(TranspositionTable::new(size_mb)));
    }

    pub fn set_tablebase_path(&self, path: &String) {
        let tablebase_reader = TableBases::<SyzygyReader>::new(path);
        self.shared_state
            .tablebase_reader
            .store(Arc::new(tablebase_reader.ok()));
    }

    pub fn set_move_overhead(&self, overhead_ms: u64) {
        self.shared_state
            .overhead
            .store(overhead_ms, Ordering::Release);
    }

    fn build_state(search_threads: usize) -> SharedState {
        SharedState {
            time_left: AtomicU64::new(0),
            increment: AtomicU64::new(0),
            overhead: AtomicU64::new(DEFAULT_OVERHEAD_MS),
            // Coordinator thread is +1
            start_barrier: Barrier::new(search_threads + 1),
            end_barrier: Barrier::new(search_threads + 1),
            quit: AtomicBool::new(false),
            root_board: Mutex::new(Board::starting()),
            transposition_table: ArcSwap::from_pointee(TranspositionTable::new(DEFAULT_HASH_MB)),
            tablebase_reader: ArcSwap::from_pointee(None),
            results: Self::empty_results(search_threads),
            nodes_searched: AtomicU64::new(0),
            max_depth: AtomicU64::new(searcher::MAX_DEPTH as u64),
            new_game_generation: AtomicU64::new(0),
            plies_played: AtomicU64::new(0),
        }
    }

    fn empty_results(search_threads: usize) -> Vec<Mutex<SearchResult>> {
        (0..search_threads)
            .map(|_| {
                Mutex::new(SearchResult {
                    depth: 0,
                    best_ply: 0,
                    score: 0,
                    best_move: Move::null(),
                })
            })
            .collect()
    }

    fn spawn_threads(&mut self, search_threads: usize) {
        let mut handles = Vec::with_capacity(search_threads);
        for i in 0..search_threads {
            let state = Arc::clone(&self.shared_state);
            let stop_signal = Arc::clone(&self.stop_signal);
            let ponder_signal = Arc::clone(&self.ponder_signal);
            handles.push(thread::spawn(move || {
                let mut search = Search::new();
                let mut seen_new_game_generation =
                    state.new_game_generation.load(Ordering::Acquire);
                loop {
                    state.start_barrier.wait();
                    if state.quit.load(Ordering::Acquire) {
                        break;
                    }
                    // If a ucinewgame call has occurred, reset the history heuristic
                    let new_game_generation = state.new_game_generation.load(Ordering::Acquire);
                    if new_game_generation != seen_new_game_generation {
                        search.reset_history();
                        seen_new_game_generation = new_game_generation;
                    }
                    sleep(Duration::from_millis((i as u64) * 2));
                    let mut board = state.root_board.lock().unwrap().clone();
                    let time_left_ms = state.time_left.load(Relaxed);
                    let increment_ms = state.increment.load(Relaxed);
                    let overhead_ms = state.overhead.load(Relaxed);
                    let move_number = state.plies_played.load(Relaxed) / 2 + 1;
                    let (soft_limit_ms, hard_limit_ms) = searcher::compute_time_limits(
                        time_left_ms,
                        increment_ms,
                        overhead_ms,
                        move_number,
                    );
                    let result = search.search(
                        &mut board,
                        &SearchState {
                            transposition_table: state.transposition_table.load().as_ref(),
                            tablebase_reader: state.tablebase_reader.load().as_ref(),
                            stop_signal: &stop_signal,
                            ponder: &ponder_signal,
                            nodes_searched: &state.nodes_searched,
                            soft_limit_ms,
                            hard_limit_ms,
                            timer: Instant::now(),
                            clock: Cell::new(Instant::now()),
                            was_pondering: Cell::new(ponder_signal.load(Relaxed)),
                            max_depth: state.max_depth.load(Relaxed) as u8,
                        },
                        i,
                    );

                    *state.results[i].lock().unwrap() = result;
                    state.end_barrier.wait();
                    if state.quit.load(Ordering::Acquire) {
                        break;
                    }
                }
                println!("Thread {} finished", i);
            }));
        }

        println!("Successfully spawned {} threads", search_threads);
        self.worker_handles = handles;
    }

    pub fn new_game(&mut self) {
        *self.shared_state.root_board.lock().unwrap() = Board::starting();
        self.shared_state.transposition_table.load().clear();
        self.shared_state
            .new_game_generation
            .fetch_add(1, Ordering::Release);
        self.shared_state.plies_played.store(0, Relaxed);
    }

    pub fn position(&mut self, string: &str) {
        let parts: Vec<&str> = string.split_whitespace().collect();

        if parts[0] == "startpos" {
            *self.shared_state.root_board.lock().unwrap() = Board::starting();
            self.shared_state.plies_played.store(0, Relaxed);
            if parts.len() > 1 && parts[1] == "moves" {
                self.position_moves(&parts[2..]);
            }
        } else if parts[0] == "fen" {
            *self.shared_state.root_board.lock().unwrap() = Board::from_fen(&parts[1..7].join(" "));
            self.shared_state.plies_played.store(0, Relaxed);
            if parts.len() > 7 && parts[7] == "moves" {
                self.position_moves(&parts[8..]);
            }
        }
    }

    fn position_moves(&mut self, moves: &[&str]) {
        let mut board = self.shared_state.root_board.lock().unwrap();
        for mov in moves {
            board.move_from_uci_lan(mov);
            self.shared_state.plies_played.fetch_add(1, Relaxed);
        }
    }

    pub fn debug(&self) {
        println!("Board: {}", self.shared_state.root_board.lock().unwrap());
        println!(
            "Moves played: {}",
            self.shared_state.plies_played.load(Relaxed)
        );
    }

    /// Poll the opponent's best move to our best move from the transposition table
    fn ponder_move(&self, best_move: &Move) -> Option<Move> {
        let mut board = self.shared_state.root_board.lock().unwrap();
        let metadata = board.make_move(best_move);
        let reply = self
            .shared_state
            .transposition_table
            .load()
            .get(board.zobrist_hash, 0)
            .map(|entry| entry.best_move)
            .filter(|mov| !mov.is_null());
        board.unmake_move(best_move, metadata);
        reply
    }

    pub fn go(
        &mut self,
        white_time_left_ms: u64,
        white_increment: u64,
        black_time_left_ms: u64,
        black_increment: u64,
        max_depth: Option<u8>,
    ) {
        let time = Instant::now();
        let best_move;
        if let Ok(tb_result) = self
            .shared_state
            .root_board
            .lock()
            .unwrap()
            .probe_syzygy_root(self.shared_state.tablebase_reader.load().as_ref())
            && let DtzResult(probe_result) = tb_result.root
        {
            let score = match probe_result.wdl {
                Win | CursedWin => Search::IMMEDIATE_EGTB_SCORE,
                Loss | BlessedLoss => -Search::IMMEDIATE_EGTB_SCORE,
                Draw => 0,
            };
            best_move = if probe_result.ep {
                let start_square = probe_result.from_square;
                let end_square = probe_result.to_square;
                if end_square % 8 < start_square % 8 {
                    Move::left_en_passant(start_square)
                } else {
                    Move::right_en_passant(start_square)
                }
            } else if probe_result.promotion != Pawn {
                Move::pawn_promotion(
                    probe_result.from_square,
                    probe_result.to_square,
                    probe_result.promotion as u8,
                    self.shared_state
                        .root_board
                        .lock()
                        .unwrap()
                        .get_piece_at_square(probe_result.to_square)
                        .is_some(),
                )
            } else {
                Move::regular(
                    probe_result.from_square,
                    probe_result.to_square,
                    self.shared_state
                        .root_board
                        .lock()
                        .unwrap()
                        .get_piece_at_square(probe_result.to_square)
                        .is_some(),
                )
            };
            print_info(
                probe_result.dtz as u8 - 1,
                probe_result.dtz as u8 - 1,
                score,
                time.elapsed().as_secs_f64(),
                0,
                self.shared_state.transposition_table.load().get_filled(),
            );
        } else {
            let (time_left_ms, increment) =
                if self.shared_state.root_board.lock().unwrap().white_to_move() {
                    (white_time_left_ms, white_increment)
                } else {
                    (black_time_left_ms, black_increment)
                };
            self.shared_state.nodes_searched.store(0, Relaxed);
            self.shared_state.time_left.store(time_left_ms, Relaxed);
            self.shared_state.increment.store(increment, Relaxed);
            self.shared_state.max_depth.store(
                max_depth.unwrap_or(searcher::MAX_DEPTH).max(1) as u64,
                Relaxed,
            );
            self.shared_state.transposition_table.load().new_search();
            self.shared_state.start_barrier.wait();
            self.shared_state.end_barrier.wait();

            let best_result = self
                .shared_state
                .results
                .iter()
                .map(|m| m.lock().unwrap())
                .max_by_key(|r| (r.depth, r.score))
                .unwrap();
            print_info(
                best_result.depth,
                best_result.best_ply,
                best_result.score,
                time.elapsed().as_secs_f64(),
                self.shared_state.nodes_searched.load(Relaxed),
                self.shared_state.transposition_table.load().get_filled(),
            );
            best_move = best_result.best_move;
        }
        let ponder = self.ponder_move(&best_move);
        let mut out = stdout().lock();
        match ponder {
            Some(reply) => writeln!(out, "bestmove {} ponder {}", best_move, reply).unwrap(),
            None => writeln!(out, "bestmove {}", best_move).unwrap(),
        }
        out.flush().unwrap();
        if self
            .shared_state
            .root_board
            .lock()
            .unwrap()
            .move_is_irreversible(&best_move)
        {
            // Double increment age if the move is irreversible to more easily evict TT entries from
            // before the move is made.
            // TODO: There might be a better way to do this
            self.shared_state.transposition_table.load().new_search();
            // Clear repetition table
            self.shared_state
                .root_board
                .lock()
                .unwrap()
                .clear_repetition_table();
        }
        self.shared_state
            .root_board
            .lock()
            .unwrap()
            .make_move(&best_move);
    }
}

impl Drop for SearchThreads {
    fn drop(&mut self) {
        // Signal workers to stop, then release them from the start barrier and wait for them.
        self.shared_state.quit.store(true, Ordering::Release);
        self.shared_state.start_barrier.wait();
        for handle in self.worker_handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn is_mate_score(score: i16) -> bool {
    score.abs() >= Search::IMMEDIATE_MATE_SCORE - (searcher::MAX_PLIES as i16)
}

fn is_egtb_score(score: i16) -> bool {
    !is_mate_score(score)
        && score.abs() >= Search::IMMEDIATE_EGTB_SCORE - (searcher::MAX_PLIES as i16)
}

fn is_decisive(score: i16) -> bool {
    is_mate_score(score) || is_egtb_score(score)
}

fn print_info(depth: u8, depth_best_ply: u8, score: i16, time: f64, nodes: u64, tt_filled: f64) {
    let mut out = stdout().lock();
    if is_mate_score(score) {
        let mate_in_ply = Search::IMMEDIATE_MATE_SCORE - score.abs();
        writeln!(
            out,
            "info depth {} seldepth {} score mate {} time {} nodes {} nps {} hashfull {}",
            depth + 1,
            depth_best_ply + 1,
            (mate_in_ply / 2 + 1) * score.signum(),
            (time * 1000.0).round() as u64,
            nodes,
            (nodes as f64 / time).round() as u64,
            (tt_filled * 1000.0).round() as u64
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "info depth {} seldepth {} score cp {} time {} nodes {} nps {} hashfull {}",
            depth + 1,
            depth_best_ply + 1,
            score,
            (time * 1000.0).round() as u64,
            nodes,
            (nodes as f64 / time).round() as u64,
            (tt_filled * 1000.0).round() as u64
        )
        .unwrap();
    }
    out.flush().unwrap();
}
