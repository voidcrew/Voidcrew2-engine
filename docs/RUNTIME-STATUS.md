# Runtime status (START HERE)

## JSON comment flags and oracle error attribution, 2026-12-01

`ef3856b` implements comment handling for both JSON decoder opcodes: omitted flags
use 2, explicit zero disables comments, and `JSON_STRICT` does not implicitly enable
comments. Line/block markers inside quoted strings remain text; comments separate
tokens rather than joining them. Unconsumed top-level data returns null. Native
rules were reviewed at `0x10135cd0`, `0x10152841`, `0x10177150` and `0x10158d10`
in the separate source workspace, then checked against fresh DD oracles.

The new `jsoncomments` fixture has 10 matching values and 5 matching runtime-error
cases. Native unterminated-block scanning can read beyond the input terminator;
its error suffix is not stable input-derived data. The fixture checks the caught
error class prefix and requires both engines to error for unhandled cases. The
runtime reports the malformed comment safely rather than copying the invalid read.
Permissive keys/strings, extended numbers and the native recursion bound remain
open; this is not a claim that the whole JSON gap is closed.

`e63e8e1` fixes a harness error exposed by the fixture: multiline native exception
messages were not attributed to their procs. The helper now preserves and escapes
them for TSV output; a server-free regression checks attribution and LF/CRLF.
The apparent strict-mode null result was a missed native error, not VM behavior.

Release validation: build PASS; unit tests 335 PASS, 4 ignored; full cached-native
differential checks=2573 PASS=2511 FAIL=0 N-A=62 OTHER=0. OpenDream remains PASS=476,
NA_ORACLE=1 SKIP_COMPILE=47 SKIP_FLAG=169. The focused JSON probe used fresh native
oracles. No existing expectations were relaxed. No production server was started.

## Animation timing fixed; station errors reduced, 2026-12-01

`2e2c884` publishes image animations after between-tick commands, before the saved
world clock advances. Atom animations remain queued for the normal map pass.
Commands without dirty image animations skip the new publication work. Native
behavior was reviewed at `0x10218870`, `0x101dffe0` and `0x10228da0` in the separate
source workspace. No native implementation was copied. The final release passes
all seven animation-sequence checks against DD's seven; the former outside-tick
image-delay mismatch is resolved. Release unit tests: 335 PASS, 4 ignored. Cached
differential: checks=2558 PASS=2501 FAIL=0 N-A=57 OTHER=0. Expectations unchanged.

The earlier 260 station errors were dominated by missing native functionality:
the TG checkout had only the 32-bit rust-g DLL. Its hash matches the declared
7.0.0 release. Installing the matching official 64-bit DLL in the game directory
(outside this runtime repository) removed the JSON, greyscale, sound, cave-generation
and asset cascades. No fallback values or game logic were patched.

Both engines ran the same separately compiled full-station fixture. DD reached
initialization completion after about 108 s of launcher observation (game-reported
86.1062 s), with no runtime errors logged. The final RustDream release reached the
completion marker after about 165 s (game-reported 157.3 s), sampled RSS peak
3,156 MiB and private bytes 3,457 MiB. The Rust run retained the explicit 4 GiB /
600-second guards. Concurrent validation and native-generated caches make these
observations unsuitable as a controlled speed comparison.

RustDream emitted three remaining headers: two profiler warnings caused by the
unconditional null `world.Profile()` implementation, and one shell-safety rejection.
The shell case is expected: the runtime run used default safe mode, while the DD
launcher used `-trusted`. It attempted the game's initialization-toast shell helper;
shell execution was not enabled to suppress its warning. This is a configuration
difference, not evidence that shell rejection is incorrect.

Main promotion was explicitly authorized with the profiler API gap documented. Native source confirms
that it must return measured data, not fabricated empty reports. Exact CPU/overtime
and sendmaps collection rules need further implementation review. Existing exports
are accessible with `decomp.py get --no-annotate` despite Ghidra annotation ownership
restrictions; this does not block the merge. The profiler API is not claimed complete.
All owned validation servers and clients have been stopped.

## Full release validation after archive/list updates, 2026-12-01

Runtime revision `bf5ec24` builds in release. The complete release unit suite passes
335 tests, with 4 benchmarks ignored and no socket/server exclusions. Fresh DD
differential checks=2558 PASS=2501 FAIL=0 N-A=57 OTHER=0, including the updated
list-deletion, re-sleep and mapped-instance probes. OpenDream gives PASS=476,
NA_ORACLE=1 SKIP_COMPILE=47 SKIP_FLAG=169 against cached native oracles.
No expectations were relaxed.

Hidden-client layers and dynamic-area transfer match six 160,000-pixel scenes,
including the filter and area-binding wire assertions. Input instrumentation
records four complete receive-to-flush command timelines; this does not establish
round performance. Animation sequences remain DD 7/7 versus RustDream 6/7: the
previously recorded between-tick image clock mismatch is still current.

A separate full-station fixture compiled with zero errors/warnings from the local
TG checkout (`b3949ec3`, with existing local source edits preserved). Its normal
`tgstation.dmb` was not overwritten. Commands:

```powershell
python tools/scripts/build_tg.py --name validation
python tools/scripts/watch_boot.py --dmb ../tgstation/tgstation.validation.dmb --build release --until-init-complete --max-sec 600 --logs logs/validation-boot -- --listen 127.0.0.1:26391 --boot-max-rss-mib 4096 --boot-wall-limit 600
```

The game printed `Initializations complete within 154.2 seconds!`; watcher elapsed
time was about 163 seconds. The final progress sample was tick 1253 at 161.5 s.
Sampled peak RSS was 3,183 MiB and private bytes 3,492 MiB. The 4 GiB override was
deliberate for this full-map validation; default limits were not changed. Other
checks ran concurrently, so this is not a controlled benchmark or a comparison
against the upstream boot-time report. The watcher stopped its process after the
completion marker. All owned validation clients and servers were stopped.

The boot emitted 260 timestamped DM runtime headers. Largest header-site groups
were icon helpers, greyscale processing and cave generation (51 each), followed by
greyscale previews (20). These are site counts, not root-cause fingerprints, and
have not been classified against a matching native station boot. Initialization
completion does not imply error parity or a clean boot.

The old watcher incorrectly reported zero errors for these headers and rejected
listening-mode completion without the headless-only MC summary. Commit `8e07141`
fixes both validator issues without changing VM behavior. Six server-free tests in
`tests/tools/check_boot_watcher.py` cover the gates and error counter. The original
run's validator exited 2 despite the observed completion marker; its output is not
presented as a successful validator exit.

