use crate::move_generation::Board;
use std::sync::OnceLock;

pub const HIDDEN_SIZE: usize = 128;
/// Features per perspective: 2 colors * 6 piece types * 64 squares.
pub const FEATURES: usize = 768;

/// Quantization scale of the feature activations.
pub const QA: i32 = 255;
/// Quantization scale of the output layer's weights.
pub const QB: i32 = 64;
/// Scale to centipawns.
pub const SCALE: i32 = 200;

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
    // Input-major: feature f's weight row is
    // feature_weights[f*HIDDEN_SIZE .. f*HIDDEN_SIZE+HIDDEN_SIZE]
    pub feature_weights: Vec<i16>,
    pub feature_biases: [i16; HIDDEN_SIZE],
    pub out_weights: Vec<i16>,
    pub out_biases: i16,
}

static NETWORK: OnceLock<Network> = OnceLock::new();

static EMBEDDED_NET: &[u8] = include_bytes!("nnue/quantised.bin");

/// Initializes the network from the embedded blob.
pub fn load_embedded() {
    let net = Network::from_bullet(EMBEDDED_NET)
        .unwrap_or_else(|e| panic!("invalid embedded NNUE network: {e}"));
    let _ = NETWORK.set(net);
}

#[inline(always)]
pub fn network() -> &'static Network {
    #[cfg(test)]
    {
        NETWORK.get_or_init(|| {
            Network::from_bullet(EMBEDDED_NET).expect("embedded network should parse")
        })
    }
    #[cfg(not(test))]
    {
        NETWORK.get().unwrap()
    }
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
    pub fn from_bullet(bytes: &[u8]) -> Result<Network, String> {
        const FT_WEIGHTS: usize = FEATURES * HIDDEN_SIZE;
        const OUT_WEIGHTS: usize = 2 * HIDDEN_SIZE;
        const EXPECTED: usize = FT_WEIGHTS * 2 + HIDDEN_SIZE * 2 + OUT_WEIGHTS * 2 + 2;

        if bytes.len() < EXPECTED {
            return Err(format!(
                "quantised net is too small: {} bytes, expected at least {EXPECTED} for HIDDEN_SIZE = {HIDDEN_SIZE}",
                bytes.len()
            ));
        }

        let mut r = Reader { bytes, pos: 0 };
        let feature_weights = r.i16s(FT_WEIGHTS)?;
        let feature_biases: [i16; HIDDEN_SIZE] = r
            .i16s(HIDDEN_SIZE)?
            .try_into()
            .map_err(|_| "wrong feature-bias length".to_string())?;
        let out_weights = r.i16s(OUT_WEIGHTS)?;
        let out_bias = r.i16s(1)?[0];

        // bullet pads the file out to a multiple of 64 bytes.
        let padding = r.remaining();
        if padding >= 64 {
            return Err(format!(
                "unexpected {padding} trailing bytes in quantised net"
            ));
        }

        Ok(Network {
            feature_weights,
            feature_biases,
            out_weights,
            out_biases: out_bias,
        })
    }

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
fn screlu(value: i16) -> i32 {
    let v = i32::from(value).clamp(0, QA);
    v * v
}

/// Evaluate the board position from the accumulator.
pub fn evaluate(board: &Board) -> i16 {
    let net = network();

    let stm_white = board.white_to_move();
    // Side-to-move perspective first, then the opponent's.
    let (us, them) = if stm_white {
        (&board.nnue.white, &board.nnue.black)
    } else {
        (&board.nnue.black, &board.nnue.white)
    };

    let mut out = 0i64;
    for i in 0..HIDDEN_SIZE {
        out += i64::from(screlu(us[i])) * i64::from(net.out_weights[i]);
        out += i64::from(screlu(them[i])) * i64::from(net.out_weights[HIDDEN_SIZE + i]);
    }

    out /= i64::from(QA);
    out += i64::from(net.out_biases);
    out *= i64::from(SCALE);
    out /= i64::from(QA * QB);

    let stm_score = out as i16;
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
        let mut out_weights = vec![0i16; 2 * HIDDEN_SIZE];
        for w in out_weights.iter_mut() {
            *w = next(&mut state);
        }

        Network {
            feature_weights,
            feature_biases: [0; HIDDEN_SIZE],
            out_weights,
            out_biases: 0,
        }
    }
}

/// Reader for bullet's format.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self.pos.checked_add(len).ok_or("NNUE offset overflow")?;
        let slice = self.bytes.get(self.pos..end).ok_or("truncated NNUE file")?;
        self.pos = end;
        Ok(slice)
    }

    fn i16s(&mut self, count: usize) -> Result<Vec<i16>, String> {
        Ok(self
            .take(count * 2)?
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect())
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_network_parses() {
        Network::from_bullet(EMBEDDED_NET).expect("embedded network should parse");
    }

    #[test]
    fn from_bytes_rejects_truncated_networks() {
        // Too short to hold the layout at all.
        assert!(Network::from_bullet(b"not a network").is_err());
        // Long enough to start parsing, but missing the tail.
        assert!(Network::from_bullet(&vec![0u8; 1024]).is_err());
    }

    #[test]
    fn from_bytes_accepts_bullet_quantised_layout() {
        let net = Network::deterministic();

        // bullet `quantised.bin`: l0w, l0b, l1w, l1b (all i16), padded to 64.
        let mut bytes = Vec::new();
        for &w in &net.feature_weights {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        for &b in &net.feature_biases {
            bytes.extend_from_slice(&b.to_le_bytes());
        }
        for &w in &net.out_weights {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        bytes.extend_from_slice(&net.out_biases.to_le_bytes());
        while bytes.len() % 64 != 0 {
            bytes.push(0);
        }

        let parsed = Network::from_bullet(&bytes).expect("bullet-style net should parse");
        assert_eq!(parsed.feature_weights, net.feature_weights);
        assert_eq!(parsed.feature_biases, net.feature_biases);
        assert_eq!(parsed.out_weights, net.out_weights);
        assert_eq!(parsed.out_biases, net.out_biases);
    }
}
