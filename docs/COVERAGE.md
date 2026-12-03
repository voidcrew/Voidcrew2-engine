# BYOND coverage inventory

Run the inventory from the engine checkout with Python 3.11 or newer. Supply the game source checkout, its installed BYOND reference and an output directory. The optional binary inputs add instruction-level game and test evidence.

```powershell
py -3.11 -B tools/vc/coverage/generate.py --game $game --ref $refHtml --dmb $gameDmb --fixture-cache $probeCache --out $output
```

`$probeCache` points to an existing `tests/probes_diff` directory with its compiled packs and their source inputs. The generator compares those inputs with the engine checkout before using the binary. It defaults to this checkout's probe directory. The game DMB should correspond to the supplied source tree. The report records its SHA-256 so a reader can identify the snapshot.

Open `gaps.md` for ranked game-used gaps and the oracle for each of the first forty. `matrix.tsv` contains the full inventory with engine, test and game evidence. `report.md` gives the denominator for each category, the input revisions, validation results, decisions and unresolved inputs. The generator reads local files and Git metadata. It can run while a game is being played.

## Reading the matrix

- A reference row identifies an installed help anchor. Instruction ids use the opcode number. Packet ids include direction because the same number can mean different things on the two links. Game-specific call forms identify the API and its normalized argument expressions.
- Engine evidence points to executable code or to the dispatch fallback for an absent operation. Some reference entries are compiler features, overview pages or behaviours owned by DreamSeeker. Unresolved rows carry the available evidence and an explanation.
- Game counts measure source sites. Compound edits such as `client.screen += button` count as both a read and a write. Type defaults are separate. The opcode rows use compiled instruction counts, with the entire binary and the source-attributed subset in separate columns.
- Test evidence identifies source-level exercises. Numbered differential cases may also have bytecode evidence. A fixture can touch a feature incidentally, reach only an error path, or exercise only server state. The observer and notes columns describe the additional evidence a client-visible effect needs.
- Player observations belong to their specific interaction. For example, transmitting a browser document, keeping two independent windows open and directing an action to the intended window are different checks.

To extend the evidence, add a feature-specific producer, dispatch or consumer in `tools/vc/coverage/engine.py` or `surface.py`. Use an expression that resolves against the current source on each run. Bind new fixture evidence to the actual assertion, test body or game expression. Re-run the inventory and inspect the changed rows and rankings.