`README.md` now uses RustDream and the transferred private repository URL. Main
promotion remains deferred because the live animation mismatch and unclassified
station errors remain open. No hours-long memory-stability claim is made.

## Memory retention fixes and offline validation, 2026-12-01

Private icon-mutation results are reclaimed after committing their pixels to the
original slot; aliases and bytecode-visible results are preserved. A 10,000-mutation
test keeps two slots and 128 pixel bytes. Immutable resource decodes now use a
64 MiB retention budget (`RUSTYOND_ICON_CACHE_MIB`, 0 disables strong retention),
linked LRU recency and weak reuse of bases still owned by live values. Pixel
accounting deduplicates shared allocations and includes cache-only decoded bases.

Dead object/list IDs leave filter metadata caches. Retired animation pruning keeps
its allocation, and the disabled-reclamation path clears its zero queue in one
operation without changing counts or deferrals. `RUSTYOND_MEM_LOG` now samples at
15-second intervals and adds `[mem-detail]` storage/capacity, cache, reclamation-gate
and process-memory counters; see [Performance](PERFORMANCE.md).

Release validation without servers: 278 unit tests PASS, 4 benchmarks ignored,
57 socket/server tests filtered out. Offline differential checks=2556 PASS=2498
FAIL=1 N-A=57: the sole failure is `mapinstanceinit <oracle-cache> CACHE_MISS`,
not a compared-value mismatch. Its matching native oracle was unavailable and
DreamDaemon was not started. A further 64 icon checks PASS with the strong cache
disabled. `check_offline_guard.ps1` verifies that the missing-cache path rejects
before starting a process or deleting oracle output. No expectations were relaxed.

This is not evidence that hours-long growth is eliminated. Large-world reclamation
remains gated, returned icon values and dynamic text still need root-aware lifetime
work, and infinite-animation retirement needs exact ownership rules before release
deadlines change. No boot, live-client run or new native oracle was performed.

## Verb list arguments, 2026-11-29

TG's `Jump To Area` no longer needs game-code changes: rustyond now answers the
c2s `0x003f` VerbExpansion and c2s `0x0039` ListResolve frames with server-side
evaluation of the DMB argproc table. The VM returns the filtered area names and
resolves the picked name to the tag-0 area ref the final verb expects. The reply
goes back to the connection that asked, and the client keys remain display-only.
Live check: a stock DreamSeeker on rustyond showed the area picker for `Jump To
Area` and teleported to the selected area; wire logs showed both c2s/s2c round
trips and the final verb frame with no runtime errors.

Release checks: 315 unit tests PASS, 4 ignored; the four known-flaky `net::server`
socket tests failed. Cached differential: checks=2555 PASS=2496 FAIL=2 N-A=57;
both failures are the known-flaky `byondapi` T45/T46.

## Filters on overlay appearances, 2026-11-29

Immutable overlay/underlay appearances now serialize their filters through the same
encoder as live atoms and images. Previously only the live-object path wrote them,
so nested alpha-mask effects were published unmasked. The network accessor reads
the snapshot's filter values without allocating mutable DM list copies.

The generic live layers fixture includes a nested underlay with a runtime alpha-mask
icon. `tests/live/check_overlay_filters.py` checks the native and runtime wire records
for that named underlay, including the filter slots and declared mask resource.
Pixel checks pass before movement, after movement and after returning (160,000 map
pixels each). The live harness refreshes changed generated icon assets and rejects
blank/incomplete oracle scenes. Release checks: 312 unit tests PASS, 4 ignored;
full differential checks=2554 PASS=2497 FAIL=0 N-A=57, including the newly pulled
iteration/world-proc fixtures. OpenDream remains PASS=476 with no mismatches.
The saved pre-fix release fails the wire regression with an absent filter; the
rebuilt release passes. These are correctness checks, not a round-speed claim.

## Caller/text parity and command timing, 2026-11-28

All three recorded corpus mismatches are fixed without changing oracle expectations.
Caller inspection now follows invocation order rather than GC's address-sorted root
enumeration, including inherited constructors and resumed chains. Formatted strings
retain proper/improper controls, and those internal controls intern to the same value
as their compiled bytes. Unrelated invalid UTF-8 stays distinct. File/JSON presentation
continues to consume controls at its existing boundaries.

Release checks: 312 unit tests PASS, 4 benchmarks ignored; full differential
checks=2542 PASS=2485 FAIL=0 N-A=57; OpenDream PASS=476 with no mismatches,
NA_ORACLE=1 SKIP_COMPILE=47 SKIP_FLAG=169. New native cases cover constructor caller
identity, argument aliases through inherited caller chains, post-sleep caller identity,
proper/improper marker equality, conversion operators and datum versus atom gender.
The focused caller/text/SQLite run was 77/77 PASS.

