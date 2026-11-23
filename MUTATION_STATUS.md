# Mutation testing status — DEFERRED (resource exhaustion)

## Summary

Mutation testing for `zephyra-video` is **DEFERRED**, not completed. No mutation
score is reported because the full mutant set was never executed to completion.
No score has been fabricated or estimated.

## What was prepared and verified

- Toolchain: `cargo-mutants` 27.1.0.
- Mutant discovery succeeded repeatedly: **1816 mutants generated** for
  package `zephyra-video` (`cargo mutants -t 60 -j 2 -o mutants-out` prints
  `Found 1816 mutants to test`; the generated list is in
  `mutants-out/mutants.out/mutants.json`, 3,091,366 bytes).
- Mutants are distributed over the pure-logic modules, e.g.
  `src/h264/parser.rs` (404), `src/dxva2/dpb.rs` (239),
  `src/dxva2/pic_params.rs` (165), `src/h264/nal.rs` (112),
  `src/h264/bit_reader.rs` (104), `src/frame.rs` (99), `src/config.rs` (97),
  `src/h264/converter.rs` (69), plus the feature-gated FFI wrappers
  (`dxva2/decoder.rs` 101, `uavs3d/imp.rs` 39, `dynamic_loader.rs` 23,
  `h264/decoder.rs` 25) that require `--all-features` to be viable.
- 44 new exact-value tests were added for pure logic and wired into the
  library test binary (see `src/lib.rs` and `tests/unit/mutation_killers*.rs`).
- `cargo test --all-features` was previously observed passing in this checkout
  (see `allfeat.log`: 226 unit + 5 + 12 + 21 integration tests) and a fresh
  all-features verification was launched with isolated target and
  `RUSTFLAGS='-C debuginfo=0'`.

## Mutation attempts and exact reason for deferral

1. First baseline attempt failed because the two new test files were still
   being written (`DecoderStatus` has no `unwrap()`; fixed afterwards).
2. Subsequent runs were blocked by a shared Cargo package-cache lock: dozens
   of concurrent `cargo` processes from other workspaces held
   `~/.cargo/.package-cache` / `.global-cache` for many minutes. Isolated
   `CARGO_HOME` copies were created under `E:\zv-mut-work\cargo-home`; an
   initial copy was incomplete (508/948 index files, 15/38 `windows` crates)
   and produced 150 spuriously "unviable" mutants in a complete shard
   (shard 1/12: 152 tested — 1 caught, 1 missed, 150 unviable). The copy was
   repaired with `robocopy` (948/948 index files, 38/38 windows crates).
3. With the repaired home, viable mutants were built but the machine was
   saturated: 33–61 concurrent `cargo.exe` processes and up to 25 `rustc.exe`
   processes from other agents. Per-mutant `cargo test` builds took 40–180 s
   (with `Blocking waiting for file lock on build directory` in several logs),
   i.e. an estimated multi-day wall time for 1816 mutants at `-j 2`.
4. Scratch-tree copies failed outright with
   `磁盘空间不足 (os error 112)` (C: had 3.3 GB free) and
   `系统资源不足，无法完成请求的服务 (os error 1450)`. Moving `TEMP`/`TMP`,
   `CARGO_HOME` and target to E: (429 GB free) did not remove the contention.
5. `--in-place` was tried to avoid tree copies; it is incompatible with
   `-j`, left `src/dynamic_loader.rs` mutated when interrupted, and the file
   was restored from git (`git checkout -- src/dynamic_loader.rs`) with the
   test suite re-verified afterwards. It was not used further.
6. Final throttle directive: machine at ~1.3 GB free RAM; all mutation loops
   stopped. Only 1–4 mutant outcomes were recorded in the best full-run
   attempts — far short of the 1816 required for a score.

No mutants were disabled, excluded, or ignored via configuration. No
`-o ... --shard` run other than the single diagnostic shard 1/12 was
counted, and that shard is **not** treated as coverage of the whole set.

## Exact re-run command (when the machine is free)

Run from `E:\zephyra-workspace\zephyra-video` with no other cargo work active:

```powershell
$env:CARGO_HOME='E:\zv-mut-work\cargo-home'   # repaired: robocopy registry index+cache, src/bin as junctions
$env:CARGO_TARGET_DIR='E:\zv-mut-work\target'
$env:CARGO_BUILD_JOBS='1'
$env:CARGO_INCREMENTAL='0'
$env:CARGO_NET_OFFLINE='true'
cargo mutants -t 60 -j 2 --jobserver false -o mutants-out
```

Do not set `CARGO_TARGET_DIR` to a single directory shared by both `-j` jobs
(it serialises them on the build-directory lock). Use a fresh `-o` directory
for each clean run; `cargo mutants` resumes from `mutants.out/outcomes.json`.
For sharded execution run all shards `1/12 .. 12/12` into separate output
directories and aggregate `outcomes.json` before reporting a score.

## Hardware / GPU paths

`src/dxva2/decoder.rs` requires Windows + the `dxva2` feature and an actual
D3D11 device; `src/h264/decoder.rs`, `src/uavs3d/imp.rs`, `src/av1/mod.rs`,
`src/vp8/mod.rs`, `src/vp9/mod.rs`, `src/hevc/mod.rs`, `src/evc/mod.rs`,
`src/vvc/mod.rs`, `src/theora/mod.rs`, `src/mjpeg/mod.rs` and the audio FFI
wrappers call vendored C decoders. Their control-flow (init validation,
garbage-input error mapping) is covered by the existing feature-gated tests;
actual hardware decode and pixel output cannot be asserted without a GPU and
have been deliberately left to the integration/playback tests.
