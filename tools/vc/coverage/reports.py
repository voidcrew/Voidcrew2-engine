"""Render the reader's gap list, reproducibility notes and line-addressable matrix."""
import csv
from collections import Counter
from pathlib import Path
import math

from catalog import ROOT, totals

FIELDS = "id category feature source engine engine_evidence tests test_evidence game_sites read_sites write_sites default_sites game_files game_examples needs_client observer observer_evidence oracle notes".split()


def oracle(row):
    if row.client=="yes":
        return "headless wire/model + stock DD" if row.observer.startswith("headless") else "DreamSeeker + stock DD"
    return "stock DD differential"


def rank(row):
    return (row.visibility*3 + math.log2(1+(row.count or 0)) + math.log2(1+row.files),row.files,row.count or 0,row.id)


def tier(row):
    if row.status in {"partial","name only","absent"}:
        return 1
    if row.status=="implemented" and not row.tests:
        return 2
    return 3


def impact(row):
    if row.impact:
        return row.impact
    return f"A failure in {row.label} can interrupt the game operation at the linked use site."


def link(loc,meta):
    path,sep,line = loc.rpartition(":")
    if not sep or not line.isdigit():
        return loc
    target = meta["game"]/path[5:] if path.startswith("game/") else ROOT/path
    return f"[{path}:{line}](<{target.as_uri()}#L{line}>)"