`RUSTYOND_INPUT_LOG` adds bounded asynchronous per-command text timelines. The hidden
release input smoke recorded four complete receive-to-flush-boundary command lifecycles
with zero lost events. This validates instrumentation, not gameplay latency.
[Profiler instructions](PROFILER.md#per-command-text-timings) explain timestamps,
queue delays, first execution slices and the limits of the flush-boundary measurement.
Live round delay attribution awaits a user reproduction; no live speedup is claimed.


## Allocation reductions and parity inventory, 2026-11-28

Image visual fields now memoize their classification by existing string id, keeping
name aliases and invalid-id behavior intact without interning a new set of names.
Image deletion caches the loc id and uses hashed membership for duplicate suppression;
event traversal and update timing are unchanged. Refcount root sets now expose borrowed
iterators; their visitors only count/mark values and do not invoke DM or mutate counts.

Appearance materialization reuses an empty field buffer. Recursive overlay conversion
takes its own buffer; no appearance values or derived looks are cached. Three release
runs of 100,000 appearance reads measured median 329.29 ms before versus 305.90 ms after
(7.1% less wall time, including executable startup). Lookup-only microbenchmarks measured
image classification at 111.75 -> 46.88 ms for two million lookups and root enumeration
at 60.29 -> 38.46 ms for 100,000 traversals of 128 keyed mobs plus 128 pinned lists.
These are workload results, not a claim that live input latency is fixed.

Validation: 310 release unit tests PASS, 4 benchmarks ignored by default; both new
microbenchmarks pass explicitly. Full differential: checks=2535 PASS=2478 FAIL=0 N-A=57.
With collapse and refcount audit enabled, the focused run was 125 PASS, 0 FAIL, 5 N/A
and no refcount-audit mismatch lines. Final release TG smoke boot reached MC at tick
943 in 117.413 s with 0 runtime error lines and stopped itself. Boot time is validation,
not a controlled performance comparison.

The renewed OpenDream corpus has 473 PASS and three failures: caller(), and two
interpolation cases. The hidden-client animation runner also fails its continuation
and parallel checks while passing all three pixel checks. All these failures reproduce
on the saved pre-change release, with DD passing the live checks; they remain open,
not suppressed. [Parity inventory](PARITY-GAPS.md) records them alongside reviewed
source gaps. `tools/scripts/parity_inventory.py` collects full-suite TSV outcomes into
an ignored report, keeping failures separate from oracle/driver/compile exclusions.
Both corpus and animation runners now accept `--exe PATH` for baseline comparisons.


## Indexed pending tasks, 2026-11-28

The scheduler now indexes large pending queues by wake time and insertion sequence.
It still dispatches the first queued eligible task, rather than changing overdue
tasks to wake-time order. Ready continuations stay in the pending root collection
until selected; cancellation, native-await replies, lifecycle hooks and Stat hooks
retain their previous visibility and ordering. The 50,000-resume drain cap is unchanged.
Queues of up to 512 tasks retain the vector path. Crossover measurements rejected
a 64-task cutoff because it made the 128-task case slower.

The ignored release benchmarks in `runtime::task_queue::tests::benchmark_` compare
the old vector selector and the new queue with identical task types and checksums.
Three alternating runs of the 16,000-task mixed-sleeper storage workload measured
median 355.58 ms versus 6.94 ms (about 51x). This includes insertion and both drain
phases, but no DM execution: it is not a measured round-wide speedup. At 2,048
all-ready tasks the microbenchmark measured about 6.7x; at 128 and 512 tasks the
vector path was about 2.5% and 1.2% slower than the direct-vector toy loop. The
8-task toy loop added roughly 0.5 ms over 80,000 task lifetimes. These small-path
costs and the extra index memory must be considered in live-round profiling.

Release unit checks: 310 passed, 0 failed, 2 ignored benchmarks (both pass when
run explicitly). The differential suite with the new generic `taskqueue`
fixture was checks=2535 PASS=2478 FAIL=0 N-A=57. A focused collapse-enabled run
was 44/44 PASS, covering refcounts, lifecycle and the indexed queue. The new DD
fixture exercises more than 512 parked tasks, mixed deadlines, nested spawns and
sleeping datums deleted before they resume. No oracle expectations were relaxed.

The final release TG smoke boot (`watch_boot.py --dmb ../tgstation/tgstation.dmb
--build release --max-sec 240 -- --boot-max-rss-mib 4096`) reached MC at tick 942
in 118.207 seconds with 0 runtime error lines; the watcher stopped the runtime.
This is a boot validation, not a comparable live-round performance measurement.

## Measured runtime optimizations, 2026-11-23

`c75be39` replaces boxed field iterators with a concrete borrowed iterator.
`3252f0f` pre-indexes immutable method paths while preserving inheritance and
namespace precedence. Three alternating release benchmark runs measured
inherited named calls at 0.982553 s to 0.429364 s, and mixed-field heap walking
at 0.167584 s to 0.115405 s. These are fixture results, not a claimed general
application speedup. Scheduling and reference-count semantics are unchanged.

Last release validation after the text-macro fix, live `world.name` refresh and
parity review (2026-11-27): 307 Rust tests pass with `RUST_TEST_THREADS=1`. The
parallel `-ReuseOracle` differential run was `checks=2510 PASS=2453 FAIL=0
N-A=57`; an earlier run was `PASS=2451 FAIL=1` from the known flaky threaded
`byondapi` T45, and `byondapi` is 45/45 PASS in isolation. `locate()` now
returns compiled resource values for `[0xcXXXXXX]` refs, which restores TG's
`icon_ref_map` and TGUI `DmIcon` item icons. The serve loop now
republishes 0x72 when TG assigns `world.name` during MC init; a temporary TG
serve logged `[net] world.name changed: Thanksgiving Waypoint Seventy`.
Client `fps`/`tick_lag` frame times and the world tick now truncate like DD's
`FloatTou4c`/`FloatTos4c`; rounding them up sent `client.fps = 60` as 17 ms
instead of 16 ms. The
`textmacroleak` probe pins all three BYOND boundaries from the decompilation:
`\improper` / `\proper` are consumed for file/console text and inside
`json_encode`/`url_encode` (so tgui titles are clean), but are kept as raw
`FF 15`/`FF 16` on client wire fields: appearance names and `maptext`,
`MeasureText`, `animate()` commands, stat panels, and composed dynamic names.
Latest refcount validation (2026-11-28): maintained counts now cover animation steps and
interned appearance values, so candidate settles no longer rescan those native snapshots.
The large-world proc-exit settle stays bounded at 4096 queued candidates; unconditional
settling still stalled TG, while explicit `refcount()`/`del` safe points settle immediately.
Three fixes cut the remaining cost: a settle candidate produced by the frame being settled
is no longer parked as an invisible suspended frame, a maintained keyed-mob set replaces the
full object scan for login roots, and plain queries skip native-root walks. In profiled
30 s windows `HandleQueue`'s `refcount()` opcode (`0x0178`) fell from ~13 s to ~0.1 s and
root scans from ~84 us to ~1 us per query. With `RUSTYOND_REFCOUNT_COLLAPSE=1`, a full TG
boot reached `MC initialized` at tick 1300 in 139.2 s with 0 runtime error lines; default
mode reached MC at tick 778 in 79.1 s with 0 runtime error lines. The focused refcount
probes were `checks=52 PASS=52 FAIL=0 N-A=0`, release unit tests were `301 passed; 7 failed`
(the known-flaky `net::server` timing tests, left alone; an earlier `RUST_TEST_THREADS=1`
run was `308 passed; 0 failed`), and a full differential run was
`checks=2533 PASS=2474 FAIL=2 N-A=57` (both failures the known-flaky `byondapi` T42/T46;
T45 passed this run). The OpenDream corpus could not run: its checkout is absent from this
machine. TG's garbage subsystem debug `GCs` counter is unaffected by rustyond's reclamation:
`garbage.dm:185` increments it only when `refcount(D) == REFS_WE_EXPECT` (2), then deliberately
leaves the datum queued, so it counts TG soft-GC acceptances, not BYOND reclamation or
safe-point collapse.

rustyond runs compiled BYOND 516 worlds (`.dmb` + `.rsc`) headless and serves them to stock
DreamSeeker. The target is /tg/station at parity with DreamDaemon (`dd.exe`). The runtime is
64-bit only. This file describes the current state; git log has the history.

- How to build, test and work here: `AGENTS.md`.
- Tools and debug switches: `docs/DEBUGGING.md`.
- Probe recipe, CLI flags and traps: `docs/TESTING.md`.
- Network layer: `docs/NETWORK-PROTOCOL.md` (wire grammar), `docs/NETWORK-TODO.md` (what is
  verified, open gaps).
- Reference sources on this machine: `docs/MATERIALS.md`.

## Verified results

The build and test rows were re-measured on 2026-11-26; the other rows keep the dates
shown in them. Re-measure, and update this table, when a change moves any of them.

| Check | Result |
|---|---|
| `cargo build --release` | builds successfully (2026-11-29) |
| `cargo test --release` | 315 passed, 4 known-flaky `net::server` socket failures, 4 ignored benchmarks (2026-11-29) |
| Differential suite (`run_diff.ps1`) | Release cached full suite: checks=2555 PASS=2496 FAIL=2 N-A=57; both failures are the known-flaky `byondapi` T45/T46 (2026-11-29) |
| OpenDream corpus (`run_od.py`) | PASS=476, no mismatches; NA_ORACLE=1 SKIP_COMPILE=47 SKIP_FLAG=169 (2026-11-28). The former caller and two interpolation mismatches are fixed; see [Parity gaps](PARITY-GAPS.md) |
| /tg/station headless boot (`watch_boot.py`, release) | Final allocation-change smoke: MC tick 943, 117.413 s, 0 runtime error lines (2026-11-28), default collapse setting, explicit 4096 MiB guard. Not a controlled performance comparison. TG's wall-time tick budget changes ticks-to-init with machine load |
| Live client (`tests/live`) | 2026-11-22, after merging the VM and network halves. Stock DreamSeeker on rustyond shows what it shows on dd.exe: map, player placement, boxes, arrow-key movement, the `Where` verb (screenshots identical to dd.exe's). Two clients on one server, the second through `tests/live/key_relay.py` so it has its own guest key (every local DreamSeeker sends the same machine digest, and a second connection with one key ends the first, as on dd.exe): each sees the other and its movement. `client_new.py` and `client_new.py --seq` match dd.exe. Served TG with two clients (second through the relay): lobby, HUD buttons, Status tab (map, shift time, manifest), tgui chat with ping, on both; 0 runtime error lines. `check_layers.ps1` (planes, offsets, opacity, a journaled filter, a screen object moved after login) and `check_layers.ps1 -Fixture runtimeicon` (TG-style `ICON_MULTIPLY` leg overlays from boot and from login, objs given a blended icon after login directly and through `vars`) match dd.exe at every map pixel (integrate/visuals). `check_layers.ps1 -Fixture radial` (2026-11-26) matches dd.exe at every map pixel with a blank image holder whose three `vis_contents` children are the only visible sprites; hidden mouse moves and clicks reach both slices' `MouseEntered()`/`Click()` (net/imagevis) |
| Suit-storage radial first open | 2026-11-27, user visual check: the first radial opened after a fresh server login through a clean DreamSeeker matches dd.exe. Previously only the second open worked. The fix republishes stale dynamic overlay bodies after their icon ordinals arrive and sends image-child record updates only after the image frame has named the children (net/imagevis) |
| TG DreamSeeker title (2026-11-26) | The serve loop polls live `world.name` and broadcasts 0x72 on change, so TG's MC-time station name reaches both existing and later DreamSeekers. A temporary TG serve logged `[net] world.name changed: Thanksgiving Waypoint Seventy`; user visual confirmation of the DS title is still pending |
| TG movement cadence (user check, 2026-11-26) | Steady movement through timed relays: DD self-mob frame gaps median 155.148 ms, rustyond median 151.894 ms; the user reports the stutter is gone. Cause: `sleep`/`spawn` delays rounded up to whole ticks, so TG's decaying fractional `sleep_delta` kept `SSinput` on a 2-tick cadence. dd.exe truncates; `sleepticks` now covers it |

## What works

- **VM.** The bytecode interpreter covers the opcodes /tg/station's boot reaches; runtime
  errors are reported in dd.exe's format, with call stacks. `[rustyond]` diagnostics mark
  places where rustyond knows it differs from dd.exe (an unimplemented built-in, `new` of
  an unsupported type value). They are counted like errors but don't unwind.
- **Built-ins** checked against dd.exe by the suite: lists and alists, text and regex,
  math, `matrix()` and the matrix procs, `filter()` objects, savefiles on disk in
  dd.exe's `.sav` format (files either engine writes load in the other; `cd`, `dir`,
  `eof`, `<<`/`>>`, objects through `Write()`/`Read()`, `ExportText`/`ImportText`;
  `docs/savefile-format.md`), `/sound` datums, `refcount()`, `shell()` (gated by
  `-trusted`/`-safe`/`-ultrasafe`, default safe as in dd.exe), `text2file`/`file2text`
  with dd.exe's CRLF translation, `world.realtime`/`timeofday`, `step*()` through `Move()`,
  `locate()` by ref and by tag, `initial()`, engine built-in var defaults, `/database`
  and `/database/query` (SQLite; probe `dbsqlite`, OpenDream `Database/*`).
- **Native libraries.** `call_ext` loads real 64-bit libraries (`rust_g64.dll` for TG;
  `src/runtime/native.rs`). Byondapi (`call_ext(lib, "byond:fn")`, `"byond,await:fn"`)
  passes values, and all 54 `Byond_*`/`ByondValue_*` exports of 516.1667 are served from
  a generated `byondcore.dll` (`src/runtime/byondapi.rs`), with dd.exe's error texts,
  temporary/persistent references, other-thread calls and `Byond_ThreadSync`, checked
  against dd.exe with one test library built for both (`tests/probes_diff/byondapi`).
- **/tg/station.** The unmodified DMB boots to MC init with every subsystem initialized.
- **Network.** Login, the world/map/appearance bursts, verbs, topics, mouse input
  (including hover), `input()`/`alert()` prompts, `browse`/`browse_rsc`, winset/winget and
  resource bundles are generated from the DMB, RSC, skin and VM state; nothing is replayed
  from a captured session except a few constants (`docs/NETWORK-TODO.md`). The scene is
  long-lived and patched from the VM's map journal, which is on only while serving. A
  client logs in as `Guest-<computer id>` (`client.key`; the computer id comes from the
  login body's machine digest, as on dd.exe, and there is no hub for member keys), and a
  fresh `world.mob` is named after the key. Every client is caught up
  on runtime resources (`browse_rsc`) it has not been sent, including ones created for
  another client. Served TG shows the lobby, HUD, the Status tab and fancy tgui chat to
  every client; the stat panel's `who`, OOC and starting a Restart vote work.

## Known gaps

VM:

- `shell()` runs synchronously and blocks the whole VM.
- `walk()`, `walk_to()`, `walk_towards()`, `walk_away()` and `walk_rand()` are accepted
  and do nothing.
- `del()` of a list does nothing.
- `refcount()` uses maintained per-object/list counters for stored heap values
  (object fields, lists, assoc trees, contents, globals), animation steps and
  interned appearance values, and reclaims zero-count containers. Other frame
  slots, operand stacks and native-only owners are added from query-time roots;
  outer frames' operand stacks are still not counted. Automatic reclamation is
  disabled on worlds with 200k+ objects and lists unless
  `RUSTYOND_REFCOUNT_COLLAPSE` is set to a non-`0` value.
- `/world/Reboot()` has no built-in behind `..()` (it prints a `[rustyond]` line), so a
  passed TG restart vote leaves the world in its ending state instead of rebooting.
- A `world/Del` run by `del world`/`shutdown()` that sleeps is not waited for (dd.exe
  waits up to 30 s); `startup()` child worlds are not supported.
- `world.Export`/`Import` are unimplemented.
- `json_decode` is strict JSON: dd.exe also accepts comments, NaN/Infinity, unquoted and
  number keys, and decodes trailing text ("[1,2] x") as
  null, and words its parse errors differently ("Unknown value at x (character 1)").
  The special `{"__number__":...}` form is implemented in `json_raw_to_val`.
  The `json_decode(text, flags)` flags are ignored.
- view()/viewers() (`src/runtime/vision.rs`) match dd.exe on every probe layout
  (`viewrules`, `viewrules2`, `visibility`, `lighting`, `lightwalls`). Not probed: light
  around walls when the viewer has `see_in_dark`, a wall lit by its area beside an unlit
  one, BLIND together with SEE_MOBS|SEE_OBJS|SEE_TURFS, and SEE_MOBS/OBJS/TURFS viewers()
  in the dark. Light sources farther away than the brightest one near the view are not
  counted.
- Client vision: the `0x0007` vision fields (sight, see_in_dark, see_invisible,
  client.pixel_*) follow `client.mob` live, and the map cache follows the eye
  (`0x0014`), both matched byte for byte with dd.exe by `tests/live/check_vision.py`.
  `client.eye` on another atom sends the kind-0 eye descriptor with the eye atom's
  wire ref (DM tag 2 obj, 3 mob, falling back to a `0x29` VM value without a record) and its
  appearance (`0x0007`). Whether the record is full follows the atom's own map
  appearance: a mob directly on a turf keeps its full record even when the eye
  is elsewhere, and a mapped eye mob keeps a full record; moving `client.mob`
  into a container's `.contents` replaces its positioned record once with a bare
  `new`, then leaves it out. The dd.exe transit-tube and AI-eye captures exercise
  these cases; they also show cache-driven multi-record `0x0007` frames, which
  are not packed yet. `client.perspective` is sent as a live `0x003b` FormatFlags
  bit. Not done: the full `EyeState` split (sight fields from `client.mob` while
  appearance/glide follow `client.eye`), EDGE_PERSPECTIVE, lazy_eye, DD's smaller
  movable window, and multi-record packing. TG lighting on a joined human is not
  yet compared with dd.exe (the 0x0007 vision fields don't gate it:
  see_invisible 25 still shows INVISIBILITY_LIGHTING 20 objects).
- A probe that includes a `.dmm` must not set `world.maxx`/`maxy`/`maxz`: dd.exe then
  starts with a blank map of default turfs and areas (rustyond too).
- A colour matrix assigned at run time (`A.color = list(...)`) is kept as given; dd.exe
  reads it back as a 20-number list it refuses writes into ("cannot write to indexed value
  in this type of list"). rustyond returns a copy on every read.
- dd.exe keeps the last plain colour behind a colour matrix: `A.color = "#ff0000"` then
  `A.color = M` is not the look `A.color = M` alone gives, though both read and draw the
  same, so `overlays -= B` misses. White or null clears it, `appearance =` copies it, an
  earlier matrix leaves none. rustyond has one `color` and treats the two as equal.
- `new /image/sub(icon, loc, ...)`: dd.exe has the arguments on the image before the type's
  own `New()` runs, whether or not that calls `..()`, and ignores what `..()` is given.
  rustyond applies them in `..()`. The same holds for a `/mutable_appearance` subtype whose
  `New()` never calls `..()`.
- A `screen_loc` in an image's type definition makes a look that dd.exe holds unequal to
  one with the same `screen_loc` written at run time. Here they are equal.
- An image whose colour matrix comes from its type loses the matrix on the first `alpha`
  write in dd.exe; rustyond puts the alpha in the matrix, as both do for a matrix assigned
  at run time.
- An atom type with a compiled colour matrix that is a plain colour reads that colour in
  dd.exe (`#ffff80` with the type's `alpha`); rustyond reads the matrix.
- `bound_width`/`bound_height` read 32 whatever `world.icon_size` is (bounds() uses the
  icon size).
- A turf's `contents` and `for (x in turf)` list atoms in arrival order; dd.exe lists
  objs before mobs (view()/range() already do).
- Pointers (`&x`, `*p`) are not implemented, so `ispointer()` is always 0.
- `del(null)` compiles to an assignment to `null`, which dd.exe rejects with
  "writing to read-only variable"; rustyond accepts it.
- `class_type_tag` (`src/runtime/state.rs`) classifies types by their root path segment
  (`/mob`, `/obj`, ...), not by inheritance, so `parent_type = /obj` on a `/datum/x`
  leaves it a datum.
- Reading `contents` of a mob, obj or turf gives a snapshot. `+=`, `-=` and `=` move atoms
  as in dd.exe, and `contents.Add()`/`Remove()` don't. dd.exe's list is live (a saved
  `L = A.contents` follows later moves). Area contents is live.
- Text refs (`src/runtime/textref.rs`, probes `locateref`, `reftags`; live
  `tests/live/topic_ref.py`) use dd.exe's type ids (turf 0x01 ... client 0x05, image
  0x0d, datum and `/icon` 0x21, list 0x0f, alist 0x55, filter 0x53) and its reader:
  `locate()` and a Topic href's hsrc resolve any live typed ref and give null for a
  dead one. The ids are rustyond's own: one object table for every kind (dd.exe has
  one per kind).
- Ref ids past 0xFFFFFF: the engine's ref format has a 24-bit id field. It prints
  `[0x` + hex of the 32-bit `type << 24 | id` + `]` (StringEditor::AddRef), so past
  0xFFFFFF the OR spills into the type byte, and rustyond does exactly the same. dd.exe
  reuses freed ids and stays below the limit; this VM never frees list or object slots,
  so a long round can pass it, and then refs name the wrong type (TG's `REF()`,
  `IS_NORMAL_LIST`, `GET_TYPEID`, `locate()`). Refs for 64-bit ids need their own design
  pass covering both rustyond's ref format and the DM-side code that parses refs (TG's
  `REF()`, `IS_NORMAL_LIST`, `GET_TYPEID`, `locate()` callers), which may itself change;
  not started.
- `json_decode(T, flags)` ignores the flags.
- `vis_contents`/`vis_locs` (`src/runtime/vis.rs`, probes `viscontents`, `vislists`): a
  kept reference to a deleted atom's vis list dies with it (`lists.rs` `kill`): a var
  holding it reads null, as in dd.exe; a copy held inside another list is empty and
  its procs fail as on null. `L.type` on any list reads as empty text (dd.exe: `/list`).
- `/exception` has `name`, `desc`, `file` and `line`, not `caller`/`callee`.
- Byondapi (`src/runtime/byondapi.rs`) runs on 64-bit Windows only (no `libbyond.so`
  exports on Linux; there a `byond:` call gives null with a one-time warning). A runtime
  error in a Byondapi call with no `try` open kills the calling proc in dd.exe at once,
  unwinding through the library; rustyond can't unwind through foreign frames, so the
  library function runs on to its return (its later Byondapi calls fail without effect,
  but its own side effects still happen), its result is dropped and the error is raised
  at the `call_ext()` site. `Byond_CRASH()` works the same deferred way. DM pointers
  don't exist, so `Byond_ReadPointer`/`WritePointer` always fail. Byondapi references
  only feed `Byond_Refcount`; the VM's own counters do not know about them. The `/list`
  type path shares rustyond's list tag, so a library sees it as a list (0x0F, dd.exe
  0x28). `Byond_WriteList` on an atom's `verbs` list takes any value (dd.exe: "wrong type
  of value for list"), and `Byond_XYZ` fails on a forged obj reference (dd.exe reads an
  unused slot and succeeds).
