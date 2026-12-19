# miatu-probe

Runtime probes for miatu: continuous profiling that knows which function,
file and commit it is looking at.

- `crates/miatu-probe`: Rust
- `node/`: Node.js (`@miatu/probe`)
- `docs/wire.md`: what they send

## First flame graph in five minutes

1. **A key.** On the dashboard, open the project's Profiles page and make an
   ingest key, or:

   ```sh
   curl -X POST -H "Authorization: Bearer $MIATU_DASH_TOKEN" \
     -H 'Content-Type: application/json' -d '{"name": "laptop"}' \
     https://miatu.example/api/projects/acme/keys      # → {"key": "mik_…"}
   ```

2. **The environment.** Two variables turn a probe on:

   ```sh
   export MIATU_URL=https://miatu.example
   export MIATU_KEY=mik_…
   ```

   The rest has defaults. The project is the repository's name and the
   revision the commit being run, both read from CI variables (`GITHUB_SHA`
   and `GITHUB_REPOSITORY`, `CI_COMMIT_SHA` and `CI_PROJECT_URL`,
   `CIRCLE_SHA1`, `BUILDKITE_COMMIT`, `VERCEL_GIT_COMMIT_SHA`,
   `RENDER_GIT_COMMIT`, `SOURCE_VERSION`, …) or, failing that, from the
   `.git` at or above the working directory (read as files; git is never
   run). The service is the binary or package name. `MIATU_PROJECT`,
   `MIATU_REVISION`, `MIATU_SERVICE` and `MIATU_ENV` override them.

3. **Run something.** Rust, from this repository:

   ```sh
   MIATU_PROFILE_PERIOD=10 cargo run --release --example burn -- --seconds 30
   ```

   In your own binary, with frame pointers and debug info (below):

   ```rust
   let _probe = miatu_probe::start(miatu_probe::Config::from_env())?;
   ```

   Node:

   ```sh
   node --import @miatu/probe/register app.js
   ```

4. **Check it started.** The probe says so on stderr, once each:

   ```
   miatu-probe: profiling service=burn project=miatu-probe env=production revision=553af87ad187 to https://miatu.example: cpu at 99 Hz, 10 s windows
   miatu-probe: first profile delivered (1950 samples so far, 0 dropped)
   ```

   A probe that cannot start says why: `not started: MIATU_KEY is not set`,
   `not started: SIGPROF already has a handler`, … A probe with neither
   `MIATU_URL` nor `MIATU_KEY` stays quiet: linked in, not configured. In
   code, `Probe::disabled_reason()` and `Probe::stats()` (Rust) or
   `handle.stats()` (Node) say the same.

5. **Look.** The project's Profiles page shows the flame graph when the first
   window arrives (`MIATU_PROFILE_PERIOD`, 60 s by default). Reindex the code
   (`POST /api/projects/<p>/code/index`) if frames show as unmatched.

## Rust

```toml
[dependencies]
miatu-probe = { git = "https://github.com/enekos/miatu-probe" }
```

Build with frame pointers and debug info, not stripped:

```toml
# .cargo/config.toml
[build]
rustflags = ["-C", "force-frame-pointers=yes"]

# Cargo.toml
[profile.release]
debug = "limited"
```

Linux and macOS, x86_64 and aarch64. About 0.3% overhead at 99 Hz.

- **Request labels**: `let _op = miatu_probe::operation("GET /jobs");`, or,
  with the `tracing` feature, `miatu_probe::OperationLayer`, which labels
  samples with the outermost span's `operation` field or name.
- **Wall clock** (Linux): `MIATU_PROFILE_CLOCK=wall` samples every thread on
  a `CLOCK_MONOTONIC` timer, so time spent waiting shows beside time spent
  running. macOS has no per-thread timer signal: there the probe stays off
  and says so. Tokio long-poll detection is not built yet.
- **Build ids**: each mapping carries its image's GNU build id (Linux) or
  `LC_UUID` (macOS).

## Node.js

```sh
node --import @miatu/probe/register app.js
```

or `probe.start()` from `@miatu/probe`. Node 20 or later, no native code, no
dependencies. Source maps are applied in the process.

- **Request labels**: `withOperation('GET /jobs', () => handle(req))`; the
  label follows the callbacks and promises the handler starts.
- **More than CPU**: event-loop delay (`loop_delay_time`, blamed on the
  stacks that blocked the loop), GC time (`gc_time`) and live heap by
  allocating stack (`inuse_space`), one profile each per window.
  `MIATU_PROFILE_SIGNALS=none` for CPU only.
- **Debug ids**: a bundled script's `//# debugId=` comment, or its source
  map's `debugId`, rides along in the mapping.

## Configuration

`MIATU_URL` and `MIATU_KEY` turn a probe on; everything else is in
[docs/wire.md](docs/wire.md).

## Budgets

CI fails a change that makes a probe cost more CPU, or hold more memory while
the server is unreachable, than [docs/budgets.md](docs/budgets.md) allows.

## State

Neither package is published: the crate and npm names wait on the owner.
`cargo publish --dry-run -p miatu-probe` and `npm pack --dry-run` in `node/`
pass. Not yet run: `https` uploads from the Rust probe on real traffic,
bundled Node applications in production.
