use crate::move_generation::Board;
use std::arch::x86_64::{
    __m512i, _mm512_add_epi32, _mm512_loadu_si512, _mm512_madd_epi16, _mm512_max_epi16,
    _mm512_min_epi16, _mm512_mullo_epi16, _mm512_set1_epi16, _mm512_setzero_si512,
    _mm512_storeu_si512,
};

pub const HIDDEN_SIZE: usize = 1024;
/// Features per perspective: 2 colors * 6 piece types * 64 squares.
const FEATURES: usize = 768;
/// Output buckets.
const NUM_OUTPUT_BUCKETS: usize = 16;

/// Maps full files to a horizontally mirrored subset.
const FILE_MIRROR: [usize; 8] = [0, 1, 2, 3, 3, 2, 1, 0];

/// Number of input buckets.
const NUM_INPUT_BUCKETS: usize = 20;

/// Input buckets, based on where the king is.
///
/// Horizontally mirrored.
#[rustfmt::skip]
const KING_BUCKETS: [u8; 32] = [
     0,  1,  2,  3,
     1,  4,  5,  6,
     2,  5,  7,  8, 
     3,  6,  8,  9,
    13, 16, 18, 19,
    12, 15, 17, 18,
    11, 14, 15, 16,
    10, 11, 12, 13
];

/// Quantization scale of the feature activations.
const QA: i16 = 255;
/// Quantization scale of the output layer's weights.
const QB: i16 = 64;
/// Scale to centipawns.
const SCALE: i32 = 400;

pub static NETWORK: Network = unsafe { std::mem::transmute(*include_bytes!("nnue/quantised.bin")) };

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
    pub feature_weights: [Accumulator; FEATURES * NUM_INPUT_BUCKETS],
    pub feature_bias: Accumulator,
    pub output_weights: [i16; NUM_OUTPUT_BUCKETS * 2 * HIDDEN_SIZE],
    pub output_bias: [i16; NUM_OUTPUT_BUCKETS],
}

impl Network {
    #[inline]
    pub fn evaluate(&self, us: &Accumulator, them: &Accumulator, bucket: usize) -> i32 {
        let weights =
            &self.output_weights[bucket * 2 * HIDDEN_SIZE..(bucket + 1) * 2 * HIDDEN_SIZE];

        let mut output = screlu_dot(&us.vals, &weights[..HIDDEN_SIZE])
            + screlu_dot(&them.vals, &weights[HIDDEN_SIZE..]);

        // Reduce quantization from QA * QA * QB to QA * QB
        output /= i32::from(QA);

        // Add bias
        output += i32::from(self.output_bias[bucket]);

        // Apply eval scale.
        output *= SCALE;

        // Undo quantization
        output /= i32::from(QA) * i32::from(QB);

        output
    }

    pub fn build(&self, board: &Board) -> [Accumulator; 2] {
        let mut accs = [Accumulator::new(self); 2];
        let white_king_sq = (board.kings & board.white).trailing_zeros() as usize;
        let black_king_sq = (board.kings & board.black).trailing_zeros() as usize;
        for square in 0..64usize {
            let Some(piece) = board.get_piece_at_square(square as u8) else {
                continue;
            };
            let piece_is_white = board.white & (1u64 << square) != 0;
            add(
                &mut accs,
                self,
                white_king_sq,
                black_king_sq,
                piece as usize,
                piece_is_white,
                square,
            );
        }
        accs
    }
}

/// SCReLu: Squared Clipped Relu
///
/// An activation function that clips the input to [0, QA] and then squares it
#[inline]
fn screlu_dot(vals: &[i16; HIDDEN_SIZE], weights: &[i16]) -> i32 {
    debug_assert_eq!(HIDDEN_SIZE % 32, 0);

    if is_x86_feature_detected!("avx512bw") {
        // Lizard SCReLU dot product
        // Instead of doing (v * v) * w, we do (v * w) * v
        // This avoids i16 overflow in the (v * v) and is much more SIMD-able
        unsafe {
            let zero = _mm512_setzero_si512();
            let qa = _mm512_set1_epi16(QA);
            let mut sum = _mm512_setzero_si512();

            let mut i = 0;
            while i < HIDDEN_SIZE {
                // Convert to SIMD's types
                let v = _mm512_loadu_si512(vals.as_ptr().add(i) as *const __m512i);
                let w = _mm512_loadu_si512(weights.as_ptr().add(i) as *const __m512i);
                // Clamp v to [0, QA]
                let c = _mm512_min_epi16(_mm512_max_epi16(v, zero), qa);
                // c * w
                let vw = _mm512_mullo_epi16(c, w);
                // c * w * c
                sum = _mm512_add_epi32(sum, _mm512_madd_epi16(vw, c));
                i += 32;
            }

            let mut lanes = [0i32; 16];
            _mm512_storeu_si512(lanes.as_mut_ptr() as *mut __m512i, sum);
            lanes.iter().sum()
        }
    } else {
        panic!("AVX512BW required")
    }
}

