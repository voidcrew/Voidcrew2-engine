# Testing: CLI, probes, traps

House rule: **real BYOND is the oracle.** A semantic change starts as a small probe run
under `dd.exe` and under rustyond, and the differential suite stays at 0 FAIL. The build
and test commands, and what results to expect, are in `AGENTS.md`; the tools are in
`docs/DEBUGGING.md`.

## Voidcrew merge verification on Windows

From the candidate source checkout, run the following command with Python 3.11 or newer.
Supply an existing release executable, the pinned base executable, a compiled Voidcrew fixture,
the shared `rdheavy/heavy.py` gate, your assigned owner and a free assigned port. Choose a
new output directory for each run. The following command uses PowerShell variables for those inputs.

```powershell
python -B tools/vc/verify.py --candidate target/release/byond-dmb.exe --base $baseExe --fixture $fixtureDir --gate $heavyPy --owner $owner --port $port --out $newRunDir
```

The verifier runs release unit tests **from the checkout** and uses the supplied candidate
binary for every runtime check. Build that executable from the same sources first.
Cargo uses the offline dependency cache and this checkout's target directory. Cargo, tests
and DM compiles use the cargo gate. Bridge, jobs, planet_v2, level, varbind, the serial differential
suite and the three microbenchmarks use the probe gate. Each game boot gets its own world
lease. Processes run hidden, and interruption terminates the verifier's process tree.

- Both engines run the full suite from the same directory using identical compiled packs.
  The base takes fresh DD oracles for missing or stale entries. The candidate requires the
  same cached oracles. Optionally supply `--oracle-cache <tests/probes_diff>` to seed matching
  keys from another checkout. Every run refreshes the entire path-sensitive savefileedge
  oracle locally, including T19 and T41. The prepare markers for the engine-only
  packs and the optional i686 byondapi prerequisite are reported as skips.
- `--boots N` selects alternating base/candidate pairs, five by default and at least three.
  Under the fixture lease the verifier restores a private writable copy and disables the
  fixture's hub, TTS endpoint and initialization notification settings. Both builds use the
  same pre-read resource archive, a 6,144 MiB limit and a 240-second engine deadline.
  Wall seconds end at the engine's Master-ready event. CPU seconds sum kernel and user
  process times through exit. Peak RSS is the Windows peak working set in MiB.
- The table shows medians with observed minimum and maximum. A median wall or RSS increase
  over 3% fails G0. CPU and the three standalone benchmark timings are diagnostic. The
  benchmarks run one warmup and ten measured pairs in alternating order. Every execution
  of `/proc/bench` must return the numeric checksum 100.
- A full run exits zero when unit and engine checks pass, every matched differential row
  agrees, the workloads complete and the timing gates pass. Existing value mismatches
  shared by both engines are counted. Changed values, verdicts, notes or labels, missing
  coverage and infrastructure errors fail verification. `summary.json` contains the table,
  `differences.json` the row changes, and the other JSON and log files the measurements
  and per-stage evidence. Keep the output directory private.
- For diagnosis, e.g. `--stages boots` or `--stages diff micro`, only the selected stages
  contribute to the exit code. Run one verifier per checkout so the two engines share a
  stable set of probe fixtures.

## Runtime command line

`target\release\byond-dmb.exe <world>.dmb [flags]`:

| Flag | Meaning |
|---|---|
| `--auto` | Parse the DMB layout automatically and print its tables and proc list (`proc[i] path=...`) |
| `--quiet` / `--verbose` | Less / more output |
| `--exec N` (`--args a,b,...`), `--exec-seq i,j,...` | Run proc index N (or several in order) directly, then exit; for map-less probe DMBs. These run trusted unless `-safe` is given |
| `-trusted`, `-safe`, `-ultrasafe` | dd.exe's security levels (what `shell()` may do). Default safe, except under `--exec`/`--exec-seq` |
| `-params TEXT` | Populate `world.params` with URL-encoded launch parameters before global initialization. |
| `--boot` | Run the global initializer and `/world/New` |
| `--serve N` | Run the scheduler for N ticks after boot |
| `--until-mc N` | Keep serving until the Master controller finishes initializing, or tick N |
| `--listen ADDR` | Serve DreamSeeker on `ADDR` (e.g. `127.0.0.1:25567`); DM ticks run continuously while serving (`--ticks` is accepted and ignored) |
| `--skin F`, `--rsc F`, `--asset F` | Extra skin, resource archive or asset files to serve |
| `--disasm N` | Disassemble proc index N (with `--auto --quiet`) |
| `--error-sites` | `ERROR-SITE {json}` lines per distinct runtime-error site at the end of the run |
| `--boot-progress` | `BOOT-PROGRESS {json}` milestones with VM and memory counters |
| `--boot-max-rss-mib M`, `--boot-wall-limit S` | Memory and wall-time guards |
| `--boot-audit` | Audit frames and errors during boot and serve |
| `--audit-queue t1,t2,...` | Print the scheduler queue at those ticks (needs `--boot`) |
| `--headless-round N`, `--round-sim N` | Drive a headless round (setup tick limit N) / run N round ticks; used by `tests/probes_round` |
| `--lenient` | Keep going past errors (diagnostic only, never the real path) |
| `--diagnose-skip-ship-loader` | Voidcrew diagnostic: skip the ship loader during boot |