- Await (`byond,await:`): after the resume, dd.exe 516.1667's first proc return returns
  one level too many (the returning proc's caller ends with its own `.`); rustyond does
  the same (probe `byondapi` t37-t40, t44). When the resumed chain sleeps again before any
  proc returns, rustyond drops that extra return and prints a `[rustyond]` diagnostic;
  dd.exe's behaviour there isn't measured. A `Byond_Return()` made during the call takes
  effect at the next scheduler drain.
- /tg/station ships 32-bit `dreamluau.dll` and `navmap_pathfinder.dll`; rustyond needs
  their 64-bit builds (`dreamluau64.dll`, `navmap_pathfinder64.dll`) next to the DMB.
  Without them dreamluau calls give null (a shimmed library) and navmap's version check
  raises the load error, which TG catches to use its DM pathfinder.
- `vis_locs` is computed by scanning every atom's `vis_contents`, and deleting an atom
  doesn't take it out of other atoms' `vis_contents`.
- Reading `world.cache_lifespan` should raise "Cannot read from world.cache_lifespan."; it
  reads null.
- Writing `type` through a plain datum's `vars` raises a different error in dd.exe
  ("Undefined variable /T/var/type"); rustyond allows it.
- `locate("[tag]")` and `locate("tag")` scan every object; there is no tag index.
- Matrix `Interpolate` on sheared or flipped matrices differs from dd.exe.
- A verbs list iterates oldest-first; dd.exe's iterates newest-first. A class's `verbs`
  default lacks the entries dd.exe lists for verb overrides (`/mob/sub/x()` overriding
  `/mob/verb/x`); verb dispatch matches an override to its base verb (`verbaccess` probe).
- `world.cpu`/`world.map_cpu` are the last tick period's measured share; dd.exe's
  averaging is not pinned. `world.Profile()` returns null.
- A background proc's first loop park in a tick resumes in that tick and later ones wait
  for the next tick. dd.exe parks a background loop once its 50 ms slice is used up, so
  events already due (a `spawn(0)`) run while it spins (`loopbudget` t5); when the parked
  proc resumes, and whether `world.time` moves meanwhile, is not pinned (a timed check
  gave different answers from run to run on dd.exe).
- Verb dispatch: a `set src =` verb with several qualifying srcs takes the first (dd.exe
  picks at random); an argument with no `as` type takes any value; `in list(...)`
  argument pools and file/icon/sound arguments are not checked or are refused; a
  client's command backlog is capped at 64 (dd.exe's limit is not pinned). The refusal
  logic has unit tests but no dd.exe comparison (no headless probe can send a command).
