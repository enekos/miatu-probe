# Budgets

CI (`budgets` job in `.github/workflows/ci.yml`) fails a change that makes a
probe cost more than this.

## Overhead

The same fixed amount of work with the probe off and on, alternating; the
check is the median of the paired slowdowns, so one noisy round does not
decide it.

| Probe | Command | Budget |
| --- | --- | --- |
| Rust, 99 Hz, 1 s windows into memory (symbolise + encode every second) | `cargo run --release --example overhead -- --pairs 7 --rounds 300 --budget 3` | 3% |
| Node, default configuration (99 Hz, 60 s windows, loop/GC/heap on) | `node scripts/overhead.mjs 7 --quick --budget=5` (in `node/`, after `pnpm build`) | 5% |

The budgets are well above what a quiet machine measures (Rust about 0.3%,
Node 1–2%) because shared CI runners vary by a few percent run to run; they
catch a regression that costs whole percents, not tenths.
`node scripts/overhead.mjs` without `--quick` prints every configuration,
including 1000 Hz.

## Memory with the server unreachable

A busy process profiled with 0.5 s windows while every upload fails. RSS is
read every second; the check is the growth from the end of the first tenth
of the run (queue full, symbol cache warm) to the peak after it.

| Probe | Command | Budget |
| --- | --- | --- |
| Rust | `cargo run --release --example soak -- --seconds 60 --mode refused\|silent --growth-mib 24` | 24 MiB |
| Node | `node scripts/soak.mjs --seconds=60 --mode=silent\|refused --growth-mib=16` | 16 MiB |

`refused`: nothing listens on the port. `silent`: a server accepts and never
answers, so every upload waits out its timeout.

What bounds the memory: the upload queue (Rust 16 batches / 4 MiB, Node 8 MiB),
the window's stack cap (Rust 50,000 distinct stacks) and the label name
table (4096 names). A leak in any of them grows linearly with time.

Measured on an M-series Mac under load average ~30: Rust (60 s) grew 0.6 MiB
(refused) and 5.9 MiB (silent) to a 12-13 MiB peak; Linux arm64 0.0 and
0.4 MiB. Node (300 s) grew 3.0 MiB (refused) and 4.6 MiB (silent) to an
80-83 MiB peak, flattening.

The soak found one leak, fixed with it: zlib returns its output as a view
into a 64 KiB chunk, so every queued Node batch (a GC profile is a few
hundred bytes) held 64 KiB the queue's byte limit did not count. Five minutes
with the server down grew 26-36 MiB, linearly; the probe now copies the
bytes out. The Rust probe drops a compressed body's spare capacity for the
same reason.

The long soak, by hand before a release: an hour, where a leak of a few
kilobytes a window shows:

```sh
cargo run --release --example soak -- --seconds 3600 --mode silent --growth-mib 24
node scripts/soak.mjs --seconds=3600 --mode=silent --growth-mib=16
```
