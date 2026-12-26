# Wire contract

What a probe sends and what the server answers. Both probes and the server
are tested against this page.

## Profiles

```
POST {MIATU_URL}/api/projects/{project}/profiles?service=…&runtime=…[&version=…&env=…&revision=…&repository=…&probe=…]
Authorization: Bearer {MIATU_KEY}
Content-Type: application/octet-stream
Body: a pprof `Profile` message (profile.proto), gzip-compressed
```

Query parameters, URL-encoded:

| Name | Required | Meaning |
| --- | --- | --- |
| `service` | yes | `service.name`, 1–100 chars |
| `runtime` | yes | `rust` or `node` |
| `version` | no | `service.version` |
| `env` | no | `deployment.environment.name`, default `production` |
| `revision` | no | git commit sha of the build (`vcs.ref.head.revision`) |
| `repository` | no | repository URL (`vcs.repository.url.full`), without any user, password or token |
| `probe` | no | probe name and version, e.g. `miatu-probe-rust/0.1.0` |

The pprof message:

- `sample_type`: the **last** entry is the value the server stores and its
  `type` names the profile: `cpu` (unit `nanoseconds`), `wall`
  (`nanoseconds`), `inuse_space` (`bytes`), `alloc_space` (`bytes`). A CPU
  profile is `[("samples","count"), ("cpu","nanoseconds")]`.
- `time_nanos` (start of the window, Unix), `duration_nanos`, `period_type`
  and `period` are set. A sample's value is already in the unit: the server
  never multiplies by `period` or by a rate. A probe whose timer delivers
  fewer ticks than asked (`ITIMER_PROF` on macOS) measures the period of each
  window (CPU time used divided by ticks) instead of assuming `1/hz`.
- Kinds beyond CPU (Node), one profile per kind per window, each with
  `[("samples","count"), (kind, unit)]`:
  - `loop_delay_time` (`nanoseconds`): how late the event loop ran a 10 ms
    timer (`monitorEventLoopDelay`), the resolution itself left out, spread
    over the stacks of the window's busy stretches of 20 ms or more in
    proportion to their CPU time. Delay with no such stretch is one
    `(event loop delay)` frame.
  - `gc_time` (`nanoseconds`): time in garbage collection
    (`PerformanceObserver('gc')`), stacks `(garbage collector)` >
    `(minor)` / `(major)` / `(incremental)` / `(weak callbacks)`.
  - `inuse_space` (`bytes`): live memory from V8's sampling heap profiler
    (512 KiB interval), by allocating stack, as of the end of the window. A
    level, not a flow: the server adds windows, so read shares, not totals.

  `MIATU_PROFILE_SIGNALS` (`loop,gc,heap`, default all; `none`) chooses them.
- What `cpu` means per runtime: `rust` is CPU time of all threads; `node` is
  the time the main thread was not idle, which includes time blocked in a
  synchronous call.
- `sample.location_id` is leaf first (pprof convention).
- Every `Location` has at least one `Line` with a `Function` that has `name`
  and, when known, `filename` and the line number. An inlined chain is several
  `Line`s, innermost first. Function names are demangled and human readable
  (`crate::module::Type::method`, `Class.method`).
- `filename` is the source path as the build knows it, absolute or relative;
  for TypeScript the original `.ts` path when a source map is at hand, else
  the built `.js` path. The server matches it to an indexed file by its
  longest run of trailing path segments, after removing `.` and `..`.
- A frame of the runtime itself has a name in parentheses and no `filename`:
  `(garbage collector)`, `(program)`.
- An address that could not be symbolised is a `Location` with `address` and
  a `mapping_id`, no `Line`. `address` is the program counter for the leaf
  and the return address minus one for every other frame.