- `world.tick_usage` is elapsed wall time since the tick began, as in dd.exe: it keeps
  rising through map sends and between-tick events and can exceed 100. `sleep(-1)` no
  longer treats that as a backlog. DD checks whether its first eligible ordinary timer
  is more than 500 ms overdue; rustyond approximates that from one tick deadline, so
  empty-list, in-flight and immediate-timer cases can differ. `lifecycle2` T5 burns past
  100% and checks that `sleep(-1)` still continues; T6 forces the tick timer overdue and
  burns past 7 ds with a tick timer armed and checks `sleep(-1)` still costs no tick
  (byond-re proves the backlogged zero wake); T7 checks wake-0 drain ordering
  with two `spawn(0)` markers; T8 checks that a NaN delay also zero-wakes. Rustyond
  still drains every due wake-0 task; DD's source has an extra one-waiter cap
  when its timer probe remains true. The zero wake is the modern-DMB behavior; pre-0x13e
  DMBs are not modelled. Still open in the tick package: `world.Profile()`, `sleep(0)`
  ordering and the recursion limit.
- Savefiles: a second handle on an open file doesn't copy dd.exe's first-path quirk;
  turfs, appearances, images and clients are not stored (diagnosed); no locking between
  processes; `dir` order of a file loaded from disk can differ; whether a damaged file is
  recovered or read-only follows the first use, and dd.exe sometimes also depends on
  state rustyond can't see (`docs/savefile-format.md`, "Damaged files", "Not matched yet").