def write(cat,meta):
    out = meta["out"]
    for row in cat.values():
        if row.count is None and (row.category.endswith((" var"," proc")) or row.category in {"global proc","statement","client command","skin parameter","skin control type","skin/tgui verb","mouse parameter"}):
            row.count = 0
        if not row.status and not row.reason:
            row.reason = "No reviewed executable path for this feature."
        if not row.reason:
            row.reason = "See linked source."
    with (out/"matrix.tsv").open("w",encoding="utf8",newline="") as f:
        w = csv.writer(f,delimiter="\t",lineterminator="\n")
        w.writerow(FIELDS)
        for row in sorted(cat.values(),key=lambda r:r.id):
            var = row.category.endswith(" var")
            w.writerow([row.id,row.category,row.label,row.origin,row.status,row.engine,len(row.tests) or "",
                        " | ".join(sorted(row.tests.values())),row.count if row.count is not None else "",
                        row.reads if var else "",row.writes if var else "",row.defaults if var else "",
                        row.files if row.count is not None and row.category!="opcode" else "",
                        " | ".join(row.examples),row.client,row.observer,row.observer_ref,oracle(row),row.reason])
    used = [r for r in cat.values() if r.count]
    ranked = sorted((r for r in used if tier(r)<3),key=lambda r:(tier(r),tuple(-n for n in rank(r)[:-1]),r.id))
    unknown = sorted((r for r in used if not r.status and r.category!="game-defined client var"),key=rank,reverse=True)
    gaps = ["# Game-used parity gaps","",f"{sum(tier(r)==1 for r in ranked)} rows have a documented implementation gap. Another {sum(tier(r)==2 for r in ranked)} have an executable path and no identified test. Counts are static sites. A bytecode site is one compiled instruction.","",
            "Within each group, priority combines player visibility, number of use sites and number of distinct source files. Failure descriptions are conditional. Test evidence in the matrix means an exercise exists, even when it covers only part of the feature.","",
            "## Four behaviours reported during play","",
            "- Build mode changes `client.show_popup_menus` when entering and leaving. The engine lists the name. A stock DreamSeeker right-click in build mode checks the missing effect.",
            "- The game HUD disappears on some level changes. The headless picture fixture checks a badge across eye and level changes. A game HUD with multiple buttons and real hit targets needs a separate exercise.",
            "- The skin and tgui panel issue `.reconnect`. A server-side accept-after-disconnect test cannot establish that invoking this client command returns the player to the world.",
            "- The tgui pool can issue multiple window ids. The live browser-ready fixture checks a single browser. Independent display, input and close behaviour of two simultaneous windows needs DreamSeeker.","",
            "## Ranked work",""]
    for i,row in enumerate(ranked,1):
        crumb = link(row.examples[0],meta) if row.examples else row.origin
        detail = " "+impact(row)+" Oracle — "+oracle(row)+"." if i<=40 else ""
        gaps.append(f"{i}. `{row.id}` ({row.label}) — {row.status}, {row.count:,} sites.{detail} {crumb}")
    gaps += ["","## Game use with unresolved implementation evidence","",f"{len(unknown)} rows need source review. See matrix.tsv for client-owned calls, dynamic forms and the available evidence.",""]
    gaps.extend(f"- `{r.id}` — {r.count:,} sites. {link(r.examples[0],meta) if r.examples else r.origin}" for r in unknown)
    (out/"gaps.md").write_text("\n".join(gaps)+"\n",encoding="utf8")
    groups = totals(cat)
    report = ["# WP179 coverage inventory","",f"{len(cat):,} feature rows. {len(used):,} have game use. {sum(bool(r.tests) for r in cat.values()):,} have exercise evidence. The ranked work is in [gaps.md](gaps.md) and the complete evidence is in [matrix.tsv](matrix.tsv).","",
              "## Coverage by category","","| Category | Rows | Implemented | Partial | Name only | Absent | Unresolved | Tested | Game-used |","|---|---:|---:|---:|---:|---:|---:|---:|---:|"]
    total = sum(groups.values(), Counter())
    for name,g in list(sorted(groups.items()))+[("All rows",total)]:
        report.append("| "+name+" | "+" | ".join(str(g[k]) for k in ["rows","implemented","partial","name only","absent","unresolved","tested","used"])+" |")
    report += ["","## Regenerate from the engine checkout","", "```powershell",
               f'py -3.11 -B tools/vc/coverage/generate.py --game "{meta["game"]}" --ref "{meta["ref"]}"'+(f' --dmb "{meta["dmb"]}"' if meta["dmb"] else "")+f' --out "{out}"',
               "```","","## Method and decisions","",
               f'- Used the unique wp179.md one directory above the supplied path. Read {meta["anchors"]} installed reference anchors, {meta["dm_files"]} transitively included DM/DME files, interface/skin.dmf and {meta["browser_files"]} tracked tgui source files. Reference anchors remain in the installed help file. Source paths start at the engine unless prefixed with game/.',
               "- Stable ids use reference anchors, numeric instruction or direction/message pairs, skin ids or the digest of a normalized argument expression. DM and browser call forms retain computed arguments for inspection. Rows describe distinct interfaces at different levels, so category totals are not a percentage of BYOND parity.",
               "- Counts are distinct matching source lines per feature and include both sides of conditional compilation, definitions of macros that use the feature and DM overrides of native hooks. Reads and writes overlap for compound operations. Type defaults have a separate column. The first two examples prefer different files. Counts measure source exposure, not runtime frequency.",
               "- An implementation rating requires an executable dispatcher, native operation or publication path. For an instruction, implemented means an executable arm exists. Identified stubs and known partial behaviour override that rating. An unreviewed feature has a blank status. Client-owned skin presentation is unresolved without end-to-end evidence.",
               "- Tests link differential or live fixture source and Rust test bodies. They identify exercised features at this revision. No tests were run and no pass verdict is implied. An empty test cell means no matching exercise was identified. A fixture with no client cannot demonstrate a client effect.",
               "- Headless means the client decodes specific state, acts on a request or produces a model result. Frame counts, hardcoded winget replies and simulated browser acknowledgements do not validate stock presentation. DreamSeeker is the oracle for OS windows, input focus, audio and rendered pixels.",
               "- Empty use counts mean source use could not be determined (for example an implicit packet). A zero is a scan with no resolved match. Dynamic dispatch, vars keyed by arbitrary strings, receiver types obscured by macros, nested include macros and indirect browser commands can hide uses. One source line can contain multiple calls.",
               f'- The separately supplied bytecode snapshot is identified independently of game HEAD. {meta.get("dmb_summary","No binary supplied.")} SHA-256 {meta.get("dmb_hash","unavailable")}. Bytecode sites are instruction occurrences. Examples link the enclosing source proc where resolvable; compiled initializers can lack a source declaration.',
               "- No runtime, game, compiler, world, client, port or remote host was needed. The generator and its read-only child processes exit synchronously.",
               "","## Inputs and worktree state","",f'- Engine revision `{meta["engine_head"]}`. Game revision `{meta["game_head"]}`. Game used read-only. Branch and local changes at scan time follow.',"","```text",meta["engine_status"],meta["game_status"],"```","",
               "## Unresolved inputs","",f'{len(meta["missing"])} missing literal include(s). {len(meta["diagnostics"])} unbalanced calls or computed browser command targets.',""]
    report.extend("- "+s for s in meta["missing"]+meta["diagnostics"])
    (out/"report.md").write_text("\n".join(report)+"\n",encoding="utf8")
