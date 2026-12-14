use crate::move_generation::mov::{Move, piece_type};
use crate::move_generation::move_lookup::SyzygyReader;
use crate::move_generation::{Board, Moves};
use crate::search_threads::transposition_table::{EntryResult, TranspositionTable};
use crate::search_threads::{SearchResult, evaluation, is_decisive, is_mate_score, print_info};
use crate::{move_generation, nnue};
use minstant::Instant;
use pyrrhic_rs::TableBases;
use pyrrhic_rs::tablebases::WdlProbeResult::*;
use rand::seq::SliceRandom;
use std::cell::Cell;
use std::cmp::{Reverse, max};
use std::io::{Write, stdout};
use std::mem::MaybeUninit;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub(super) const MAX_DEPTH: u8 = 64;
pub(super) const MAX_PLIES: u8 = 128;
const MAX_MOVES: usize = 218;

/// Gravity saturation bounds for the history tables.
const MAX_BUTTERFLY_HISTORY: i32 = 16_384;
const MAX_CONTINUATION_HISTORY: i32 = 16_384;
const MAX_CAPTURE_HISTORY: i32 = 16_384;
const CORRECTION_SIZE: usize = 16_384;
const CORRECTION_LIMIT: i32 = 16_384;
const CORRECTION_SCALE: i32 = 512;

const CONT_PIECES: usize = 12;
const CONT_SQUARES: usize = 64;
const CONTINUATION_HISTORY_SIZE: usize =
    2 * CONT_PIECES * CONT_SQUARES * CONT_PIECES * CONT_SQUARES;

/// Flat index into the continuation history.
#[inline]
fn continuation_index(
    offset: usize,
    prev_piece: usize,
    prev_to: usize,
    curr_piece: usize,
    curr_to: usize,
) -> usize {
    (((offset * CONT_PIECES + prev_piece) * CONT_SQUARES + prev_to) * CONT_PIECES + curr_piece)
        * CONT_SQUARES
        + curr_to
}

/// Calculate soft and hard time limits
pub(crate) fn compute_time_limits(
    time_left_ms: u64,
    increment_ms: u64,
    overhead_ms: u64,
    moves_played: u32,
) -> (u64, u64) {
    if time_left_ms == u64::MAX {
        return (u64::MAX, u64::MAX);
    }
    let available = time_left_ms.max(1) as f64;
    let increment = increment_ms as f64;
    // Expect fewer moves left as the game goes on, but always plan for at least 30
    let moves_left = (60.0 - moves_played as f64 / 2.0).max(30.0);
    // Ramp up multiplier for time left as game goes on
    let ramp = (0.2 + 0.05 * moves_played as f64).min(1.0);
    // Base time limit: This value dominates for early moves, but is
    // overshadowed by other factors later in the game
    // The base is deliberately short to avoid wasting a bunch of time early
    let base = (available / moves_left + increment * 0.75) * ramp;
    let soft = base
        .min(available * 0.05 + increment * 0.5)
        .min(available)
        .max(1.0) as u64;
    let hard = (available * 0.1 + increment * 0.75).min(available).max(1.0) as u64;
    (
        soft.saturating_sub(overhead_ms).max(10),
        hard.saturating_sub(overhead_ms).max(10),
    )
}

pub struct Search {
    pub(crate) nodes_searched: u64,
    butterfly_history: Box<[[[i32; 64]; 64]; 2]>,
    continuation_history: Box<[i32]>,
    capture_history: Box<[[[i16; 6]; 64]; 12]>,
    pawn_correction: Box<[[i32; CORRECTION_SIZE]; 2]>,
    non_pawn_correction: Box<[[[i32; CORRECTION_SIZE]; 2]; 2]>,
    counter_moves: Box<[[Move; 64]; 12]>,
    move_stack: [StackEntry; MAX_PLIES as usize + 1],
    root_depth: u8,
}

#[derive(Copy, Clone)]
struct StackEntry {
    mov: Move,
    static_eval: i16,
    piece_type: u8,
    killer: [Option<Move>; 2],
    excluded: Option<Move>,
}
impl StackEntry {
    #[inline]
    fn set_leading_move(&mut self, mov: &Move, board: &Board) {
        self.mov = *mov;
        self.piece_type = Self::get_piece_type(mov, board);
    }

    fn get_piece_type(mov: &Move, board: &Board) -> u8 {
        if mov.is_null() {
            return 12;
        }
        board.get_piece_at_square(mov.starting_index()).unwrap() + (board.white_to_move() as u8 * 6)
    }

    fn push_killer(&mut self, mov: Move) {
        // Only shift when this is a genuinely new killer, otherwise a repeated
        // cutoff would fill both slots with the same move and drop the second killer.
        if self.killer[0] != Some(mov) {
            self.killer[1] = self.killer[0];
            self.killer[0] = Some(mov);
        }
    }
}

struct SortedMoves {
    moves: [Move; MAX_MOVES],
    length: usize,
}

impl SortedMoves {
    fn as_slice(&self) -> &[Move] {
        &self.moves[..self.length]
    }
}

impl Deref for SortedMoves {
    type Target = [Move];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl DerefMut for SortedMoves {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.moves[..self.length]
    }
}

impl Default for StackEntry {
    fn default() -> Self {
        Self {
            mov: Move::null(),
            static_eval: 0,
            piece_type: 12,
            killer: [None; 2],
            excluded: None,
        }
    }
}

pub struct SearchState<'a> {
    pub transposition_table: &'a TranspositionTable,
    pub tablebase_reader: &'a Option<TableBases<SyzygyReader>>,
    pub stop_signal: &'a AtomicBool,
    pub ponder: &'a AtomicBool,
    pub nodes_searched: &'a AtomicU64,
    pub soft_limit_ms: u64,
    pub hard_limit_ms: u64,
    pub timer: Instant,
    pub clock: Cell<Instant>,
    /// Whether this search started in ponder mode
    pub was_pondering: Cell<bool>,
    pub max_depth: u8,
}

impl SearchState<'_> {
    #[inline]
    fn elapsed_ms(&self) -> u64 {
        if self.was_pondering.get() && !self.ponder.load(Relaxed) {
            self.clock.set(Instant::now());
            self.was_pondering.set(false);
        }
        self.clock.get().elapsed().as_millis() as u64
    }
}

