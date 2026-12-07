# HydraChess
A decent chess engine written in Rust.

# Why?
Cause I thought it would be fun.

# How?

## Search
The core algorithm is an iteratively deepened alpha-beta pruned negamax, the same as other strong engines
like Stockfish and Reckless.

In addition, the following techniques are used to make the search stronger: 
- Transposition table
  - Aging
  - Cached static eval
- Quiescence search
- Move ordering
  - History heuristics
      - Butterfly history
      - Continuation history
      - Capture history
      - Countermove history
  - TT ordering
  - Killer move heuristic
- Pruning
  - Aspiration windows
  - Principal variation search
  - Mate distance pruning
  - Singular move pruning
  - Razoring
  - Futility pruning
  - Reverse futility pruning
  - Null move pruning
  - ProbCut
  - Late move pruning
- Extensions and reductions
  - Singular extensions
  - Single reply extension
  - Internal iterative reduction
  - Late move reduction

## Evaluation
This engine uses a NNUE-based evaluation, trained on Leela Chess Zero games downloaded
from the [Stockfish HuggingFace dataset](https://huggingface.co/datasets/official-stockfish/master-binpacks/tree/main).

The model was trained using [bullet](https://github.com/jw1912/bullet) on the UMass Amherst Unity Cluster, primarily 
on the cluster's A100 GPUs.

## How to run
This engine requires a semi-modern x86_64 CPU to run.

More specifically, the required CPU features are:
- BMI2
- AVX-512

I don't think the code will even correctly compile without those.

# License
The core code in the `src` directory is MIT-licensed. You can use it however you want, just credit me if you wanna 
directly copy something or use it in your own projects.

The utility scripts in the `scripts` directory is Unlicensed, that shit is AI slop I am *not* willing to claim 
ownership over.