- `generator()`: arithmetic and `turn()` on a generator (`/generator/proc/operator+`
  etc.) are not implemented. Seeded generator values are not compared with dd.exe value for
  value; the probe `generator` checks dd.exe's formulas and draw order.
- `icon.Turn()` at angles other than multiples of 90 is not dd.exe's pixel sampling: about
  4% of pixels differ in the `tests/probes_icon/turnmap` measurements (more at 30 and 45
  degrees), and each such call prints a `[rustyond]` diagnostic. Right angles, odd sizes
  included, are exact, and `Turn(angle, 1)` gives the same pixels as `Turn(angle)` in both.
- A run-time `/icon` an appearance uses (`atom.icon = I`, an image's icon, `overlays += I`)
  becomes a cache file, and the clients get it as a rendered DMI (resource kind 3) declared
  with an incremental `0x000e` before the appearance. The engine sends a short DDMI
  operation string instead when the icon's operations fit (IconMath::SaveIcon,
  IconOpString::Write) and the client replays it; rustyond does not build those strings,
  and `length()`/`md5()` of such a cache file use the one-state reference form
  `fcopy_rsc` already had, not the engine's operation string. What is drawn is the same.
- A Blend that grows a 1-frame state to the other icon's frame count takes one state flag
  bit from the other icon in the engine (FUN_10095880; not identified); rustyond copies
  frame delays cyclically and leaves the flags alone.
