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
| `repository` | no | repository URL (`vcs.repository.url.full`) |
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
  and the return address minus one for every other frame. Mappings carry no
  `build_id` yet, so the server cannot symbolise them later.
- Sample labels (string): `thread`, `trace_id`, `span_id`, `operation`. All
  optional. No other label is stored.
- At most 16 MiB after gunzip, at most 512 frames per stack.
- A window with no samples is not sent.

Answers:

| Status | Body | The probe |
| --- | --- | --- |
| 200 | `{"samples": n, "stacks": n, "frames": n}` | goes on |
| 400 | `{"error": "…"}`: not a profile, or a required parameter is missing | drops the batch, logs once |
| 401 / 403 | wrong or missing key | drops, logs once, keeps trying each window |
| 413 | too large | drops |
| 408 / 429 / 5xx, or no answer | maybe `Retry-After: seconds` | keeps the batch if memory allows, retries with backoff, drops oldest first |
| 3xx | | drops: a redirect is never followed, so the key goes nowhere else |

A batch sent twice is stored once: the server keeps a digest of each body.

## Probe configuration

Environment first, code overrides it.

| Variable | Default | |
| --- | --- | --- |
| `MIATU_URL` | none: the probe stays off | server origin |
| `MIATU_KEY` | none: the probe stays off | an ingest key of the project (`mik_…`) |
| `MIATU_PROJECT` | `default` | project name |
| `MIATU_SERVICE` | binary or package name | |
| `MIATU_VERSION`, `MIATU_ENV`, `MIATU_REVISION`, `MIATU_REPOSITORY` | unset | identity, as above |
| `MIATU_PROFILE_HZ` | `99` | CPU sampling rate, 1 to 1000 |
| `MIATU_PROFILE_PERIOD` | `60` | seconds per uploaded window, fractions allowed |
| `MIATU_PROBE` | `on` | `off` disables everything |

## What a probe must never do

- Block, slow or crash the application: bounded buffers, uploads off the
  application's hot path, every failure swallowed and counted.
- Take over what the application already uses. The Rust probe stays off when
  `SIGPROF` has a handler or the profiling timer is armed, and under an
  emulator it cannot sample safely in (Rosetta).
- Send request data: no arguments, no bodies, no SQL text, no headers.
- Start when `MIATU_URL` or `MIATU_KEY` is missing.
