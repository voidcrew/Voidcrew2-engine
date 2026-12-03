# BYOND coverage inventory

Run the inventory from the engine checkout with Python 3.11 or newer. Supply the game source checkout, its installed BYOND reference, the engine binary (for bulk differential fixtures), and an output directory.

## Regenerate everything in one command

Run through the local `fixture` gate (loopback ports 29920-29959, no clients):

```powershell
py -3.11 -B C:/Users/you/code/tg-tools/rdheavy/heavy.py run fixture --owner <you> -- py -3.11 -B tools/vc/coverage/generate.py --game $game --ref $refHtml --dmb $gameDmb --fixture-cache $probeCache --run-fixtures --engine $engineExe --baseline $priorMatrix --out $output
```

To regenerate statically from an existing `fixture_results.json` without running DreamDaemon:

```powershell
py -3.11 -B tools/vc/coverage/generate.py --game $game --ref $refHtml --dmb $gameDmb --fixture-cache $probeCache --fixture-results $resultsJson --baseline $priorMatrix --out $output
```

`$probeCache` points to an existing `tests/probes_diff` directory with compiled packs and matching source inputs (defaulting to this checkout's probe directory). `--run-fixtures` invokes `tools/vc/coverage/run_fixtures.py` against all passing coverage regression packs (`tests/probes_diff/cov_*`) and gap-proving coverage packs (`tests/probes_diff/_coverage/gap_*`) in a temporary build directory, comparing stock `dd.exe` against `$engineExe` and writing sanitized per-row verdicts into `$output/fixture_results.json` (never touching git-tracked files or saving raw `dd.exe` output).

Open `gaps.md` for ranked game-used gaps, newly discovered gaps since the baseline (with one-line player impacts for the top 40), and client-only rows with their smallest DreamSeeker checks. `matrix.tsv` contains the full inventory with engine, tested differential verdict, game, observer, and `client_check` columns. `report.md` gives the per-category denominator, before-vs-after breakdown, input revisions, validation results, and unresolved inputs.

## Reading the matrix

- A reference row identifies an installed help anchor. Instruction ids use the opcode number. Packet ids include direction because the same number can mean different things on the two links. Game-specific call forms identify the API and its normalized argument expressions.
- Engine statuses strictly follow the "a name match is not implementation" rule:
  - `implemented`: verified executable dispatcher, VM operation, wire publisher, or compile-time `dm.exe` lowering whose DMB artifacts the runtime honors, with no identified server-side defect or failing differential check.
  - `partial`: executable path exists alongside a verified source defect or a failing differential check (`FAIL` / `OURS_ERR` / `OURS_UNIMPL`) against stock DreamDaemon.
  - `name only`: symbol appears in a var/proc table or default initializer with no production consumer or effect.
  - `absent`: reaches the unimplemented-opcode fallback or is omitted from built-in var/proc handling altogether.
  - `needs a client`: client-only feature (skin parameter/element/group/control/macro/command, client-local dot command, browser JS bridge API, or DM/browser interface call form without a server-side defect) passed opaquely by the server; `engine_evidence` points to the server transport anchor and `client_check` names the smallest DreamSeeker check that settles it.
- Game counts measure source sites. Compound edits such as `client.screen += button` count as both a read and a write. Type defaults are separate. Opcode rows use compiled instruction counts, with the entire binary and source-attributed subset in separate columns.
- `test_verdict` (`pass`, `fail`, `mixed`) distinguishes executed differential fixture runs (`diff PASS`, `diff FAIL`, `diff OURS_ERR`, `diff OURS_UNIMPL`) from static source-level exercise links.
- Player observations belong to their specific interaction. For example, transmitting a browser document, keeping two independent windows open, and directing an action to the intended window are different checks.

## Extending coverage and fixtures

- To add a new static evidence rule, add a live source anchor in `tools/vc/coverage/engine.py` or `surface.py` using `locate()` / `in_function()` so the rule re-verifies against current Rust code on every run.
- To add new differential coverage checks, add `// @cov <row_id> ...` annotations above numbered `/proc/tN()` checks in a pack under `tests/probes_diff/cov_<family>/` (passing regression probes, compatible with `run_diff.ps1`) or `tests/probes_diff/_coverage/gap_<family>/` (gap-proving probes kept outside `run_diff.ps1`'s zero-FAIL gate until fixed).
- Re-run the single command above and inspect `report.md`, `gaps.md`, and `matrix.tsv`.
