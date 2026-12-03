# Parity gap inventory

Keep source-confirmed incomplete behavior separate from observed mismatches and
untested cases. A green corpus is regression evidence, not complete engine coverage.
This index is generic to rustyond; game-specific investigations belong outside git.

## Source-confirmed incomplete behavior (reviewed 2026-11-28)

| Area | Current implementation | Owning source |
|---|---|---|
| Built-in profiling | Per-proc timers and aggregate SendMaps reports are available. Native overhead, elapsed real time across sleeps and sendmaps subcategories remain incomplete. | `src/runtime/world_profile.rs` |
| Automatic walking | The scheduler drives tile movement through Move. Pixel speed, vector walking and exact timing across map conditions remain incomplete. | `src/runtime/walk.rs` |
| World reboot | The VM reloads its DMB and admitted headless clients rejoin on the same socket. Matching the stock client handshake across reboot remains unverified. | `src/main.rs`, `src/net/server.rs` |
| Configured bans | The default verdict reads persistent game-local ban records. BYOND host-wide bans, sticky learning and expiry remain incomplete. | `src/runtime/world_config.rs` |
| JSON decoder | Strict, comment-enabled and permissive decoding share a parser. Exact native nesting limits and malformed Unicode diagnostics remain unverified. | `src/runtime/json.rs` |
| Dynamic text-control byte operations | Non-interned control-bearing strings still use the internal UTF-8 representation in some byte operations. SQLite T35 deliberately checks round trips rather than byte length/text2ascii; passing it does not establish byte-string completeness. | `src/runtime/execute.rs`, text length branch; `tests/probes_diff/dbsqlite/dbsqlite.dm`, T35 |

Other entries in [Runtime status](RUNTIME-STATUS.md#known-gaps) and
[Network TODO](NETWORK-TODO.md) remain leads until their owning code is rechecked.
Do not promote an old symptom, a TODO comment, or an untested wire branch to a
confirmed current bug. In particular, the network document contains historical
follow-ups that later commits may already cover.

## Refresh test evidence in one report

Run a release build and the two suites, then collect their generated TSV files:

```powershell
.\tools\cargo.ps1 build --release
powershell -NoProfile -ExecutionPolicy Bypass -File tests/probes_diff/run_diff.ps1 -Build release -ReuseOracle -Quiet
python tests/opendream/run_od.py -j 4
python tools/scripts/parity_inventory.py
```

The report defaults to ignored `logs/parity/inventory.md`. It lists failure cases
and counts N/A/compile/flag exclusions separately. It checks timestamps against the
release executable and records the checkout revision and dirty state. These checks
detect some stale inputs; they cannot prove which build generated a copied result.
Use full-suite outputs: a focused differential run overwrites `results.tsv` with
only that subset. `--diff-results` and `--od-results` accept preserved snapshots.
Generated reports and native output must stay out of commits.

## Corpus mismatches resolved (release, 2026-11-28)

The full differential suite now passes 2,485 checks with 57 exclusions and no failures.
The OpenDream corpus gives 476 PASS, no mismatches, 1 NA_ORACLE,
47 SKIP_COMPILE and 169 SKIP_FLAG. The three former failures reproduced on the saved
`8981e2a` baseline and are now resolved with source-derived fixes and native regression cases:

| Check | Observed difference | State |
|---|---|---|
| `Builtins/caller.dm` | GC root enumeration sorted frame addresses, losing invocation order. | Fixed with separate ordered traversal and resumed-parent registration; `corevalues` T20-T22. |
| `Text/StringInterpolation7.dm` | Article rendering stripped proper/improper controls from the DM value. | Fixed; `textmacroleak` T17-T20 compare values before output strips controls. |
| `Text/StringInterpolation8.dm` | Atom name formatting dropped controls and interning distinguished the decoded controls from their compiled bytes. | Fixed; unrelated invalid UTF-8 is still distinct. |

Matching the corpus means matching DD's first assertion failure too; the two interpolation
assertions still fail under DD. Their error outcomes now agree, and the new direct
value checks confirm the behavior beyond those stopped assertions.

## Live animation and area publication (2026-11-29)

The live animation fixture now covers explicit-target continuation after another
object's call, parallel chains, three pixel endpoint cases, the main-tick clock,
and instant image animation between ticks. On the available release, the first six
checks match DD; the seventh outside-tick image check passes on DD and still fails
on rustyond at `bf5ec24`. This was fixed by `2e2c884`: image animations publish
between ticks without draining deferred atom updates. Fresh hidden-client release
validation on 2026-12-01 passes all seven checks on both engines. Expectations
remain intact.

The generic area-transfer fixture covers newly allocated areas, later area appearance
changes, repeated turf transfers and transfers after grid growth. Its wire checker
requires native cell-refresh area bindings, not merely matching final VM loc values.
The tested candidate matched three 160,000-pixel scenes; the saved old release lacked
those bindings and differed at 5,940 pixels in the strengthened fixture. The shared
input skin and fixture sources are tracked; captures remain ignored.

No expectation was weakened or case suppressed. The live runner and corpus runner accept `--exe PATH` to repeat
checks against a saved baseline without swapping the active release executable.

## What the tests still cannot establish

- A matching error is N/A rather than a successful behavior check. Compile and
  flag skips leave those cases uncovered.
- Corpus failures can include intentional compatibility policy differences;
  inspect the test and engine source before deciding to change runtime behavior.
- Live publication, visual state and input-to-frame latency require the hidden
  client regressions and a release round capture. Proc return values alone cannot
  validate them.
- Refcount root completeness and native-holder invalidation require a source
  audit alongside lifecycle regressions. Faster enumeration does not establish
  correctness of every root category.