/// Gets the index of the input feature for a piece on `square`, from the
/// perspective whose own king is on `king_sq`.
#[inline(always)]
pub fn feature_index(
    perspective_white: bool,
    piece: usize,
    piece_is_white: bool,
    square: usize,
    king_sq: usize,
) -> usize {
    // Flip the rank (xor 56) on black
    let (square, king_sq) = if perspective_white {
        (square, king_sq)
    } else {
        (square ^ 56, king_sq ^ 56)
    };
    // King bucket, using the horizontally mirrored layout.
    let bucket = KING_BUCKETS[(king_sq / 8) * 4 + FILE_MIRROR[king_sq % 8]] as usize;
    // Mirror the board horizontally when the king is on the e-h half.
    let flip = if king_sq % 8 > 3 { 7 } else { 0 };
    let relative_color = usize::from(piece_is_white != perspective_white);
    bucket * FEATURES + ((relative_color * 384 + piece * 64 + square) ^ flip)
}

#[inline(always)]
pub fn add(
    accs: &mut [Accumulator; 2],
    net: &Network,
    white_king_sq: usize,
    black_king_sq: usize,
    piece: usize,
    piece_is_white: bool,
    square: usize,
) {
    accs[0].add_feature(
        feature_index(true, piece, piece_is_white, square, white_king_sq),
        net,
    );
    accs[1].add_feature(
        feature_index(false, piece, piece_is_white, square, black_king_sq),
        net,
    );
}

#[inline(always)]
pub fn sub(
    accs: &mut [Accumulator; 2],
    net: &Network,
    white_king_sq: usize,
    black_king_sq: usize,
    piece: usize,
    piece_is_white: bool,
    square: usize,
) {
    accs[0].remove_feature(
        feature_index(true, piece, piece_is_white, square, white_king_sq),
        net,
    );
    accs[1].remove_feature(
        feature_index(false, piece, piece_is_white, square, black_king_sq),
        net,
    );
}

/// Gets the index of the output bucket
#[inline]
pub fn output_bucket(board: &Board) -> usize {
    const DIVISOR: usize = 32usize.div_ceil(NUM_OUTPUT_BUCKETS);
    (board.all_pieces().count_ones() as usize - 2) / DIVISOR
}

#[inline]
pub fn evaluate(board: &Board) -> i16 {
    let net = &NETWORK;

    let stm_white = board.white_to_move();
    // Side-to-move perspective first, then the opponent's.
    let (us, them) = if stm_white {
        (&board.nnue[0], &board.nnue[1])
    } else {
        (&board.nnue[1], &board.nnue[0])
    };

    net.evaluate(us, them, output_bucket(board)) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lizard SCReLu must match naive impl
    #[test]
    fn lizard_screlu() {
        let board = Board::starting();
        let accs = NETWORK.build(&board);

        let bucket = output_bucket(&board);
        let weights =
            &NETWORK.output_weights[bucket * 2 * HIDDEN_SIZE..(bucket + 1) * 2 * HIDDEN_SIZE];

        for (acc, weights) in [
            (&accs[0], &weights[..HIDDEN_SIZE]),
            (&accs[1], &weights[HIDDEN_SIZE..]),
        ] {
            let mut expected = 0i32;
            for (&v, &w) in acc.vals.iter().zip(weights) {
                let c = i32::from(v.clamp(0, QA));
                expected += c * c * i32::from(w);
            }
            assert_eq!(screlu_dot(&acc.vals, weights), expected);
        }
    }
}