impl Search {
    pub fn new() -> Self {
        Self {
            nodes_searched: 0,
            butterfly_history: Box::new([[[0; 64]; 64]; 2]),
            continuation_history: vec![0i32; CONTINUATION_HISTORY_SIZE].into_boxed_slice(),
            capture_history: Box::new([[[0i16; 6]; 64]; 12]),
            pawn_correction: Box::new([[0; CORRECTION_SIZE]; 2]),
            non_pawn_correction: Box::new([[[0; CORRECTION_SIZE]; 2]; 2]),
            counter_moves: Box::new([[Move::null(); 64]; 12]),
            move_stack: [StackEntry::default(); MAX_PLIES as usize + 1],
            root_depth: 0,
        }
    }

    pub(super) fn reset_history(&mut self) {
        *self.butterfly_history = [[[0; 64]; 64]; 2];
        self.continuation_history.fill(0);
        *self.capture_history = [[[0; 6]; 64]; 12];
        self.pawn_correction
            .iter_mut()
            .flatten()
            .for_each(|c| *c = 0);
        self.non_pawn_correction
            .iter_mut()
            .flatten()
            .flatten()
            .for_each(|c| *c = 0);
        *self.counter_moves = [[Move::null(); 64]; 12];
    }

    fn time_ok_hard(search_state: &SearchState) -> bool {
        if search_state.stop_signal.load(Relaxed) {
            return false;
        }
        // While pondering, never stop thinking
        if search_state.ponder.load(Relaxed) {
            return true;
        }
        if search_state.max_depth < MAX_DEPTH {
            return true;
        }
        search_state.elapsed_ms() < search_state.hard_limit_ms
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn search(
        &mut self,
        board: &mut Board,
        search_state: &SearchState,
        search_id: usize,
    ) -> SearchResult {
        // State reset
        self.nodes_searched = 0;
        self.move_stack.fill(StackEntry::default());
        self.butterfly_history
            .iter_mut()
            .flatten()
            .flatten()
            .for_each(|score| *score /= 2);
        self.continuation_history
            .iter_mut()
            .for_each(|score| *score /= 2);
        self.capture_history
            .iter_mut()
            .flatten()
            .flatten()
            .for_each(|score| *score /= 2);

        let legal_moves = move_generation::legal_moves(board);
        if legal_moves.length == 0 {
            panic!(
                "Attempted to search_threads and eval board {} when we're checkmated",
                board
            );
        }

        if legal_moves.length == 1 {
            return SearchResult {
                depth: 0,
                best_ply: 0,
                score: nnue::evaluate(board),
                best_move: legal_moves[0],
            };
        }

        let color = if board.white_to_move() { 1 } else { -1 };

        let tt_result = search_state.transposition_table.get(board.zobrist_hash, 0);
        let mut tt_move = None;
        if let Some(result) = tt_result {
            tt_move = Some(result.best_move);
        }
        let mut sorted_moves = self.sort_moves(board, &legal_moves, tt_move, [None; 2], None, 0);
        if search_id > 0 {
            sorted_moves[1..].shuffle(&mut rand::rng());
        }
        let mut sorted_moves: Vec<(Move, i16)> = sorted_moves.iter().map(|&m| (m, 0)).collect();

        let raw_static_eval = tt_result.map_or_else(|| nnue::evaluate(board), |r| r.static_score);
        self.move_stack[0].static_eval = self.corrected_eval(board, raw_static_eval);

        let mut best_score = tt_result.map_or_else(|| -i16::MAX, |r| r.search_score);
        let mut best_move = sorted_moves[0].0;
        let mut best_depth = tt_result.map_or_else(|| 0, |r| r.depth);
        let mut best_ply = 0;
        let mut best_move_stability = 0;
        let mut last_best_move = tt_move.unwrap_or(Move::null());

        let mut mate_finding = tt_result.is_some_and(|r| is_mate_score(r.search_score));
        let mut previous_score = best_score;

        // Iterative deepening: Information from previous searches can make the next search faster, so searching the
        // same position over and over with increasing depth is faster than doing a fixed depth search
        // Vary the starting depth to search different lines
        let start_depth = (search_id % 4) as u8;
        'iterative_deepening: for depth in start_depth..MAX_DEPTH.min(search_state.max_depth) {
            self.root_depth = depth;
            // Sort moves by evaluation from previous search
            if depth > 0 {
                sorted_moves.sort_by_key(|&(_, eval)| Reverse(eval));
                if search_id > 0 {
                    // Shuffle moves if not on main thread to encourage exploration of different lines
                    sorted_moves[1..].shuffle(&mut rand::rng());
                }
            }

            let mut delta = 24 + 3 * (search_id % 3) as i16;
            // On shallow depths, use a full window since the previous depth's evaluation is
            // likely to be too unstable
            let (mut alpha, mut beta) = if depth <= 4 {
                (-i16::MAX, i16::MAX)
            } else {
                // The evaluation with this current depth is likely
                // to be close to the evaluation from the previous depth
                (
                    best_score.saturating_sub(delta).max(-i16::MAX),
                    best_score.saturating_add(delta),
                )
            };

            let mut alpha_start = alpha;
            'aspiration: loop {
                let mut depth_best_score = -i16::MAX;
                let mut depth_best_move = best_move;
                let mut depth_best_ply = 0;
                for i in 0..sorted_moves.len() {
                    let (mov, sort_eval) = &mut sorted_moves[i];
                    self.move_stack[0].set_leading_move(mov, board);
                    let metadata = board.make_move(mov);

                    if search_id == 0 && search_state.timer.elapsed().as_secs_f64() > 1.5 {
                        let mut out = stdout().lock();
                        writeln!(
                            out,
                            "info depth {} currmove {} currmovenumber {}",
                            depth + 1,
                            mov,
                            i + 1
                        )
                        .unwrap();
                        out.flush().unwrap();
                    }

                    // The first move is likely to be the best move, so do a full search
                    let result = if i == 0 || depth < 2 {
                        self.negamax(
                            board,
                            search_state,
                            depth,
                            0,
                            -beta,
                            -alpha,
                            -color,
                            false,
                            mate_finding,
                        )
                    } else {
                        // Moves that aren't the first one probably aren't as good, so do a null window search
                        // to confirm that they're not better than the best move
                        let mut res = self.negamax(
                            board,
                            search_state,
                            depth,
                            0,
                            -alpha - 1,
                            -alpha,
                            -color,
                            true,
                            mate_finding,
                        );
                        if let Some((score, _)) = res
                            && -score > alpha
                            && -score < beta
                        {
                            // If it's worth looking at, do a full search
                            res = self.negamax(
                                board,
                                search_state,
                                depth,
                                0,
                                -beta,
                                -alpha,
                                -color,
                                false,
                                mate_finding,
                            );
                        }
                        res
                    };

                    if result.is_none() {
                        // If the search got canceled and the best move changed,
                        // keep it, since by definition it's an improvement over
                        // the last iteration's best move.
                        if depth_best_move != best_move {
                            best_move = depth_best_move;
                            best_ply = depth_best_ply;
                        }
                        board.unmake_move(mov, metadata);
                        break 'iterative_deepening;
                    }

                    let (eval, searched_ply) = result.unwrap();
                    let eval = -eval;

                    *sort_eval = eval;

                    board.unmake_move(mov, metadata);

                    // Update best move
                    if eval > depth_best_score {
                        depth_best_score = eval;
                        depth_best_move = *mov;
                        depth_best_ply = searched_ply;
                    }
                    // Update alpha
                    // Moves must be at least as good as the best score we've seen so far
                    if eval > alpha {
                        alpha = eval;
                    }
                    if alpha >= beta {
                        // Fail high: we need to redo the search with a larger window, and to look at this new move
                        // first
                        sorted_moves.swap(0, i);
                        break;
                    }

                    if !Self::time_ok_hard(search_state) {
                        break 'iterative_deepening;
                    }
                }

                // Check if root search failed outside the aspiration window
                if depth_best_score <= alpha_start {
                    // Fail-low: widen alpha downward and re-search
                    alpha = depth_best_score.saturating_sub(delta).max(-i16::MAX);
                    alpha_start = alpha;
                    delta *= 2;
                    if delta > 500 {
                        alpha = -i16::MAX;
                        alpha_start = -i16::MAX;
                    }
                } else if depth_best_score >= beta {
                    // Fail-high: widen beta upward and re-search
                    beta = depth_best_score.saturating_add(delta);
                    alpha = alpha_start; // Reset alpha
                    delta *= 2;
                    if delta > 500 {
                        beta = i16::MAX;
                    }
                } else {
                    // Exact score found, break
                    best_score = depth_best_score;
                    best_move = depth_best_move;
                    best_depth = depth;
                    best_ply = depth_best_ply;
                    break 'aspiration;
                }
            }
            if search_id == 0 {
                let score = if depth > 0 { best_score } else { 0 };
                let time = search_state.timer.elapsed().as_secs_f64();
                let nodes = search_state.nodes_searched.load(Ordering::Relaxed)
                    + (self.nodes_searched & 2047);
                print_info(
                    depth,
                    best_ply,
                    score,
                    time,
                    nodes,
                    search_state.transposition_table.get_filled(),
                );
            }

            // We've reached the maximum depth, any further search is meaningless, so exit all threads early
            if depth + 1 == MAX_DEPTH {
                search_state.stop_signal.store(true, Ordering::Relaxed);
                break 'iterative_deepening;
            }
            if mate_finding && Search::IMMEDIATE_MATE_SCORE - best_score.abs() < depth as i16 {
                search_state.stop_signal.store(true, Ordering::Relaxed);
                break 'iterative_deepening;
            }

            if search_state.max_depth == MAX_DEPTH && !search_state.ponder.load(Relaxed) {
                // If the best move stayed the same, we don't need to spend that much more
                // time on it
                if best_move == last_best_move {
                    best_move_stability += 1;
                } else {
                    best_move_stability = 0;
                    last_best_move = best_move;
                }
                const STABILITY_SCALE: [f64; 7] = [2.0, 1.5, 1.2, 1.0, 0.8, 0.75, 0.5];
                let mut scale = STABILITY_SCALE[best_move_stability.min(6) as usize];
                if depth > 1 && best_score < previous_score - 30 {
                    scale *= 1.25;
                }
                let soft_limit = (search_state.soft_limit_ms as f64 * scale) as u64;
                if search_state.elapsed_ms() >= soft_limit.min(search_state.hard_limit_ms) {
                    break 'iterative_deepening;
                }
            }

            previous_score = best_score;

            if !mate_finding && is_decisive(best_score) {
                mate_finding = true;
            }
        }