## Writing a probe

```
python tools/scripts/new_probe.py <name> "what it checks"
powershell.exe -NoProfile -ExecutionPolicy Bypass -File tests/probes_diff/run_diff.ps1 -Probe <name>
```

The probe's `.dme` includes `tests/probes_diff/_shared/oracle.dm`, which writes the oracle
from every `/proc/tN` under dd.exe; add a check by adding a `tN` proc. `run_diff.ps1`
compiles it, takes the dd.exe oracle, runs rustyond and compares. Its last line is
`SUMMARY: checks=… PASS=… FAIL=… N-A=… OTHER=…`; the per-check table is the generated
`results.tsv` (`pack / case / status / oracle / ours`). Commit only the sources.

### Older DMB versions

dm.exe 516 is the only compiler here, but dd.exe 516 loads worlds built by 514 and 515.
`run_diff.ps1 -DmbRewrite "<GEN> <LHS> [<RHS>]"` rewrites each compiled probe world with
`tools/scripts/dmb_rewrite.py` into that version's layout (refusing, as a `REWRITE_SKIP`
row, when a field has no lossless place) and runs both dd.exe and rustyond on it.
`python tools/scripts/dmb_versions.py -Probe a,b` runs every layout-changing spec in turn.
`cargo test` also walks every `.dmb` it finds (probe builds, ../tgstation, `.corpora`,
which holds real GEN 495 worlds) and checks each walk ends exactly at the cache table.

A probe that needs other build output first ships `prepare.ps1` in its folder; the harness
runs it before compiling. Exit code 1 counts as a compile error; exit code 2 means an
optional prerequisite is missing, and the probe is reported `SKIPPED` with the script's
last line (not a failure). The `byondapi` probe uses it to build its test library twice
(`lib/`, i686 for the 32-bit dd.exe as `byondapi_test.dll`, x86_64 for rustyond as
`byondapi_test64.dll`) when either DLL is older than the library's sources. That needs
`rustup target add i686-pc-windows-msvc`; without it the probe is skipped.

Checks that sleep (the byondapi await and worker-thread checks) are listed in
`run_diff.ps1`'s `$seqSpecs`: rustyond runs them as a start proc, a few `aw_tick` procs
(one tick each) and a read proc, since `--exec` does not wait for a sleeping proc.

## Probe traps

- **ASCII only.** `dm.exe` rejects non-ASCII UTF-8 (Cyrillic, for example) in a `.dme`.
- **Print the shape, not just the value.** Return `isnull/istext/isnum/islist/ispath/length`
  as well as `"[x]"`, so a mismatch says what differs.
- **A movement or map probe needs its `.dmm`.** Without a map every `locate()` is null and
  `null == null` passes.
- **Never print the wall clock.** An oracle is cached by source hash (`-ReuseOracle`), so a
  check that returns today's date or hour fails tomorrow. Compare against the same run
  instead (`time2text(v) == time2text(world.realtime + offset)`, `hour == realtime's UTC
  hour`) and return the comparison, or use a fixed time value.
- **Typed vars for `.len`.** `.len` on an untyped var doesn't compile; use `length(x)` or
  `var/list/L`.
- **Fix the probe's compile errors first.** Don't debug the runtime against a probe dd.exe
  can't compile.
- **Disassemble when semantics are unclear.** `--auto --quiet --disasm <idx>` prints the
  opcode stream; `docs/dmasm-spec.md` has the stack effects.
- **The harness runs `target/<build>/byond-dmb.exe` and never builds it.** Build first.
