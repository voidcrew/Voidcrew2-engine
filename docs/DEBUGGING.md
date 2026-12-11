# Debugging and tooling

Shared tools for the work that kept being redone by hand. Prefer extending one of
these over writing a one-off script; if a one-off turns out to be needed twice,
move it here.

## Tools

| Tool | What it does |
|---|---|
| `cargo build --profile fast` | Debug build that rebuilds in ~2 s; overflow checks and debug assertions on. Release for TG boots. |
| `tests/probes_diff/run_diff.ps1` | Differential suite against dd.exe. `-ReuseOracle -Build fast -Quiet` while iterating (~25 s); `-Probe a,b`; ends with a `FAILURES:` list. |
| `tools/scripts/new_probe.py` | Creates a probe whose oracle is written from every `/proc/tN` (shared `tests/probes_diff/_shared/oracle.dm`). |
| `tools/scripts/make_dmi.py` | Writes DMI fixtures (states, dirs, frames, movement, delays, per-pixel RGBA) from a JSON spec, e.g. `tests/probes_diff/iconblend/fixtures.json`. |
| `tools/scripts/dd_world.py` | Compiles a one-off world (a `.dme`, or a directory holding one, e.g. `tests/dd_worlds/`) and runs it once on dd.exe (no window), then with `--ours fast` under rustyond too (`--only-ours` skips dd.exe). Each run stops on `done.txt`, exit or timeout and reports the world's `log.txt`, its output, the files it left, and whether it finished, exited, crashed or hung. For behaviour a `tN` probe can't hold: dd.exe crashing, bytes of a file a world writes, files after the world ends. |
| `tools/scripts/machine_slot.py` | Runs a command while holding one of N machine-wide slots (`build` 3, `suite` 2, `tgboot` 1, `live` 1), so parallel agents queue for RAM-heavy builds, suites and TG boots instead of exhausting the 16 GB machine. |
| `tools/scripts/watch_boot.py` | Boot (TG by default) with progress, ETA and automatic stop on stall or MC init. `--until-init-complete` instead requires the game's initialization-complete line; it also works with listening mode, which has no headless MC summary. Counts VM diagnostics and timestamped DM runtime headers. `--profile` adds the profiler. |
| `tools/scripts/build_tg.py` | Builds /tg/station with one of its own compile-flag presets (`ABSOLUTE_MINIMUM`, `LOW_MEMORY`, `TESTING`...) or `-D` flags into `../tgstation/tgstation.<preset>.dmb`, leaving the normal `tgstation.dmb` alone. `watch_boot.py` and `serve.py` warn when a tgstation `.dmb` is older than the checkout's last commit or an uncommitted `.dm`/`.dme`/`.dmm`/`.dmf` edit, and print the rebuild command. The flags and presets come from TG's documented `tools/build/build_flags.jsonc`; `--list` prints them. See "/tg/station test builds" below. |
| `tools/scripts/serve.py` | Starts dd.exe or rustyond servers with no window and a pidfile; `stop` ends only what it started; a watchdog ends forgotten servers. |
| `tools/scripts/hud_timing.py` | Serves TG's Runtime Station with `RUSTYOND_WIRE_LOG=hud`, connects one hidden DreamSeeker and prints the per-client HUD refresh cost (fingerprint, rebuilds, skips); `--exe` measures a baseline copy. Run under `machine_slot.py live`. |
| `tools/scripts/link_trace_audit.py` | Reads `RUSTYOND_LINK_TRACE` folders and counts, per run, the view sizes that reached a client's grids without a `0x003e` (`lost`, must be 0), the announcements a forgotten sent view would have swallowed (`restored`), and repeated ones (`redundant`, must be 0). Exit code 1 on a lost or redundant one. |
| `tests/live/seeker.ps1` | Drives stock DreamSeeker on a hidden desktop (no focus, cursor, visible window or screen capture); several clients at once with `-ClientPid`. See `tests/live/README.md`. |
| `tests/live/client_new.py` | Live check of `client/New`'s return value: serves the `tests/live/clientnew/case_*.dme` worlds on dd.exe and rustyond, connects one hidden DreamSeeker to each, and compares the `CN:` lines they log (connection kept or ended, the client's mob). Run under `machine_slot.py live`. |
| `tests/live/devtools.py` | Reads a live client's browser controls (tgui pages) over WebView2's DevTools port: page list, JS eval, console and network errors. |
| `tools/scripts/link_looks.py` | Reads the appearance lines of a `RUSTYOND_LINK_TRACE` file: `summary` (what the client dropped and asked for, cells named, faults), `faults`, `cell`/`rect` (each naming of those cells with the turf appearance and its members as the client had been sent them), `id` (the life of an appearance on the link: bodies sent, the client's reports that it dropped it, the map namings that use it), `reports` (ids the client reported dropped while it kept an appearance that lists them), `repairs` (after each report from the client, the map cells whose turf appearance it then counted as not held whole: how many bodies and cells, repaired or left). |
| `tests/probes_net/check_dropped_members.py` | Plays `tests/probes_net/dropped_members` on dd.exe and on an engine exe with the scripted client (`load-client`, no DreamSeeker): the client reports appearances dropped (`0x0073`), jumps or walks away and comes back, and the check prints which appearance bodies each server sent again. It plays the engine twice and fails unless the engine sends again exactly what dd.exe sends again under `RUSTYOND_DEBUG_MISSED_LOOKS=stock`, and by default exactly what its own rule says: after each report, every turf appearance on the client's map that it then counts as not held whole, after the overlay it lists if that is not held, and the same when the map names such a turf again. |
| `tools/proxy/wire_relay.py` | Relay between client and server that logs every frame, one log per connection; `decode_capture.py` decrypts a log (`--hex N` for raw bytes), `compare_captures.py` diffs two. |
| `tools/proxy/animate_summary.py` | Decodes `0x00f0` frames in a wire capture and prints per-call shape, chain/count, delays and step fields (`--kind 0d` for image frames, `--stats` to aggregate); used to compare the per-call alignment with a dd.exe balloon capture. |
| `tools/scripts/at_rev.py` | Builds any revision once into `.worktrees/` and prints (or runs a command with) its binary, for before/after comparisons. |
| `tools/scripts/dead_code.py` | Splits compiler warnings into dead code (delete) and code only tests use (`#[cfg(test)]`). |
| `tools/scripts/checkout.py` | `sibling("tgstation")`: the repositories next to the main checkout, also from a git worktree. |
| `tools/scripts/resolve_conflicts.py` | Resolves a file's merge-conflict hunks by choosing `ours`/`theirs`/`both` per hunk, in order (read the hunks first). |
| `tools/scripts/replace.py` | Exact-text multi-file edits from a JSON spec, all or nothing, line endings kept. |
| `tools/cargo.ps1` | cargo for Windows PowerShell 5.1 with the real exit code (5.1 reports stderr output as failure). |
| `tools/scripts/session_timing.py`, `session_friction.py` | Where a Claude Code session's time went; which tool calls failed and why. |
| `tools/scripts/dmref.py` | Looks up the DM reference. |
| `byond-dmb.exe game.dmb --auto --quiet --exec N --exec-list` | Runs a proc and prints its returned list as `EXEC-LIST` JSON rows with rendered keys, associated values and tags. Useful for inspecting production Spawn type lists without starting a client. |
| `--exec-seq-until PREFIX` | After `--exec-seq`, repeats its final read proc until its rendered result starts with PREFIX. Bounded to 1,000 extra polls and ten seconds. Used to wait for background-loop completion before comparing the complete oracle result. |
| `tools/scripts/dmb_rewrite.py` | Rewrites a `.dmb` into another GEN / min-compatibility layout (514, 515, class compat 468..516), lossless or refused; `--show` prints the version-gated fields. Used by `run_diff.ps1 -DmbRewrite` and `tools/scripts/dmb_versions.py`. |
| `tools/scripts/dmb_check.py` | Independent Python walk of a large-id 516 `.dmb` (all sections, with asserts), `--class PATH` field dump, `--string ID` string-table entry (the engine's fixed string ids, e.g. 5 = `Login`), `--exe` cross-check of `byond-dmb`'s section offsets. Checks `docs/dmb-format.md`. |
| `tools/scripts/savdump.py` | Decodes a `.sav` savefile block by block: header, nodes, unscrambled names and value bytes (`docs/savefile-format.md`). |
| `tools/scripts/show_oracle.py PROBE [--fail [--words]]` | A probe's oracle one check at a time; `--fail` puts rustyond's value beside it and `--words` prints only the differing words of long `name=value` lines. |

## Regression checks without DreamDaemon

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tests/probes_diff/run_diff.ps1 -OfflineOracle -Build release -Quiet
```

This compiles probes and executes Rust procs against matching cached native output.
It never generates fresh DreamDaemon oracles. A missing/stale cache is a failing
`CACHE_MISS`, not a pass or N/A; refresh it later with a normal authorized run.
`tests/probes_diff/check_offline_guard.ps1` tests the launch/deletion guard.

## /tg/station test builds

/tg/station has compile flags for testing, documented in `../tgstation/tools/build/build_flags.jsonc` (the same file drives its VS Code build tasks). `tools/scripts/build_tg.py <preset>` builds one beside the normal `.dmb`; boot it with `watch_boot.py --dmb ../tgstation/tgstation.<preset>.dmb` or serve it with `serve.py --dmb ...`.

None of TG's flags compiles code out: every subsystem initializes in every preset. They only choose which maps load (`SSmapping`), and the map decides what there is to run.

- `LOW_MEMORY`: Runtime Station (`FORCE_MAP="runtimestation"`), `SKIP_LAVALAND`, `SKIP_SPACE_LEVELS`. A small real station: APCs, an SMES and RTG, lights, air alarms, pipes, airlocks, computers. MC init in about 21 s on rustyond (354k objects; the full station: about 105 s, 1.37M). Use it for TG boots while iterating and for live-client checks of TG behaviour (verbs, HUD, chat, tgui, lighting, power).
- `ABSOLUTE_MINIMUM`: `runtimestation_minimal`, a 3 KB patch of space with one area, plus `MINIMAL_CENTCOM`, the two skips and `AUTOSTART_GAME` (no lobby). The station subsystems have almost nothing to process, and it boots no faster than `LOW_MEMORY` (about 20 s), so it is only worth it for checks that need no station at all.
- The full station (`tgstation.dmb`, `watch_boot.py` with no `--dmb`) is still the check before merging: it also loads Lavaland, space ruins (`seedRuins` template placement) and away missions, and at 1.37M objects it is where per-tick whole-world costs show.
- `TESTING`, `TESTING_LOW_MEMORY`, `MAP_TESTING`: TG's debug builds (`testing()` output, timer debug, live reference tracking).
- Single flags with `-D`, for example `-D UNIT_TESTS` (run TG's unit tests and shut down) or `-D REFERENCE_TRACKING_STANDARD`.

A client connecting from localhost gets TG's `!localhost!` admin rank (`ENABLE_LOCALHOST_RANK` in `config/config.txt`), so it sees admin verbs and context-menu entries that a remote player doesn't. Check player-facing behaviour with that in mind.

## Runtime switches (environment variables)
## Runtime switches (environment variables)

Set to any value to enable unless noted.

| Variable | Effect |
|---|---|
| `RUSTYOND_REGION_PROFILE` | Output path for the region and fault profiler described below. Optional `RUSTYOND_REGION_BEGIN` and `RUSTYOND_REGION_END` select DM proc paths that open and close the sample. |
| `RUSTYOND_NATIVE_SAMPLE_PROC` | Exact DMB proc path. Each executed slice of this proc writes a UTC start in microseconds, elapsed microseconds and return kind to stderr. Use these windows to select native CPU samples, including calls nested inside the proc. |
| `RUSTYOND_NATIVE_SAMPLES` | Output TSV for a 1 kHz wall-clock stack sample of the VM worker, including waits. Requires a Windows x64 MSVC release built with `--features native-sampling`. Set `CARGO_PROFILE_RELEASE_DEBUG=line-tables-only` when building and keep the matching PDB and EXE. Run `tools/scripts/native_symbols.py` to resolve addresses offline and `tools/scripts/native_round.py` to join stacks to loaded-round ticks and initialization. The trace includes world time, the master initialization interval and the measured cost of each suspension. |
| `RUSTYOND_PROFILE` | Per-proc inclusive (`[prof]`), self (`[proself]`) and root-action (`[proaction]`) time, plus per-opcode time (`[profop]`, `[proftarget]`), with totals and percentages. Printed every `RUSTYOND_PROFILE_EVERY` seconds (default 30) for the interval just ended, and at the end of a headless run even when MC initialization times out. Roughly doubles run time. |
| `RUSTYOND_PROFILE_PROCS` | Like `RUSTYOND_PROFILE` but skips the per-opcode timer: proc/action timing only, lower overhead. |
| `RUSTYOND_ROUND_PROFILE=<path>` | Write NDJSON with every executed DM proc's entry count, resume count and exclusive wall microseconds, including scalar fast returns. Empty DM marker calls `/proc/rdprof_begin_sample` and `/proc/rdprof_end_sample` flush the setup and workload intervals. Normal exit flushes the remaining interval. Signal rows give attempted registration, unregistration and dispatch by caller source location and signal, counting each list element separately. |
| `RUSTYOND_PROFILE_OPS` | Adds the per-opcode timer when `RUSTYOND_PROFILE_PROCS` is set. |
| `RUSTYOND_SIGNAL_FAST=1` | Fuse validated Voidcrew instruction sequences for ordinary singleton signal recipients and scalar registration arguments. All signal table mutations and callbacks execute in DM. The round profile reports cumulative dispatch and registration admissions at each phase boundary. |
| `RUSTYOND_CAPTURE_FLAG` | [Live round profiler](PROFILER.md) with sampled DM call trees, serve timings, optional game-flow trace, and a local HTML report. |
| `RUSTYOND_MEM_UNLOAD_INTERVAL` | Emit a `[mem-detail]` census after every N completed unload collections. The request includes the collection count and UTC Unix milliseconds for alignment with process and flight samples. Zero disables this option. A census includes per-class live counts, VM and wire animation capacity, unlinked image holders, and per-connection cache capacity. |
| `RUSTYOND_MEM_REQUEST` | Path to a JSON request file. Create or atomically replace it with a distinct JSON value (for example `{"seq":1,"tag":"post-build"}`). Each new value emits one `[mem-detail]` JSON line on stderr at a serve or headless tick boundary. The line echoes the request. Leave the file in place and wait for that line before issuing another request. |
| `RUSTYOND_MEM_ALLOCATOR` | Add mimalloc reservation, commit and purge counters to each memory census. Windows also reports the native process heap separately. A diagnostic build with `MI_STAT=1` in the allocator compiler flags adds normal block allocation counts. On Windows MSVC use `CXXFLAGS=/DMI_STAT=1` for the mimalloc crate. |
| `RUSTYOND_MEM_LOG` | Initial and 15-second `[mem]` / `[mem-detail]` samples: live/dead IDs, reserved tables, list payloads, strings, unique pixels, caches, refcount queues and RSS/private bytes. Header estimates exclude some container/allocator overhead. |
| `RUSTYOND_ICON_CACHE_MIB` | Estimated decoded-icon LRU retention budget in MiB (default 64; 0 disables strong retention). Live values and stable resource bytes are separate owners. |
| `RUSTYOND_BOOT_REPORT=1` | Print the boot table of native paths that check the game's shape (feature, state, reason) also on non-boot runs. Boot runs always print it on stderr, then one line per later switch-off or per-type fallback, and a `native paths at end` summary line with the refcount underflow count. |
| `RUSTYOND_STRICT_GAME=1` | Turn every native path that is off because the game changed (a reviewed proc body, base proc or var name no longer matches) into a failure: at boot before `/world/New`, later when it switches off. Exit code 3, one `strict game check failed: <feature>: <mismatch>` line each. Also makes any reference count underflow fatal. Off by default; bench and unit-test worlds should set it. |
| `RUSTYOND_LARGE_GC` | Large-world collection mode. `on` (default) runs the tick collector. `off` uses the legacy policy. `guard` checks automatic releases against independent reachability and terminates on a reachable candidate or count underflow. |
| `RUSTYOND_TEST_GC_THRESHOLD` | Test-only combined object/list ID threshold for `on` and `guard` (normally 200,000). Use 0 to exercise small probe worlds through the tick collector. |
| `RUSTYOND_TEST_GC_BATCH` | Test-only candidate limit per tick (normally 131,072). Set 128 in the gcowners partial-drain probe. |
| `RUSTYOND_REFCOUNT_COLLAPSE` | `1` enables the legacy eager settler on large worlds in `off` mode. `on` and `guard` select the scheduler collector independently. |
| `RUSTYOND_REFCOUNT_COLLAPSE_LOG_LIMIT` | Maximum `[refcount-collapse]` reclamation lines (default 50). |
| `RUSTYOND_REFCOUNT_GUARD`, `RUSTYOND_REFCOUNT_GUARD_LOG`, `RUSTYOND_REFCOUNT_GUARD_STATS` | Reachability safety net for collapse: skip reachable candidates, and log or time the walk. |
| `RUSTYOND_REFCOUNT_SETTLE_STATS` | `[refcount-settle]` queue counters: pops, stale entries, root-held deferrals, candidates and kills. |
| `RUSTYOND_REFCOUNT_EXIT_THRESHOLD` | Minimum queued zero transitions before a large world settles on proc exit (default 4096). `0` disables proc-exit settling; explicit `refcount()`/`del` safe points still settle. |
| `RUSTYOND_REFCOUNT_AUDIT`, `RUSTYOND_REFCOUNT_AUDIT_EVERY`, `RUSTYOND_REFCOUNT_WATCH`, `RUSTYOND_REFCOUNT_HOLDERS` | Compare maintained counts with the old walk, watch one id, or dump holders of an id or class path. Add `@<first_tick>` to the holder selector to inspect a later queue stage and the incoming edges to up to four object holders. |
| `RUSTYOND_UI_EVENTS=1` | Per-link browser delivery, held frames, socket write offsets, resource declarations and pulls, and Topic sizes and game dispatch results. A queued browser item has been written when the link's written counter reaches its end offset. |
| `RUSTYOND_UI_PUBLIC_NAMES` | Optional UTF-8 file containing one public asset or control name per line. The UI event trace prints exact matches and labels other names `other`. Resource ordinals can still be correlated. |
| `RUSTYOND_WIRE_LOG` | Network logging by category, a comma list: `net` (frames, per-client events), `ui` (outbound browse/output/winset, topics, verbs, mouse), `map` (every map, journal and visual mutation; millions of lines on a TG boot), `hud` (every 500 per-client HUD refreshes: mean fingerprint and rebuild time, skips). `all` turns on all three; any other value (`1`) means `net,ui`. Client lifecycle lines (`[client]` New/Login/Logout) are `net`. |
| `RUSTYOND_LINK_TRACE=<folder>` | One timeline file per connection (`link-<time>-<pid>-<connection>.log`), one line per event with a UTC time in microseconds: map and interface frames as they are queued, held and written, with numbers only (no names or text). For the map view it records each `0x003e` (`bounds world= window= view= inner= margin=`), each view sync point (`views tick= time= map_tick=`), every view sync that differs from what was sent or announced (`resync want= sent= told= bounds_changed=`; `told` is the view of the link's last `0x003e`), what forgot the sent view (`self_change`, `mob_bind`, `snapshot_replaced`), and where a client's reply resumed its proc (`replies_between_ticks`, which is followed by its own view sync, or `replies_after_views`, at the end of a tick's map pass, whose changes wait for the next tick's sync). For appearances it records each `0x0073` (`appearance_dropped ids= lacking=`), each `0x000c`/`0x0023` (`appearance_request ids=`), each appearance sent while the client lacks one of its members (`look_sent_fault id= member= why=dropped|unsent`: that body arrives incomplete), the answer to a client's report where the map on its screen needs something it now lacks (`looks_repaired looks= cells= bytes=`: that many cells of its map cache named a turf appearance counted as not held whole and were named again, after that many bodies; with the repair switched off by `RUSTYOND_DEBUG_MISSED_LOOKS=stock`, `looks_unrepaired looks=0 cells=`: the cells, left as DD leaves them; with `RUSTYOND_DEBUG_MISSED_LOOKS_DELAY_MS`, `looks_repair_held looks=0 cells=` when the report arrives and `looks_repaired` when the held answer goes), before a map frame that names turf appearances the client holds without something they list (`looks_again turfs=`: that many were sent again whole), and after every naming of map cells (`looks_named cells= members= faults=`) each turf appearance or overlay the client cannot draw as the engine has it (`look_fault cell= turf_appearance= member= why=`: `dropped` by the client and not sent again, `unsent`, or `outdated`, sent with another body); the check uses the frames sent, not the link's own record of them. A relative folder is relative to the world's directory. |
| `RUSTYOND_LINK_TRACE_LOOKS=1` | With `RUSTYOND_LINK_TRACE`: also one line per appearance sent (`look id= icon= state= dir= layer= plane= pixel= members=`; `state` is the FNV-1a hash of the state name) the ids of each `0x0073` and request (`appearance_dropped_ids`, `appearance_request_ids`) and, on each `looks_named`, the turf appearance of every cell named (`named=x,y,z:id`). Several megabytes per client on a busy map. |
| `RUSTYOND_DEBUG_DROP_DELAY_MS=<ms>` | Apply each client `0x0073` (appearances dropped) only that long after it arrives, so the engine keeps naming appearances the client has freed. Makes the brief crossing of such a report with a map burst last long enough to watch what the client does (`appearance_dropped_applied ids=` in the link trace marks the late application). Debug only: it changes what clients are sent. |
| `RUSTYOND_DEBUG_MISSED_LOOKS=stock\|resend` | What the engine does for a client that has dropped an appearance (`0x0073`) which the turf of a map cell needs: the turf's own appearance, or one that it lists as an overlay or underlay. DreamSeeker can go on drawing such a turf without the overlay (it had dropped the overlay before it read the turf appearance, and reports that only afterwards), and DD, which sends an appearance only when the client lacks that appearance itself, never corrects it. Unset, the engine keeps to one rule: no cell of a client's map names a turf appearance that the client is counted as not holding whole. (1) After each report, at the next map tick, every cell of the client's map cache that breaks the rule gets its turf appearance again, after what it lists that is not held, and is named again with `0x00f1` (`looks_repaired`); what an answer has sent counts as held until the next map frame sent for another reason, so a report that crossed the answer on the wire is not answered twice, while a later report of something else is. (2) Before a map frame names a turf whose appearance the client holds while one it lists is counted as dropped, what is not held goes out again, then the turf's appearance (`looks_again turfs=`). `resend`: (1) without naming the cells. `stock`: nothing in either case, which is DD's rule (`tests/probes_net/check_dropped_members.py`); the link trace then lists the cells that break the rule (`looks_unrepaired`). Debug only: for watching what a client draws under each rule with one build. |
| `RUSTYOND_DEBUG_MISSED_LOOKS_DELAY_MS=<ms>` | Answer a report (case 1 above) only that long after it arrives (`looks_repair_held cells=` in the link trace when the report arrives, `looks_repaired` when the answer goes, worked out then). A real client standing still can then be pictured drawing turfs without the overlay and, a few seconds later on the same visit, drawing them whole. Debug only. |
| `RUSTYOND_TGUI_WINDOWS=1` | After a pooled tgui window sends a ready, visible, ping or close Topic, print each slot's status, lock, membership in `SStgui.all_uis` and initialization flag. Rows identify the connection and originating slot by number. |
| `RUSTYOND_WIRE_LOG_SECRETS=1` or `--wire-log-secrets` | Include login and Topic bodies in wire tracing. By default these frames show their length. |
| `--allow-debug-on-public` | Permit `RUSTYOND_WIRE_LOG` or `RUSTYOND_MAP_CAPTURE` when listening on a non-loopback address. |
| `--isbanned-error <mode>` | Use `deny` or `allow` for an uncaught error in the host's ban check. Public listeners default to denial. Loopback uses DreamDaemon's ordinary return value. |
| `DM_DEBUG_LAYOUT` | DMB layout parsing: offsets, view size, icon size, map format. |
| `DM_DEBUG_CLS` | Class table discovery when the layout walk fails. |
| `DM_DUMP_CLASS=/obj/x,/mob/y` | Print those classes' entry fields (text, desc, maptext, flags word, mob vision), raw entry bytes, and their overrides, var_list and builtin-overrides lists with names and values. Works on small- and large-id files; diff two one-override compiles with it to place a field. |
| `DM_DEBUG_INIT`, `DM_DEBUG_VAS`, `DM_DEBUG_SUB`, `DM_DEBUG_TOPIC` | Boot-time initializer, var-assignment, subsystem and topic tracing (see their call sites in `src/main.rs`). |
| `DM_DEBUG_ANIMATE` | Each `animate()` argument list as the opcode receives it, and the step it recorded (`src/runtime/animate.rs`). |
| `DM_DEBUG_MI`, `DM_DEBUG_NEW`, `DM_DEBUG_CALLEXT`, `DM_DEBUG_PARENT`, `DM_DEBUG_LEN`, `DM_DEBUG_STAGE`, `DM_DEBUG_ISIN`, `DM_DEBUG_ASSIGN`, `DM_DEBUG_DYN`, `DM_DEBUG_SOUND` | VM tracing for MC init frames, `new`, `call_ext`, `..()`, `len`, boot stages, `in`, assignments, dynamic strings and sounds (`DebugFlags` in `src/runtime/state.rs`). |

When a question needs new tracing, add it behind one of these (or a new `DM_DEBUG_*`
in `DebugFlags`, listed here) rather than as temporary `eprintln!` lines that get
deleted afterwards.

## Profiling region ownership

Set `RUSTYOND_REGION_PROFILE` to a writable TSV path and run a release world normally. Use a new path per run. To limit the measurement to gameplay, set the optional begin and end variables to the full DMB paths of two distinct marker procs. The profiler observes entry to those procs. The TSV flushes each tick and at the end marker.

```powershell
$env:RUSTYOND_REGION_PROFILE = "$PWD/round.tsv"
$env:RUSTYOND_REGION_BEGIN = '/proc/rdprof_begin_sample'
$env:RUSTYOND_REGION_END = '/proc/rdprof_end_sample'
# Run the world, then summarize the trace.
python tools/scripts/region_report.py round.tsv --output regions.md --ticks-out regions.csv --threads 1 2 4 8 16
```

The trace includes z and a finer physical region. A game can register inclusive rectangles before capture by calling `/proc/rdprof_region_rect(id,z,low_x,low_y,high_x,high_y)` with positive numeric IDs. Later rectangles take precedence on overlaps. Unregistered ground on a registered map shares its z-level's remainder. Without rectangles the finer key is the containing area's instance ID within each z. Nested objects inherit the containing turf. Nonspatial datums are global. An area object itself uses its cached representative turf coordinate. A shared area may therefore have a different home from a turf it contains.

The VM measures awake `fire`, `process`, `Life`, callback, verb and `Topic` invocations, and groups other DM under its outermost caller. A nested work unit pauses its parent clock. The first foreign read and first foreign or global write are retained separately for each partition. Class fields, global slots, recognized list owners and selected spatial builtins supply fault sites. Raw `U` records reference the `S` site dictionary. `T` closes a tick, `B` describes a rectangle and `M` marks a capture boundary.

Nonspatial work and unassigned scheduler time remain serial in both speedup models. The report gives busy-time shares, exclusive first-fault charges, region loads and per-tick scheduling bounds. Native side effects, foreign library internals, and unobserved list aliases can escape attribution. Wall-clock instrumentation can change DM tick-budget decisions. With the environment variable unset, the runtime skips profile allocation, lookup, timing and output.

The focused fixture in `tests/region_profile` checks a clean object, a read across two sites on the same z-level, a read and write across z-levels, and an alias of a subsystem list. Compile `regions.dme`, run the resulting DMB with `--auto --quiet --boot --serve 4` and only `RUSTYOND_REGION_PROFILE` set, then run `python tests/region_profile/check.py <trace.tsv>`.