- `icon.Blend()` colour operands accept `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, hex in
  either case, and BYOND's 16 basic colour names (probe `iconblend` T18). Remaining
  divergences: exact-lowercase `none` is transparent black in dd.exe but still raises
  `invalid icon blend color` here; the hex parser is stricter than dd.exe's `strtoul`
  front end (it rejects whitespace, sign, or `0x` after `#`); invalid colour errors have
  different text; and an invalid blend function is a silent no-op in dd.exe but an error
  here (pre-existing).
- Generator values, like lists, objects and vectors, are never freed. An object nothing
  refers to is not collected either: dd.exe deletes a new mob with no loc and no
  reference (`tests/live/client_new.py` case d), rustyond keeps it.
- `"[M]"` for a `/mutable_appearance` with no name prints its type; dd.exe prints "".
- `animate()`: `ANIMATION_SLICE` writes no vars, as dd.exe does, but keeps no slice node
  and sends nothing for it (diagnosed); a relative `color` with a list of color strings
  diagnoses and uses the new color; filter steps set the filter's vars and the owner's
  appearance reaches clients at its end state, with no interpolated step.
  The step-list bookkeeping is approximate: finished sequences are dropped by end time plus
  DD's 3.5-tick grace, and superseded ones once their successor has started, rather than
  by DD's per-step finish test (which also merges appearances); `ANIMATION_END_NOW` clears
  the earlier steps where DD skips them to their end. On the wire, each `animate()` call
  now gets its own `0x00f0` (fresh for the first call, append for a continuing call),
  with delays measured from DD's previous tick value; only a list replayed on view
  entry is sent whole. Frame shape and delays were compared with a fresh dd.exe
  balloon/runechat capture and confirmed in a fresh rustyond TG capture
  (`tools/proxy/animate_summary.py`): per-call frames use chain `1/0/0` with
  `0.500` delays. Replays on image re-add keep the original (negative) start
  delay, as byond-re's sender does.
- `flick()` is outside the animate work: with an icon value (not a state name) it diagnoses
  and sends nothing, and only screen atoms and held obj/mob records get the state frames.
- Older items, not re-checked against current code: glide results assume a 32-pixel
  `icon_size`; `GLOB.vars["x"]` doesn't alias the live global as dd.exe's does.
- Bits 11 and 20 of the class flags word (set on tgstation's `/atom`) aren't tied to a
  var (`docs/dmb-format.md`). The large-id class layout is checked on `tgstation.dmb` and
  by a unit test, not by a dd.exe probe (no probe compiles to large ids).
- Worlds built by older compilers load through DD's version gates (classes, strings,
  vars, world block), checked on rewritten 514/515-layout probe worlds and on real GEN 495
  files, but DD's GEN-gated appearance quirks (var 0xEB as 0xBD above GEN 489) and the
  root-type pass above GEN 515 aren't modelled.
- A DMB whose line ends were converted to CRLF is refused with a message; dd.exe converts
  it and loads. An even square compile-time view (`"14x14"`) reads back as a number, while
  dd.exe's loader sets `"WxH"` text for it (from the decompiled loader, not probed).
- Numeric HTML entities decode as Windows-1252; dd.exe uses the machine's ANSI code page,
  so on a non-1252 machine the two `textmath` HTML checks fail.
- `/database` (`src/runtime/database.rs`) links a current SQLite; dd.exe embeds 3.7.12.1.
  Error messages changed since 2012 differ, so code matching `ErrorMsg()` text sees
  other words: a UNIQUE violation is "UNIQUE constraint failed: u.v" here and "column v
  is not unique" on dd.exe, an unfinished statement is "incomplete input" here.
  `SELECT 1` on a file that is not a database fails here and runs on dd.exe; newer SQL
  features work here only. A `file` passed to `/database/query` `Add()` becomes `NULL`
  with a diagnostic (dd.exe writes a blob of its resource reference). A second close of
  a used database crashes dd.exe (`tests/dd_worlds/db_second_close.dme`); rustyond
  reports it and carries on. Text from SQLite that dd.exe keeps raw but a Rust string
  cannot hold (a lone 0xFF, a surrogate, a code point past U+10FFFF) reads as U+FFFD,
  with a diagnostic.
- The legacy MySQL built-ins (`_dm_db_*`, opcodes 0xe9-0xf4; Bay, Aurora) are not
  implemented and not investigated to completion. byond-re's function metadata shows
  dd.exe loading `libmariadb.dll` or `libmysql.dll` at run time and resolving 19
  functions of the C API; the handlers themselves are not annotated. The database.rs
  module notes list what is known and what an implementation needs.
- Numbers of 2^31 and more that are whole print as integers here (`"[5e9]"` is
  `5000000000`); dd.exe prints them with 6 significant digits (`5e+09`, `4.29497e+09`).

Network (details and priorities in `docs/NETWORK-TODO.md`):

