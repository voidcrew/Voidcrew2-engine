# RustDream

RustDream is an experimental BYOND-compatible server runtime written in Rust. It loads
compiled DM worlds (`.dmb`) and their `.rsc` resources, executes DM bytecode, and speaks
the network protocol used by stock DreamSeeker clients. The goal is faithful
DreamDaemon behavior, with the native engine as the reference.

The current runtime is on [`main`](https://github.com/RandomDudeFromTheRim/RustDream/tree/main).
Compatibility and long-round reliability are still works in progress.

## Current capabilities

- DM objects, type paths, lists and associative lists, initializers, proc dispatch,
  runtime-error containment, and sleeping/spawned proc continuations.
- Map loading, spatial indexing and queries, dynamic areas and turf updates.
- Icons and DMI resources, appearances, overlays, filters and animation publication.
- Regexes, matrices, savefiles, JSON, SQLite and native-extension integration.
- DreamSeeker connections, map/HUD updates, input, verbs and argument pickers,
  sound and browser/UI delivery.
- Headless boot/round drivers, differential probes, live-client regressions,
  profiling and memory diagnostics.

These are implemented areas, not a claim that every engine behavior is covered.
[Runtime status](docs/RUNTIME-STATUS.md), [parity gaps](docs/PARITY-GAPS.md) and
[network coverage](docs/NETWORK-TODO.md) record the limits.

## Recent work

The latest branch includes read-only DMB/RSC mappings and reuse of the boot DMB
mapping during server setup. It also includes mapped-instance initializer work,
explicit list-deletion handling and additional re-sleep regression coverage.

Memory work reclaims private icon-mutation results, bounds retained resource
decodes with a byte-budgeted LRU, reuses decoded bases still owned by live values,
and clears filter metadata when its IDs die. Animation pruning reuses its buffer,
and memory reports now distinguish live payloads, reserved tables and reclamation
settings. The default decoded-cache budget is 64 MiB (`RUSTYOND_ICON_CACHE_MIB`).
See [performance and memory notes](docs/PERFORMANCE.md).

Root-aware lifetime reclamation and hours-long memory stability remain open work.
Large-world zero-count reclamation is still opt-in (`RUSTYOND_REFCOUNT_COLLAPSE`)
while native-root coverage is under review.

## Recorded validation

Release validation on 2026-12-01 through `ef3856b` includes JSON comment flags,
335 unit passes, 2,511 differential passes and 476 OpenDream passes. Earlier
validation at `bf5ec24` covered the
archive-mapping and list-deletion changes. The boot validator was corrected afterward
in `8e07141`; runtime code was unchanged. Validation found an existing live animation
mismatch and full-station errors. The follow-up below fixes animation timing and
identifies the missing native dependency. These changes have been promoted to `main`.

Follow-up at `2e2c884`: all seven live animation checks now match DreamDaemon.
Installing TG's declared rust-g 7.0.0 x64 library reduced the station's runtime
headers from 260 to 3. Two expose the still-unimplemented `world.Profile()` API;
the third is an expected shell rejection in safe mode (the native comparison used
trusted mode). Full initialization still completes. These remaining limitations
are recorded in [runtime status](docs/RUNTIME-STATUS.md).

| Check | Last recorded result | Coverage / limits |
|---|---|---|
| Release build and full unit suite | Build passed; 335 tests passed; 4 benchmarks ignored | Includes all socket/server tests; none filtered out |
| Differential suite, through `ef3856b` | 2,511 passed; 0 failed; 62 N/A | 2,573 total; cached native oracles, fresh JSON-comment cases |
| OpenDream corpus | 476 passed; no compared mismatches | Cached native oracles; 1 oracle exclusion, 47 compile skips, 169 flag skips |
| Hidden-client layers and area transfer | Six 160,000-pixel scenes matched | Includes nested-filter and area-binding wire checks |
| Hidden-client input timing | Four complete command timelines | Instrumentation smoke check, not a gameplay-speed measurement |
| Hidden-client animation sequences, follow-up at `2e2c884` | RustDream 7/7; DreamDaemon 7/7 | Between-tick image-animation timing mismatch fixed |
| Full-station build and boot | Compile: 0 errors/warnings; initialization-complete marker at about 163 s | 260 DM runtime headers; sampled peak RSS 3,183 MiB, private bytes 3,492 MiB; not an error-free or controlled performance result |
| Boot-validator regression tests | 6 passed | Selected completion milestone, process failure and DM error counting |

N/A and skipped rows are not successful behavior checks. Native comparisons,
unit tests and live-client checks cover different parts of the runtime.
The station run used an explicit 4 GiB RSS guard and 600-second deadline. It was
stopped at the completion marker; no validation server was left running. See
[runtime status](docs/RUNTIME-STATUS.md) for the exact command and remaining work.

## Build

Use a Rust toolchain and the native build tools required by its target.
The development and oracle tooling is primarily Windows-oriented.

```powershell
git clone https://github.com/RandomDudeFromTheRim/RustDream.git
cd RustDream
.\tools\cargo.ps1 build --release
```

The executable is `target\release\byond-dmb.exe`. Use release builds for gameplay
and performance measurements. From a shell without the Windows PowerShell stderr
quirk, `cargo build --release` works directly.

## Run a compiled world

The managed launcher uses the world's directory for its working files and keeps
a pidfile and logs:

```powershell
python tools/scripts/serve.py start --engine ours --dmb C:\games\example\world.dmb --port 25567 --build release --max-sec 0
python tools/scripts/serve.py stop --port 25567
```

Connect DreamSeeker to `byond://127.0.0.1:25567`. `--max-sec 0` leaves the server
running until stopped; the launcher otherwise has a watchdog. Native libraries
must match the runtime's architecture.

## Test

```powershell
.\tools\cargo.ps1 test --release
powershell -NoProfile -ExecutionPolicy Bypass -File tests\probes_diff\run_diff.ps1 -Build release
python tests/opendream/run_od.py -j 8
```

The differential harness uses BYOND 516.1667 at
`C:\Program Files (x86)\BYOND\bin`, or the directory set in `BYOND_BIN`.
The byondapi oracle library also needs the `i686-pc-windows-msvc` Rust target
because native DreamDaemon is 32-bit on Windows.

For checks that do not start server tests or generate DreamDaemon oracles:

```powershell
.\tools\cargo.ps1 test --release -- --test-threads=1 --skip net::server
powershell -NoProfile -ExecutionPolicy Bypass -File tests\probes_diff\run_diff.ps1 -OfflineOracle -Build release -Quiet
```

`-OfflineOracle` fails on missing or stale native caches. `-ReuseOracle` reuses
valid caches but starts DreamDaemon when they need refreshing. Generated outputs,
wire captures and oracle files stay out of git.

## Project map

| Path | Purpose |
|---|---|
| `src/format/` | DMB/RSC parsing and archive mappings |
| `src/runtime/` | VM, values, objects, lists, scheduling and intrinsics |
| `src/net/` | DreamSeeker protocol and client-state publication |
| `tests/probes_diff/` | Native DreamDaemon differential regressions |
| `tests/opendream/` | Additional language/runtime corpus |
| `tests/live/` | Stock-client regression tooling |
| `tools/scripts/` | Build, server, boot-watching, analysis and profiling tools |
| `docs/` | [Current status](docs/RUNTIME-STATUS.md), [debugging](docs/DEBUGGING.md), [testing](docs/TESTING.md), [profiler](docs/PROFILER.md), and [reference materials](docs/MATERIALS.md) |

## Behavior and provenance

Engine source analysis establishes behavior; DM documentation and native probes
support and test it. OpenDream is an additional implementation and test corpus,
while DreamDaemon remains the oracle. See [faithfulness rules](docs/FAITHFULNESS.md).

The project grew out of `runtime-modular/` in the earlier `byond500` tree; the
network implementation joined the split repository in November 2026.
Native binaries and reverse-engineering material remain in the separate local
`byond-re` workspace.
