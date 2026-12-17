# miatu-probe

Runtime probes for [miatu](https://github.com/enekos/miatu-engine): continuous
profiling that knows which function, file and commit it is looking at.

- `crates/miatu-probe`: Rust
- `node/`: Node.js (`@miatu/probe`)
- `docs/wire.md`: what they send

## Rust

```rust
let _probe = miatu_probe::start(miatu_probe::Config::from_env())?;
```

Build with frame pointers (`RUSTFLAGS="-C force-frame-pointers=yes"`) and
`debug = "line-tables-only"`, not stripped. Linux and macOS, x86_64 and
aarch64. About 0.3% overhead at 99 Hz.

## Node.js

```sh
node --import @miatu/probe/register app.js
```

or `probe.start()` from `@miatu/probe`. Node 20 or later, no native code, no
dependencies. Source maps are applied in the process.

## Configuration

`MIATU_URL` and `MIATU_KEY` turn a probe on; without them it does nothing.
The rest is in [docs/wire.md](docs/wire.md).

## State

Neither package is published. Not yet run: Linux x86_64 on real hardware,
`https` uploads from the Rust probe, bundled Node applications.