- `new` on a verb typepath is unsupported, so TG's Preferences menu verbs never register.
- `0x00f0` (animate) is sent for map objs and mobs a client holds, its own mob, its
  screen atoms and its `client.images` images, and again when one comes into view or
  the image is added; turfs, areas, `client.color` and filters get no frame
  (`[rustyond] animate(): no 0x00f0 frame ...`, once). Image frames use kind `0x0d`,
  that client's image id and a zero version. The image-target fix was checked live on
  TG by the user (balloon alerts and runechat both work). Frames are now sent per
  `animate()` call rather than packed as a whole list, with DD's `0.5` same-tick
  delay; the shape and delays were compared with a fresh dd.exe balloon capture and
  confirmed in a fresh rustyond TG capture. Pixel-only steps keep the movable's
  pixel offsets in the endpoint `0x0026` bodies, so `from`/`to` appids differ as they do
  on dd.exe; screen atoms keep their `0x200` word and `screen_loc`, and an endpoint that
  animates a pixel var to zero sends no pixel tail. Checked live against dd.exe by
  `tests/live/check_animation_sequences.py --pixel-only` (the map/nullspace case that
  makes `vis_contents` children such as FNF notes move, plus HUD and zero-endpoint cases).
- DD's mob ref numbering and some appearance flag bits differ on the wire (nothing visible).
- `0x0026` records carry every var-tail field DD sends except mouse pointers. Every
  atom kind's flags word starts from its compiled class word (a turf compiled opaque
  blocks sight). The `filters` chain is built from live filter objects for all 14 types:
  slot sets, defaults, tags and name ids follow the engine (unit tests, `filterdefaults`
  probe), not yet compared with a dd.exe byte capture. Boot map records are the full
  live record; the default turf, default area and client appearance still send the
  template var tail.
- Verbs: the server accepts any proc in src's `verbs` (`verbs += /client/proc/x`
  included), as the engine does, but a client can only send a verb it has a `0x0011`
  definition for. rustyond sends definitions at login for `/verb/` procs, procs with a
  category or proc flag 0x20, and procs in compiled class `verbs` lists. The engine
  sends them lazily for any proc in a sent appearance's verbs, so a plain `/client/proc`
  with no category, added at runtime, can't be invoked here (TG's admin verbs all set
  a category, so they work).
- Overlay and underlay bodies carry fewer vars than atom records: no maptext,
  luminosity, glide_size, filters or icon_w/icon_z (`wire.rs` `appearance_value_body`
  has its own filler). Overlay ids are never recycled (appearance values are never
  freed).
- vis_contents reaches clients for entries the client already holds a record for
  (map objs and mobs in its view) and turfs inside its map cache, and for the movable
  children named by a `client.images` image's `vis_contents` (published after the
  `0x0033`/`0x0035` frame, as dd.exe does, so blank radial holders draw and click).
  Nullspace or off-view atoms outside an image holder, remote turfs and image entries
  in ordinary atom `vis_contents` are not sent yet (`docs/NETWORK-TODO.md`).
- Client keys from mode-0 login records are decoded locally, so signed-in players show
  their real account ckey, but they are not hub-certified: forged keys, medals, hub bans
  and the `0x0036` challenge are still unhandled. Guest/failed records get one stable
  `Guest-<computer id>` key. A second connection with the same key ends the older link
  with `0x0000` reason 3; the initial input tick of a link is unverified.
- `world/Reboot()`'s built-in (s2c `0x001e`, recycled links, an in-process DMB reload)
  and `world.Export` are missing; inbound world Topic (`0x0083`) answers number and text
  results only, and what dd.exe sends for other results is not known.
- `client.images` changes are replayed as dd.exe sends them (`0x0033`-`0x0035`) and
  checked on a live client with `tests/live/check_layers.ps1 -Fixture radial`: a blank
  image holder with two clickable slices and a third added later matches dd.exe at
  every map pixel, and both slices' `Click()` and the first slice's `MouseEntered()`
  fire on both engines. The remaining differences are listed in `docs/NETWORK-TODO.md`.
- TG's verb panel asks for `spawn_menu_atom_data.json` before its asset mapping arrives
  and gets a 404; not yet compared with dd.exe.
- Legacy stat panels (`client/Stat`, `stat()`, `statpanel()`, `runtime/statpanel.rs`) follow
  the decompiled server but no oracle compares them (PLAUSIBLE). The `statpanels` probe
  checks only stack effects and "bad usr". These `0x006a` values are sent as null: atoms
  off the connection's map (inventory), areas, icons and resources. An atom row is not
  re-sent when only its appearance changes. Link indexes, which stagger the cadence, are
  the lowest free index. dd.exe's link numbering and its per-link tick divisor (taken as 1)
  are unverified.
- TG's first chat message per ckey has an empty `sequence` and fails to parse in the
  page. That is TG's (`SSchat` starts the counter at null), so dd.exe does the same.
- `client.MeasureText()` is estimated server-side; DD sends s2c 0x00fc and sleeps the
  proc until the client's c2s 0x00fc answer. `client.SoundQuery()` (s2c 0x00fd) and the
  verb-argument resolve messages (c2s 0x0039 / 0x003f) are not implemented.
- A `/sound` whose `file` is a path or string (not a cached resource) is not sent: DD
  copies it into the cache first, rustyond prints a `[rustyond]` line instead.
- `ftp()`, `run()` and `target << file` push the file as an uncompressed whole-file
  0x009f offer (DD's FileSender layout); not yet checked against a stock DreamSeeker, and
  icon or savefile values (DD accepts both) print a `[rustyond]` line and send nothing.

Performance: memory keeps growing after MC init (persistent subsystem work), so a long-
running served TG round hasn't been tried. Profile with `watch_boot.py --profile` and
`RUSTYOND_MEM_LOG` before changing that.

## Running a boot by hand

`watch_boot.py` is the normal way (it watches progress and stops on a stall). By hand,
from the tgstation folder:

```
..\rustyond\target\release\byond-dmb.exe tgstation.dmb --auto --boot --until-mc 3000 --quiet --boot-wall-limit 300 --error-sites
```

`--error-sites` prints `ERROR-SITE {json}` lines, most frequent first: message, file, line,
count, first tick, a sample report and the call chain. Build TG with `dm.exe -DCBT
tgstation.dme`; without `CBT`, `MAP_SWITCH` compiles to map-editor values.
`tools/fullserver/` compares the same DMB headless under dd.exe and rustyond, error site by
error site. dd.exe has crashed in `navmap_pathfinder.dll` before MC init there, which
limits the oracle to subsystem init.

## Environment

- /tg/station checkout next to this repository (`..\tgstation`), with the 64-bit
  `rust_g64.dll` next to its `rust_g.dll`.
- OpenDream checkout (`..\OpenDream`) for the corpus.
- `..\byond-re`: local-only decompilation notes (clean-room rules in its README).
