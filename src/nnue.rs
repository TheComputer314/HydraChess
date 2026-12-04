use crate::move_generation::Board;
use std::sync::OnceLock;

pub const HIDDEN_SIZE: usize = 256;
/// Features per perspective: 2 colors * 6 piece types * 64 squares.
#[allow(dead_code)] // used by the .nnue loader, which is not wired up yet
pub const FEATURES: usize = 768;

/// Quantization scale of the feature activations.
pub const QA: i32 = 255;
/// Quantization scale of the output layer's int8 weights.
pub const QB: i32 = 64;
/// Scale to centipawns.
pub const SCALE: i32 = 400;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Accumulator {
    pub white: [i16; HIDDEN_SIZE],
    pub black: [i16; HIDDEN_SIZE],
}

impl Accumulator {
    pub const ZERO: Accumulator = Accumulator {
        white: [0; HIDDEN_SIZE],
        black: [0; HIDDEN_SIZE],
    };
}

/// All network weights.
pub struct Network {
    pub feature_biases: [i16; HIDDEN_SIZE],
    // Input-major: feature n's weight row is feature_weights[n*N .. n*N+N]
    pub feature_weights: Vec<i16>,

    pub out_biases: [i32; 1],
    pub out_weights: Vec<i8>,
}

static NETWORK: OnceLock<Network> = OnceLock::new();

/// Loads the network. Call once, before creating any `Board`.
#[allow(dead_code)] // entry point for the .nnue loader
pub fn init(network: Network) {
    let _ = NETWORK.set(network);
}

#[inline(always)]
pub fn network() -> Option<&'static Network> {
    NETWORK.get()
}

#[inline(always)]
pub fn feature_index(
    perspective_white: bool,
    piece: usize,
    piece_is_white: bool,
    square: usize,
) -> usize {
    // Flip the rank (xor 56) on black
    let square = if perspective_white {
        square
    } else {
        square ^ 56
    };
    let relative_color = usize::from(piece_is_white == perspective_white);
    relative_color * 384 + piece * 64 + square
}

#[inline(always)]
fn add_feature(acc: &mut [i16; HIDDEN_SIZE], net: &Network, feature: usize) {
    let base = feature * HIDDEN_SIZE;
    let row = &net.feature_weights[base..base + HIDDEN_SIZE];
    for i in 0..HIDDEN_SIZE {
        acc[i] += row[i];
    }
}

#[inline(always)]
fn sub_feature(acc: &mut [i16; HIDDEN_SIZE], net: &Network, feature: usize) {
    let base = feature * HIDDEN_SIZE;
    let row = &net.feature_weights[base..base + HIDDEN_SIZE];
    for i in 0..HIDDEN_SIZE {
        acc[i] -= row[i];
    }
}

#[inline(always)]
pub fn add(
    acc: &mut Accumulator,
    net: &Network,
    piece: usize,
    piece_is_white: bool,
    square: usize,
) {
    let white_feature = feature_index(true, piece, piece_is_white, square);
    let black_feature = feature_index(false, piece, piece_is_white, square);
    add_feature(&mut acc.white, net, white_feature);
    add_feature(&mut acc.black, net, black_feature);
}

pub fn sub(
    acc: &mut Accumulator,
    net: &Network,
    piece: usize,
    piece_is_white: bool,
    square: usize,
) {
    let white_feature = feature_index(true, piece, piece_is_white, square);
    let black_feature = feature_index(false, piece, piece_is_white, square);
    sub_feature(&mut acc.white, net, white_feature);
    sub_feature(&mut acc.black, net, black_feature);
}

impl Network {
    pub fn build(&self, board: &Board) -> Accumulator {
        let mut acc = Accumulator {
            white: self.feature_biases,
            black: self.feature_biases,
        };
        for square in 0..64usize {
            let Some(piece) = board.get_piece_at_square(square as u8) else {
                continue;
            };
            let piece_is_white = board.white & (1u64 << square) != 0;
            add(&mut acc, self, piece as usize, piece_is_white, square);
        }
        acc
    }
}

/// SCReLU: squared clipped ReLU on an `i16` accumulator value.
#[inline(always)]
fn screlu(value: i16) -> u8 {
    let v = i32::from(value).clamp(0, QA);
    (v * v / QA) as u8
}

/// Evaluate the board position from the accumulator.
pub fn evaluate(board: &Board) -> i16 {
    let Some(net) = network() else {
        return 0;
    };

    let stm_white = board.white_to_move();
    // Side-to-move perspective first, then the opponent's.
    let (us, them) = if stm_white {
        (&board.nnue.white, &board.nnue.black)
    } else {
        (&board.nnue.black, &board.nnue.white)
    };

    let mut act = [0u8; 2 * HIDDEN_SIZE];
    for i in 0..HIDDEN_SIZE {
        act[i] = screlu(us[i]);
        act[HIDDEN_SIZE + i] = screlu(them[i]);
    }

    let mut out = net.out_biases[0];
    for i in 0..2 * HIDDEN_SIZE {
        out += i32::from(act[i]) * i32::from(net.out_weights[i]);
    }

    let stm_score = (out * SCALE / (QA * QB)) as i16;
    if stm_white { stm_score } else { -stm_score }
}

pub fn delta_eval(
    _mov: &crate::move_generation::mov::Move,
    _piece_type: u8,
    _white: bool,
    _pieces_left: u32,
) -> i16 {
    // TODO
    0
}

#[cfg(test)]
impl Network {
    /// Deterministic pseudo-random weights, so accumulator tests do not need a
    /// real `.nnue` file.
    pub fn deterministic() -> Network {
        fn next(state: &mut u32) -> i16 {
            *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((*state >> 16) % 33) as i16 - 16
        }

        let mut state = 0x1234_5678u32;
        let mut feature_weights = vec![0i16; FEATURES * HIDDEN_SIZE];
        for w in feature_weights.iter_mut() {
            *w = next(&mut state);
        }
        let mut out_weights = vec![0i8; 2 * HIDDEN_SIZE];
        for w in out_weights.iter_mut() {
            *w = next(&mut state) as i8;
        }

        Network {
            feature_biases: [0; HIDDEN_SIZE],
            feature_weights,
            out_biases: [0; 1],
            out_weights,
        }
    }
}
