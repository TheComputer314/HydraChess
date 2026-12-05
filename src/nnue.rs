use crate::move_generation::Board;

pub const HIDDEN_SIZE: usize = 128;
/// Features per perspective: 2 colors * 6 piece types * 64 squares.
pub const FEATURES: usize = 768;

/// Quantization scale of the feature activations.
pub const QA: i16 = 255;
/// Quantization scale of the output layer's weights.
pub const QB: i16 = 64;
/// Scale to centipawns.
pub const SCALE: i32 = 200;

static NETWORK: Network = unsafe { std::mem::transmute(*include_bytes!("nnue/quantised.bin")) };

#[inline]
pub fn screlu(x: i16) -> i32 {
    let y = i32::from(x).clamp(0, i32::from(QA));
    y * y
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(C, align(64))]
pub struct Accumulator {
    pub vals: [i16; HIDDEN_SIZE],
}

impl Accumulator {
    #[inline]
    pub fn new(net: &Network) -> Self {
        net.feature_bias
    }

    #[inline]
    pub fn add_feature(&mut self, feature_idx: usize, net: &Network) {
        for (i, d) in self
            .vals
            .iter_mut()
            .zip(&net.feature_weights[feature_idx].vals)
        {
            *i += *d
        }
    }

    #[inline]
    pub fn remove_feature(&mut self, feature_idx: usize, net: &Network) {
        for (i, d) in self
            .vals
            .iter_mut()
            .zip(&net.feature_weights[feature_idx].vals)
        {
            *i -= *d
        }
    }
}

#[repr(C)]
pub struct Network {
    pub feature_weights: [Accumulator; FEATURES],
    pub feature_bias: Accumulator,
    pub output_weights: [i16; 2 * HIDDEN_SIZE],
    pub output_bias: i16,
}

impl Network {
    #[inline]
    pub fn evaluate(&self, us: &Accumulator, them: &Accumulator) -> i32 {
        // Initialise output.
        let mut output = 0;

        // Side-To-Move Accumulator -> Output.
        for (&input, &weight) in us.vals.iter().zip(&self.output_weights[..HIDDEN_SIZE]) {
            output += screlu(input) * i32::from(weight);
        }

        // Not-Side-To-Move Accumulator -> Output.
        for (&input, &weight) in them.vals.iter().zip(&self.output_weights[HIDDEN_SIZE..]) {
            output += screlu(input) * i32::from(weight);
        }

        // Reduce quantization from QA * QA * QB to QA * QB.
        output /= i32::from(QA);

        // Add bias.
        output += i32::from(self.output_bias);

        // Apply eval scale.
        output *= SCALE;

        // Remove quantisation altogether.
        output /= i32::from(QA) * i32::from(QB);

        output
    }

    pub fn build(&self, board: &Board) -> [Accumulator; 2] {
        let mut accs = [Accumulator::new(self); 2];
        for square in 0..64usize {
            let Some(piece) = board.get_piece_at_square(square as u8) else {
                continue;
            };
            let piece_is_white = board.white & (1u64 << square) != 0;
            add(&mut accs, self, piece as usize, piece_is_white, square);
        }
        accs
    }
}

#[inline(always)]
pub fn network() -> &'static Network {
    &NETWORK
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
    let relative_color = usize::from(piece_is_white != perspective_white);
    relative_color * 384 + piece * 64 + square
}

#[inline(always)]
pub fn add(
    accs: &mut [Accumulator; 2],
    net: &Network,
    piece: usize,
    piece_is_white: bool,
    square: usize,
) {
    accs[0].add_feature(feature_index(true, piece, piece_is_white, square), net);
    accs[1].add_feature(feature_index(false, piece, piece_is_white, square), net);
}

#[inline(always)]
pub fn sub(
    accs: &mut [Accumulator; 2],
    net: &Network,
    piece: usize,
    piece_is_white: bool,
    square: usize,
) {
    accs[0].remove_feature(feature_index(true, piece, piece_is_white, square), net);
    accs[1].remove_feature(feature_index(false, piece, piece_is_white, square), net);
}

#[inline]
pub fn evaluate(board: &Board) -> i16 {
    let net = network();

    let stm_white = board.white_to_move();
    // Side-to-move perspective first, then the opponent's.
    let (us, them) = if stm_white {
        (&board.nnue[0], &board.nnue[1])
    } else {
        (&board.nnue[1], &board.nnue[0])
    };

    let stm_score = net.evaluate(us, them) as i16;
    if stm_white { stm_score } else { -stm_score }
}