        if best_score == -i16::MAX {
            best_score = 0;
        }

        // self.count_nodes only adds to the global total mod 2047, so the remainder is added after the search
        search_state
            .nodes_searched
            .fetch_add(self.nodes_searched & 2047, Ordering::Relaxed);
        SearchResult {
            depth: best_depth,
            best_ply,
            score: best_score,
            best_move,
        }
    }

    pub(super) const IMMEDIATE_MATE_SCORE: i16 = i16::MAX - MAX_PLIES as i16;
    pub(super) const IMMEDIATE_EGTB_SCORE: i16 = 20_000;

    #[allow(clippy::too_many_arguments)]
    fn negamax(
        &mut self,
        board: &mut Board,
        search_state: &SearchState,
        depth: u8,
        search_ply: u8,
        alpha: i16,
        beta: i16,
        color: i16,
        cut_node: bool,
        mate_finding: bool,
    ) -> Option<(i16, u8)> {
        // Draw by FIDE rules
        if board.get_halfmove_clock() >= 100
            || board.is_repetition(search_ply)
            || board.draw_by_insufficient_material()
        {
            return Some((0, search_ply));
        }
        self.count_nodes(search_state.nodes_searched);

        // Mate distance pruning
        // Alpha can't possibly be worse than getting checkmated right now, if it is it means we already found a
        // faster mate elsewhere
        // Same for beta
        let mut alpha = alpha.max(-Self::IMMEDIATE_MATE_SCORE + search_ply as i16);
        let beta = beta.min(Self::IMMEDIATE_MATE_SCORE - search_ply as i16);
        if alpha >= beta {
            return Some((alpha, search_ply));
        }

        let alpha_original = alpha;

        let excluded_move = self
            .move_stack
            .get(search_ply as usize)
            .and_then(|entry| entry.excluded);

        let pv_node = i32::from(beta) - i32::from(alpha) > 1;
        let all_node = !(pv_node || cut_node);

        let tt_result = search_state
            .transposition_table
            .get(board.zobrist_hash, search_ply);
        let mut tt_move = None;
        if let Some(tt_result) = tt_result {
            tt_move = Some(tt_result.best_move);
            // Don't do TT cutoffs if doing a singular extension scout search
            // or if the position is close to running out of halfmoves
            if excluded_move.is_none()
                && board.get_halfmove_clock() < 90
                && tt_result.depth >= depth
            {
                let non_pv = !pv_node;
                match tt_result.node_type {
                    1 if non_pv && tt_result.search_score <= alpha => {
                        return Some((tt_result.search_score, search_ply));
                    } // Upper bound
                    0 => return Some((tt_result.search_score, search_ply)), // Exact
                    -1 if non_pv && tt_result.search_score >= beta => {
                        return Some((tt_result.search_score, search_ply));
                    } // Lower bound
                    _ => {}
                }
            }
        }

        if let Ok(tablebase_probe) = board.probe_syzygy_wdl(search_state.tablebase_reader) {
            let score = match tablebase_probe {
                Win => Self::IMMEDIATE_EGTB_SCORE - (search_ply as i16),
                Loss => (search_ply as i16) - Self::IMMEDIATE_EGTB_SCORE,
                _ => 0,
            };
            search_state.transposition_table.insert(
                board.zobrist_hash,
                EntryResult {
                    search_score: score,
                    static_score: tt_result
                        .map_or_else(|| nnue::evaluate(board), |tt_result| tt_result.static_score),
                    depth: u8::MAX,
                    node_type: 0,
                    best_move: Move::null(),
                },
                search_ply,
            );
            return Some((score, search_ply));
        }

        let moves = move_generation::legal_moves(board);
        if moves.length == 0 {
            return if moves.check {
                Some((search_ply as i16 - Self::IMMEDIATE_MATE_SCORE, search_ply)) // Checkmate
            } else {
                Some((0, search_ply)) // Draw by no legal moves
            };
        }
        let in_check = moves.check;

        let raw_static_eval =
            tt_result.map_or_else(|| nnue::evaluate(board), |tt_result| tt_result.static_score);

        let corrected_static_eval = if in_check {
            raw_static_eval
        } else {
            self.corrected_eval(board, raw_static_eval)
        };
        let mut static_eval = corrected_static_eval;
        if let Some(result) = tt_result
            && !is_mate_score(result.search_score)
            && match result.node_type {
                0 => true,
                -1 => result.search_score > static_eval,
                1 => result.search_score < static_eval,
                _ => false,
            }
        {
            static_eval = result.search_score;
        }

        // If at max depth or max plies, start the quiescence search
        if depth == 0 || search_ply >= MAX_PLIES {
            return self.quiescence(
                board,
                raw_static_eval,
                search_state,
                if in_check {
                    moves
                } else {
                    moves.filter_tactical_moves()
                },
                alpha,
                beta,
                search_ply,
            );
        }

        // Razoring: If the static eval is *really* bad, do a quick quiescence search
        // to verify that a searched eval is still bad
        if !mate_finding
            && !in_check
            && excluded_move.is_none()
            && all_node
            && i32::from(static_eval) < i32::from(alpha) - 341 * i32::from(depth)
        {
            let result = self.quiescence(
                board,
                raw_static_eval,
                search_state,
                moves.filter_tactical_moves(),
                alpha,
                alpha + 1,
                search_ply,
            )?;

            let score = result.0;
            if score <= alpha {
                return Some((score, search_ply));
            }
        }

        self.move_stack[search_ply as usize + 1].static_eval = corrected_static_eval;
        let improving = if search_ply < 2 {
            false
        } else {
            corrected_static_eval > self.move_stack[search_ply as usize - 1].static_eval
        };

        // Reverse futility pruning: If the static eval is *really* good, just skip searching since
        // any possible move is unlikely to fall below beta.
        if !mate_finding
            && excluded_move.is_none()
            && !pv_node
            && !in_check
            && depth <= 6
            && i32::from(static_eval) >= i32::from(beta) + 79 * i32::from(depth)
        {
            return Some((static_eval, search_ply));
        }

        let maybe_singular = tt_result.filter(|tt_result| {
            excluded_move.is_none()
                && search_ply > 0
                && depth > 6
                && tt_result.depth >= depth - 3
                && tt_result.node_type != 1
        });

        // Null move pruning:
        // Passing our turn is *disastrously* bad, so if passing our turn still ends up with a good score,
        // then this line of search is too good to be true
        if !pv_node
            && !in_check
            && !mate_finding
            && excluded_move.is_none()
            // Don't allow two null moves in a row
            && !self.move_stack[search_ply as usize].mov.is_null()
            && i32::from(static_eval) >= i32::from(beta)
            && corrected_static_eval >= beta
            && depth >= 3
            // Avoid passing in pawn endings or when only the opponent has pieces.
            && (if board.white_to_move() { board.white } else { board.black })
                & !(board.kings | board.pawns)
                != 0
        {
            let reduction = (3
                + depth as i32 / 4
                + ((i32::from(static_eval) - i32::from(beta)) / 200).clamp(0, 3))
                as u8;

            self.move_stack[search_ply as usize + 1].set_leading_move(&Move::null(), board);
            let metadata = board.make_move(&Move::null());
            let result = self.negamax(
                board,
                search_state,
                depth.saturating_sub(reduction + 1).max(1),
                search_ply + 1,
                -beta,
                -beta + 1,
                -color,
                false,
                mate_finding,
            );
            board.unmake_move(&Move::null(), metadata);
            let (eval, _) = result?;
            let eval = -eval;

            if eval >= beta {
                return Some((eval, search_ply));
            }
        }

        // // ProbCut
        // // If a winning capture exists and a reduced search shows that the capture is very good,
        // // then this line is probably too good to be true
        // let prob_cut_beta = beta.saturating_add(194);
        // if !in_check
        //     && !pv_node
        //     && excluded_move.is_none()
        //     && !mate_finding
        //     && !is_decisive(beta)
        //     && depth >= 5
        //     && !(tt_result.is_some() && tt_result.unwrap().search_score < prob_cut_beta)
        // {
        //     // Only look at tactical moves
        //     let sorted_moves = self.sort_moves(
        //         board,
        //         &moves.filter_tactical_moves(),
        //         tt_move,
        //         [None; 2],
        //         None,
        //         search_ply,
        //     );
        //
        //     for mov in sorted_moves.as_slice().iter() {
        //         if excluded_move.is_some_and(|excluded_move| *mov == excluded_move) {
        //             continue;
        //         }
        //         if evaluation::static_exchange_evaluation(board, mov) < prob_cut_beta - static_eval
        //         {
        //             continue;
        //         }
        //
        //         self.move_stack[search_ply as usize + 1].set_leading_move(mov, board);
        //         let metadata = board.make_move(mov);
        //         let search = self.quiescence(
        //             board,
        //             search_state
        //                 .transposition_table
        //                 .get(board.zobrist_hash, search_ply + 1)
        //                 .map_or_else(|| nnue::evaluate(board), |tt_result| tt_result.static_score),
        //             search_state,
        //             move_generation::legal_tactical_moves(board),
        //             -prob_cut_beta,
        //             -prob_cut_beta + 1,
        //             search_ply + 1,
        //         );
        //         if search.is_none() {
        //             board.unmake_move(mov, metadata);
        //             return None;
        //         }
        //         let (mut eval, mut search_plies) = search.unwrap();
        //         eval *= -1;
        //
        //         const PROB_CUT_DELTA_DEPTH: u8 = 4;
        //         if eval >= prob_cut_beta && depth > PROB_CUT_DELTA_DEPTH {
        //             let search = self.negamax(
        //                 board,
        //                 search_state,
        //                 depth - PROB_CUT_DELTA_DEPTH,
        //                 search_ply + 1,
        //                 -prob_cut_beta,
        //                 -prob_cut_beta + 1,
        //                 -color,
        //                 !cut_node,
        //                 mate_finding,
        //             );
        //             if search.is_none() {
        //                 board.unmake_move(mov, metadata);
        //                 return None;
        //             }
        //             (eval, search_plies) = search.unwrap();
        //             eval *= -1;
        //         }
        //
        //         board.unmake_move(mov, metadata);
        //
        //         if eval > prob_cut_beta {
        //             search_state.transposition_table.insert(
        //                 board.zobrist_hash,
        //                 EntryResult {
        //                     search_score: eval,
        //                     static_score: raw_static_eval,
        //                     depth: depth - (PROB_CUT_DELTA_DEPTH - 1),
        //                     node_type: -1,
        //                     best_move: *mov,
        //                 },
        //                 search_ply,
        //             );
        //             return Some((eval, search_plies));
        //         }
        //     }
        // }

        let mut extensions = -1;
        // Single reply extension
        if moves.length == 1 || moves.check {
            extensions += 1;
        }
        // Internal Iterative Reduction: A move without a TT move is likely to be a bad move.
        if !all_node && depth >= 4 && tt_move.is_none() {
            extensions -= 1;
        }

        let counter_move = self.counter_move(search_ply);
        let sorted_moves = self.sort_moves(
            board,
            &moves,
            tt_move,
            self.move_stack[search_ply as usize].killer,
            counter_move,
            search_ply,
        );

        let mut best_move = sorted_moves[0];
        let mut best_value = -i16::MAX;
        let mut best_searched_ply = search_ply;

        let mut quiets_tried = [MaybeUninit::<Move>::uninit(); 218];
        let mut quiets_tried_count = 0;
        let mut captures_tried = [MaybeUninit::<Move>::uninit(); 218];
        let mut captures_tried_count = 0;

        let late_move_limit = (3 + (depth as i32) * (depth as i32)) / (2 - improving as i32);
        for i in 0..sorted_moves.len() {
            if !Self::time_ok_hard(search_state) {
                return None;
            }
            let mov = sorted_moves[i];
            // Singular verification: search every move except the one being tested.
            if Some(mov) == excluded_move {
                continue;
            }

            let quiet = !mov.is_capture() && !mov.is_promotion();

            if !mate_finding
                && !in_check
                && quiet
                && !move_generation::move_puts_king_in_check(board, &mov)
            {
                // Late move pruning
                if !pv_node && depth <= 8 && quiets_tried_count as i32 >= late_move_limit {
                    continue;
                }
                // Futility pruning: If the static eval is *really* bad, then skip this move
                if excluded_move.is_none()
                    && !pv_node
                    && depth <= 10
                    && i > 0
                    && i32::from(static_eval) + 81 * i32::from(depth) <= i32::from(alpha)
                {
                    continue;
                }
            }

            // SEE pruning: skip moves that SEE determines to be bad
            if excluded_move.is_none() && !mate_finding && !in_check && depth <= 8 && i > 0 {
                let see = i32::from(evaluation::static_exchange_evaluation(board, &mov));
                let threshold = if quiet {
                    -60 * i32::from(depth)
                } else {
                    -25 * i32::from(depth) * i32::from(depth)
                };
                if see < threshold {
                    continue;
                }
            }

            let mut move_extension = extensions;

            // Singular extension
            // If all other moves are worse than the TT move by some margin, extend the move
            if search_ply > 0
                && depth >= 5
                && !mate_finding
                && (search_ply as i32) < 2 * self.root_depth as i32
                && let Some(tt_result) = maybe_singular
                && tt_result.best_move == mov
            {
                let tt_score = tt_result.search_score;
                let singular_beta = tt_score - 2 * depth as i16;
                let singular_depth = (depth - 1) / 2;

                // Do a search at this board state but exclude the TT move
                self.move_stack[search_ply as usize].excluded = Some(mov);
                let score = self.negamax(
                    board,
                    search_state,
                    singular_depth,
                    search_ply,
                    singular_beta - 1,
                    singular_beta,
                    color,
                    cut_node,
                    mate_finding,
                );
                self.move_stack[search_ply as usize].excluded = None;
                let (score, _) = score?;

                // If this move is singular, extend it
                if score < singular_beta {
                    move_extension += 1;
                }
                // Multi-cut: if this move isn't singular and our margin is better than beta, we already know it's at
                // least as good as singular_beta.
                else if singular_beta >= beta {
                    return Some((singular_beta, search_ply));
                }
                // If other moves failed high over the margin, but the margin is less than beta,
                // It can't be determined if the TT move is singular, so reduce the TT move in favor of other moves
                else if tt_score >= beta || cut_node {
                    move_extension = -4;
                }
            }

            self.move_stack[search_ply as usize + 1].set_leading_move(&mov, board);
            let reduced = depth > 2 && sorted_moves.len() > 3 && i > 1 && quiet;
            let quiet_history = if quiet && reduced {
                self.quiet_history(board, &mov, search_ply)
            } else {
                0
            };
            let metadata = board.make_move(&mov);
            let search = if i == 0 || depth < 2 {
                self.negamax(
                    board,
                    search_state,
                    max(0, depth as i8 + move_extension) as u8,
                    search_ply + 1,
                    -beta,
                    -alpha,
                    -color,
                    // If PV node, it's not a cut node
                    // If all-node, invert cut node
                    if pv_node { false } else { !cut_node },
                    mate_finding,
                )
            } else {
                let full_depth = max(0, depth as i8 + extensions) as u8;
                let search_depth = if reduced {
                    // A killer or the counter move is worth trying at closer to full depth
                    let late_but_likely = self.move_stack[search_ply as usize]
                        .killer
                        .contains(&Some(mov))
                        || counter_move == Some(mov);
                    let reduction = ((5.58 * i as f32 / sorted_moves.len() as f32).ceil() as i8
                        - pv_node as i8
                        + !improving as i8
                        - late_but_likely as i8
                        - (quiet_history / 16_384) as i8)
                        .max(0);
                    max(1, depth as i8 + extensions - reduction) as u8
                } else {
                    full_depth
                };
                // Moves that aren't first probably aren't worth looking at, so do a null-window
                // search (at reduced depth for late moves) to confirm that's the case
                let mut result = self.negamax(
                    board,
                    search_state,
                    search_depth,
                    search_ply + 1,
                    -alpha - 1,
                    -alpha,
                    -color,
                    true,
                    mate_finding,
                );
                // A reduced search beat alpha: verify at full depth, still with a null window
                if search_depth < full_depth && result.is_some_and(|r| -r.0 > alpha) {
                    result = self.negamax(
                        board,
                        search_state,
                        full_depth,
                        search_ply + 1,
                        -alpha - 1,
                        -alpha,
                        -color,
                        !cut_node,
                        mate_finding,
                    );
                }
                // Only a move that lands strictly inside (alpha, beta) needs an exact score.
                // In null-window nodes beta == alpha + 1, so this never re-searches there.
                if result.is_some_and(|r| -r.0 > alpha && -r.0 < beta) {
                    result = self.negamax(
                        board,
                        search_state,
                        full_depth,
                        search_ply + 1,
                        -beta,
                        -alpha,
                        -color,
                        false,
                        mate_finding,
                    );
                }
                result
            };

            if search.is_none() {
                board.unmake_move(&mov, metadata);
                return None;
            }

            let (value, searched_ply) = search.unwrap();

            let value = -value;

            board.unmake_move(&mov, metadata);
            if value > best_value {
                best_value = value;
                best_move = mov;
                best_searched_ply = searched_ply;
            }
            if value > alpha {
                alpha = value;
                if alpha >= beta {
                    let bonus =
                        (16 * depth as i32 * depth as i32 + 32 * depth as i32).min(1200) as i16;
                    if !mov.is_capture() && !mov.is_promotion() {
                        // If a quiet move is so good it causes a beta cutoff, then it should be given
                        // priority in move ordering
                        self.move_stack[search_ply as usize].push_killer(mov);
                        if let Some(prev) = self.read_history(search_ply, 1)
                            && (prev.piece_type as usize) < CONT_PIECES
                        {
                            self.counter_moves[prev.piece_type as usize]
                                [prev.mov.ending_index() as usize] = mov;
                        }
                        self.update_history(board, &mov, search_ply, bonus);
                        // Punish quiet moves that were searched before this new best move
                        for earlier in &quiets_tried[0..quiets_tried_count] {
                            // Safety: quiets_tried_count is incremented every time a capture is tried,
                            // so no earlier move can be uninitialized
                            let earlier = unsafe { earlier.assume_init() };
                            self.update_history(board, &earlier, search_ply, -bonus);
                        }
                    } else if mov.is_capture() {
                        // Likewise, captures that are so good it causes a beta cutoff should be given priority
                        self.update_capture_history(board, &mov, bonus);
                    }
                    // A cutoff by any move means captures tried before it were worse
                    for earlier in &captures_tried[0..captures_tried_count] {
                        // Safety: captures_tried_count is incremented every time a capture is tried,
                        // so no earlier move can be uninitialized
                        let earlier = unsafe { earlier.assume_init() };
                        self.update_capture_history(board, &earlier, -bonus);
                    }
                    break;
                }
            }

            if quiet {
                quiets_tried[quiets_tried_count] = MaybeUninit::new(mov);
                quiets_tried_count += 1;
            } else if mov.is_capture() {
                captures_tried[captures_tried_count] = MaybeUninit::new(mov);
                captures_tried_count += 1;
            }
        }

        // Don't write to TT if doing a singular extension scout search
        if excluded_move.is_none() {
            let evaluation_type = if best_value <= alpha_original {
                1
            } else if best_value >= beta {
                -1
            } else {
                0
            };
            search_state.transposition_table.insert(
                board.zobrist_hash,
                EntryResult::new(
                    depth,
                    best_value,
                    raw_static_eval,
                    evaluation_type,
                    best_move,
                ),
                search_ply,
            );

            let best_is_quiet =
                best_move == Move::null() || (!best_move.is_capture() && !best_move.is_promotion());
            if !in_check
                && best_is_quiet
                && !is_decisive(best_value)
                && !(evaluation_type == -1 && best_value <= corrected_static_eval)
                && !(evaluation_type == 1 && best_value >= corrected_static_eval)
            {
                self.update_correction(
                    board,
                    depth,
                    i32::from(best_value) - i32::from(corrected_static_eval),
                );
            }
        }
        Some((best_value, best_searched_ply))
    }

    #[allow(clippy::too_many_arguments)]
    fn quiescence(
        &mut self,
        board: &mut Board,
        raw_eval: i16,
        search_state: &SearchState,
        moves: Moves,
        alpha: i16,
        beta: i16,
        search_ply: u8,
    ) -> Option<(i16, u8)> {
        if !Self::time_ok_hard(search_state) {
            return None;
        }

        // Draw by FIDE rules
        if board.get_halfmove_clock() >= 100
            || board.is_repetition(search_ply)
            || board.draw_by_insufficient_material()
        {
            return Some((0, search_ply));
        }

        let tt_result = search_state
            .transposition_table
            .get(board.zobrist_hash, search_ply);
        if let Some(tt_result) = tt_result {
            let non_pv = i32::from(beta) - i32::from(alpha) <= 1;
            let cutoff = match tt_result.node_type {
                1 => non_pv && tt_result.search_score <= alpha, // upper bound
                0 => true,                                      // exact
                -1 => non_pv && tt_result.search_score >= beta, // lower bound
                _ => false,
            };
            if cutoff {
                return Some((tt_result.search_score, search_ply));
            }
        }
        let tt_move = tt_result.map(|tt| tt.best_move);
        let raw_static_eval = tt_result.map_or(raw_eval, |tt_result| tt_result.static_score);
        let in_check = moves.check;
        let static_eval = if in_check {
            raw_static_eval
        } else {
            self.corrected_eval(board, raw_static_eval)
        };

        if moves.length == 0 {
            return if in_check {
                Some((search_ply as i16 - Self::IMMEDIATE_MATE_SCORE, search_ply)) // Checkmate
            } else {
                Some((static_eval, search_ply)) // No more tactical moves to be made
            };
        }

        // Evaluate if doing nothing is better
        // If it is, return immediately
        if static_eval >= beta && !in_check {
            return Some((static_eval, search_ply));
        }
        // Otherwise, no move that could be made should be worse than doing nothing
        let (mut alpha, mut best_value) = if in_check {
            (alpha, -i16::MAX)
        } else {
            (alpha.max(static_eval), static_eval)
        };

        let moves = self.sort_moves(board, &moves, tt_move, [None; 2], None, 0);

        let mut best_move = Move::null();
        let mut best_search_ply = search_ply;
        for mov in moves.as_slice().iter().copied() {
            if !Self::time_ok_hard(search_state) {
                return None;
            }

            if !in_check && mov.is_capture() {
                let capture_type = if mov.is_en_passant() {
                    0
                } else {
                    board.get_piece_at_square(mov.ending_index()).unwrap() as usize
                };
                // Delta pruning: If even a generous bonus won't raise alpha, skip
                if static_eval + evaluation::piece_value(capture_type) + 211 <= alpha {
                    continue;
                }
                // Do static exchange evaluation
                if evaluation::static_exchange_evaluation(board, &mov) < 0 {
                    continue;
                }
            }

            self.count_nodes(search_state.nodes_searched);

            let metadata = board.make_move(&mov);
            let result = self.quiescence(
                board,
                nnue::evaluate(board),
                search_state,
                move_generation::legal_tactical_moves(board),
                -beta,
                -alpha,
                search_ply + 1,
            );
            board.unmake_move(&mov, metadata);

            let (eval, searched_ply) = result?;
            let eval = -eval;

            if eval > best_value {
                best_value = eval;
                best_move = mov;
                best_search_ply = searched_ply;
            }
            if eval > alpha {
                alpha = eval;
                if alpha >= beta {
                    break;
                }
            }
        }

        // Quiescence never yields an exact score, so store a bound.
        let node_type = if best_value >= beta { -1 } else { 1 };
        search_state.transposition_table.insert(
            board.zobrist_hash,
            EntryResult {
                search_score: best_value,
                static_score: raw_static_eval,
                depth: 0,
                node_type,
                best_move,
            },
            search_ply,
        );

        Some((best_value, best_search_ply))
    }

    fn sort_moves(
        &self,
        board: &mut Board,
        moves: &Moves,
        tt_move: Option<Move>,
        killer_moves: [Option<Move>; 2],
        counter_move: Option<Move>,
        search_ply: u8,
    ) -> SortedMoves {
        // Pack a signed score and move into a single u32 sort key. XOR-ing the
        // sign bit makes unsigned ordering match signed score ordering.
        fn pack(score: i16, mov: &Move) -> u32 {
            (((score as u16) ^ 0x8000) as u32) << 16 | mov.data as u32
        }
        let mut packed_moves = [0; MAX_MOVES];
        for i in 0..moves.length {
            let mov = &moves[i];
            if let Some(tt_move) = tt_move
                && tt_move.eq(mov)
            {
                // Moves previously evaluated to be the best in the TT are placed first
                packed_moves[i] = pack(i16::MAX, mov);
                continue;
            }
            if let Some(killer_index) = killer_moves.iter().position(|k| *k == Some(*mov)) {
                // Order above normal quiets but below captures. The base must stay above the
                // largest scaled quiet score (~8192) and below the cheapest capture (~10976).
                packed_moves[i] = pack(8_000 - killer_index as i16, mov);
                continue;
            }
            if counter_move == Some(*mov) {
                // The quiet move that refuted the opponent's previous move, just below killers
                packed_moves[i] = pack(7_998, mov);
                continue;
            }
            let value = if mov.is_capture() {
                // En passant moves don't have the captured piece at the end square, so special case it
                let capture_type = if mov.is_en_passant() {
                    piece_type::PAWN
                } else {
                    board.get_piece_at_square(mov.ending_index()).unwrap()
                };

                let history = self.capture_history[StackEntry::get_piece_type(mov, board) as usize]
                    [mov.ending_index() as usize][capture_type as usize]
                    / 16;

                let eval = evaluation::static_exchange_evaluation(board, mov);
                if eval != 0 {
                    eval + (15_000 * eval.signum()) + history // Bad captures are scored below quiet moves
                } else {
                    10_000
                        + evaluation::mvv_lva(
                            board.get_piece_at_square(mov.starting_index()).unwrap() as usize,
                            capture_type as usize,
                        )
                        + history
                }
            } else {
                // The history gravity caps are large, so scale it back down to fit below the countermove level
                const QUIET_HISTORY_DIVISOR: i32 = 8;
                (self.quiet_history(board, mov, search_ply) / QUIET_HISTORY_DIVISOR) as i16
            };
            packed_moves[i] = pack(value, mov);
        }
        packed_moves[..moves.length].sort_unstable_by_key(|packed| Reverse(*packed));
        let mut sorted_moves = SortedMoves {
            moves: [Move::null(); MAX_MOVES],
            length: moves.length,
        };
        for (mov, packed) in sorted_moves
            .moves
            .iter_mut()
            .zip(&packed_moves[..moves.length])
        {
            *mov = Move {
                data: (packed & 0xFFFF) as u16,
            };
        }
        sorted_moves
    }

    fn quiet_history(&self, board: &Board, mov: &Move, search_ply: u8) -> i32 {
        let mut history_score = self.butterfly_history[board.white_to_move() as usize]
            [mov.starting_index() as usize][mov.ending_index() as usize];
        let curr = StackEntry::get_piece_type(mov, board) as usize;
        let to = mov.ending_index() as usize;
        if let Some(h) = self.read_history(search_ply, 1) {
            history_score += 2 * self.continuation_history[continuation_index(
                0,
                h.piece_type as usize,
                h.mov.ending_index() as usize,
                curr,
                to,
            )]
        }
        if let Some(h) = self.read_history(search_ply, 2) {
            history_score += self.continuation_history[continuation_index(
                1,
                h.piece_type as usize,
                h.mov.ending_index() as usize,
                curr,
                to,
            )]
        }
        history_score
    }

    fn counter_move(&self, search_ply: u8) -> Option<Move> {
        let prev = self.read_history(search_ply, 1)?;
        if prev.piece_type as usize >= CONT_PIECES {
            return None;
        }
        let mov = self.counter_moves[prev.piece_type as usize][prev.mov.ending_index() as usize];
        (!mov.is_null()).then_some(mov)
    }

    fn update_capture_history(&mut self, board: &Board, mov: &Move, bonus: i16) {
        let max_history = MAX_CAPTURE_HISTORY;
        let victim = if mov.is_en_passant() {
            piece_type::PAWN
        } else {
            board.get_piece_at_square(mov.ending_index()).unwrap()
        };
        let attacker = StackEntry::get_piece_type(mov, board) as usize;
        let entry =
            &mut self.capture_history[attacker][mov.ending_index() as usize][victim as usize];
        let bonus = (bonus as i32).clamp(-max_history, max_history);
        *entry += (bonus - *entry as i32 * bonus.abs() / max_history)
            .clamp(-max_history, max_history) as i16;
    }

    fn read_history(&self, ply: u8, offset: usize) -> Option<StackEntry> {
        // `move_stack[k]` holds the move that led to node ply `k`, so the context `offset`
        // plies before a node at `ply` lives at `ply - offset + 1`.
        let idx = ply as isize - offset as isize + 1;
        if idx < 0 || idx as usize >= self.move_stack.len() {
            return None;
        }
        let entry = self.move_stack[idx as usize];
        (!entry.mov.is_null()).then_some(entry)
    }

    fn update_history(&mut self, board: &Board, mov: &Move, search_ply: u8, bonus: i16) {
        let max_butterfly = MAX_BUTTERFLY_HISTORY;
        let bonus = bonus as i32;
        let clamped_butterfly = bonus.clamp(-max_butterfly, max_butterfly);
        let butterfly_score = &mut self.butterfly_history[board.white_to_move() as usize]
            [mov.starting_index() as usize][mov.ending_index() as usize];
        *butterfly_score += (clamped_butterfly
            - *butterfly_score * clamped_butterfly.abs() / max_butterfly)
            .clamp(-max_butterfly, max_butterfly);

        let max_continuation = MAX_CONTINUATION_HISTORY;
        let piece_type = StackEntry::get_piece_type(mov, board);
        let end_square = mov.ending_index();
        let clamped_continuation = bonus.clamp(-max_continuation, max_continuation);
        for offset in 1..=2usize {
            if let Some(history) = self.read_history(search_ply, offset) {
                let entry = &mut self.continuation_history[continuation_index(
                    offset - 1,
                    history.piece_type as usize,
                    history.mov.ending_index() as usize,
                    piece_type as usize,
                    end_square as usize,
                )];
                *entry += (clamped_continuation
                    - *entry * clamped_continuation.abs() / max_continuation)
                    .clamp(-max_continuation, max_continuation);
            }
        }
    }

    fn corrected_eval(&self, board: &Board, raw_eval: i16) -> i16 {
        let side = (!board.white_to_move()) as usize;
        let keys = Self::correction_keys(board);
        let correction = self.pawn_correction[side][keys[0]] * 2
            + self.non_pawn_correction[side][0][keys[1]]
            + self.non_pawn_correction[side][1][keys[2]];
        let max_eval = i32::from(Self::IMMEDIATE_MATE_SCORE) - i32::from(MAX_PLIES) - 1;
        (i32::from(raw_eval) + correction / CORRECTION_SCALE).clamp(-max_eval, max_eval) as i16
    }

    fn update_correction(&mut self, board: &Board, depth: u8, difference: i32) {
        let side = (!board.white_to_move()) as usize;
        let keys = Self::correction_keys(board);
        let bonus = (difference * i32::from(depth.min(16)) * 2)
            .clamp(-CORRECTION_LIMIT / 8, CORRECTION_LIMIT / 8);

        #[inline(always)]
        fn update_correction_entry(entry: &mut i32, bonus: i32) {
            *entry += bonus - *entry * bonus.abs() / CORRECTION_LIMIT;
        }
        update_correction_entry(&mut self.pawn_correction[side][keys[0]], bonus);
        update_correction_entry(&mut self.non_pawn_correction[side][0][keys[1]], bonus);
        update_correction_entry(&mut self.non_pawn_correction[side][1][keys[2]], bonus);
    }

    #[inline(always)]
    fn correction_keys(board: &Board) -> [usize; 3] {
        #[inline(always)]
        fn mix(value: u64, seed: u64) -> u64 {
            let value = (value ^ seed).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            (value ^ (value >> 31)).wrapping_mul(0xBF58_476D_1CE4_E5B9)
        }

        const SHIFT: u32 = 64 - CORRECTION_SIZE.trailing_zeros();
        let pawns = mix(board.pawns & board.white, 1) ^ mix(board.pawns & board.black, 2);
        let pieces = |color: u64| {
            mix(board.knights & color, 3)
                ^ mix(board.bishops & color, 4)
                ^ mix(board.rooks & color, 5)
                ^ mix(board.queens & color, 6)
                ^ mix(board.kings & color, 7)
        };
        [
            (pawns >> SHIFT) as usize,
            (pieces(board.white) >> SHIFT) as usize,
            (pieces(board.black) >> SHIFT) as usize,
        ]
    }

    fn count_nodes(&mut self, nodes_searched: &AtomicU64) {
        self.nodes_searched += 1;
        // Only add to global counter every 2048 nodes to reduce contention
        if self.nodes_searched & 2047 == 0 {
            nodes_searched.fetch_add(2048, Ordering::Relaxed);
        }
    }
}