- Every `Location` of a Rust profile, and every one of a Node frame in a
  script, has a `mapping_id`. A `Mapping` carries `filename` (field 5: the
  image path for Rust, the generated script's path for Node) and `build_id`
  (field 7, string index), lowercase hex without separators where the
  runtime has one:
  - Rust on Linux: the GNU build-id note of each loaded ELF object
    (`dl_iterate_phdr`, `PT_NOTE`, `NT_GNU_BUILD_ID`). Most toolchains link
    with `--build-id`; if a binary has none, add
    `-C link-arg=-Wl,--build-id`.
  - Rust on macOS: each image's `LC_UUID`, 32 hex digits. dyld's image list
    also gives the mapping's address range, which `/proc/self/maps` gives on
    Linux.
  - Node: the script's debug id, from a `//# debugId=…` comment at its end
    or the `debugId` field of its source map; empty when neither is there.
  Rust addresses outside every image (vdso, JIT code) use a catch-all
  mapping named after the executable, without a build id.
- Sample labels (string): `thread`, `trace_id`, `span_id`, `operation`. All
  optional. No other label is stored. `operation` names the request or job
  the sample ran under (see "Request labels" below); the server filters every
  view by it.
- At most 16 MiB after gunzip, at most 512 frames per stack.
- A window with no samples is not sent.

Answers:

| Status | Body | The probe |
| --- | --- | --- |
| 200 | `{"samples": n, "stacks": n, "frames": n}` | goes on |
| 400 | `{"error": "…"}`: not a profile, or a required parameter is missing | drops the batch, logs once |
| 401 / 403 | wrong or missing key | drops, logs once, keeps trying each window |
| 413 | too large | drops |
| 408 / 429 / 5xx, or no answer | maybe `Retry-After: seconds` | keeps the batch if memory allows, retries after `Retry-After` when it is above 0, else with backoff; drops oldest first |
| 3xx | | drops: a redirect is never followed, so the key goes nowhere else |

A batch sent twice is stored once: the server keeps a digest of each body.

## Request labels

A sample's `operation` label is the outermost operation the sampled thread was
in. Names are free text up to 200 characters; a process keeps at most 4,096
distinct names and labels the rest `(other)`. Use route templates
(`GET /jobs/:id`), never raw paths or anything carrying request data.

- **Rust**: `miatu_probe::operation("GET /jobs")` returns a guard that labels
  the calling thread until it is dropped. With the `tracing` feature,
  `miatu_probe::OperationLayer` does it for spans: the outermost entered span
  labels the thread, by its `operation` or `otel.name` field, else its name
  (`OperationLayer::new().fields_only()` skips spans without the field). A
  span follows its future across threads, so the label does too. The signal
  handler reads the label with atomic loads from a fixed table keyed by
  `pthread_self()`; it never touches a thread-local. At most 1,024 threads
  can hold a label at once; a thread that finds no slot is unlabelled.
- **Node**: `withOperation(name, fn)` runs `fn` in an `AsyncLocalStorage`
  context. An `async_hooks` hook, installed on the first call, notes on a
  timeline every time the main thread starts or ends a callback of another
  operation; each sample takes the operation in force at its timestamp (V8
  and `process.hrtime` share one clock). Best effort: work a labelled
  callback schedules inherits its label; code between callbacks, and timers
  set outside any operation, are unlabelled. The hook costs a few hundred
  nanoseconds per callback once installed. In the tests, 600 ms of labelled
  work in a 1 s window is reported as 60% ± 12 points.

## Probe configuration

Environment first, code overrides it.

| Variable | Default | |
| --- | --- | --- |
| `MIATU_URL` | none: the probe stays off | server origin |
| `MIATU_KEY` | none: the probe stays off | an ingest key of the project (`mik_…`) |
| `MIATU_PROJECT` | the repository's name (from `MIATU_REPOSITORY`, CI variables or `.git`), else `default` | project name |
| `MIATU_SERVICE` | binary or package name | |
| `MIATU_REVISION` | a CI commit variable (`GITHUB_SHA`, `CI_COMMIT_SHA`, `CIRCLE_SHA1`, `BUILDKITE_COMMIT`, `VERCEL_GIT_COMMIT_SHA`, `RENDER_GIT_COMMIT`, `RAILWAY_GIT_COMMIT_SHA`, `SOURCE_VERSION`, `GIT_COMMIT`, `COMMIT_SHA`), else `HEAD` of the `.git` at or above the working directory | identity, as above |
| `MIATU_REPOSITORY` | `GITHUB_SERVER_URL/GITHUB_REPOSITORY`, `CI_PROJECT_URL`, `CIRCLE_REPOSITORY_URL`, `BUILDKITE_REPO`, else the `origin` remote unless it carries credentials | |
| `MIATU_VERSION`, `MIATU_ENV` | unset (`env`: `production`) | identity, as above |
| `MIATU_PROFILE_HZ` | `99` | CPU sampling rate, 1 to 1000 |
| `MIATU_PROFILE_PERIOD` | `60` | seconds per uploaded window, fractions allowed |
| `MIATU_PROFILE_CLOCK` | `cpu` | Rust: `wall` samples every thread on wall time (Linux only); profiles are of kind `wall` |
| `MIATU_PROFILE_SIGNALS` | `loop,gc,heap` | Node: profiles sent beside CPU; `none` for CPU only |
| `MIATU_PROBE` | `on` | `off` disables everything |

## What a probe says

On stderr, once each: a line when it starts (service, project, environment,
revision, server, rate, window), `first profile delivered` after the first
accepted upload, and a line naming the reason when it cannot start. A probe
with neither `MIATU_URL` nor `MIATU_KEY` says nothing.

## What a probe must never do

- Block, slow or crash the application: bounded buffers, uploads off the
  application's hot path, every failure swallowed and counted.
- Take over what the application already uses. The Rust probe stays off when
  `SIGPROF` has a handler or the profiling timer is armed, and under an
  emulator it cannot sample safely in (Rosetta).
- Send request data: no arguments, no bodies, no SQL text, no headers.
- Start when `MIATU_URL` or `MIATU_KEY` is missing.
