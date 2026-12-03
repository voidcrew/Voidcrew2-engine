"""Render the reader's gap list, reproducibility notes and line-addressable matrix."""
import csv
from collections import Counter
import math

from catalog import ROOT, totals
from verify import check

FIELDS = "id category feature source engine engine_evidence tests test_evidence game_sites read_sites write_sites default_sites game_files game_examples read_example write_example default_example binary_sites needs_client observer observer_evidence oracle notes".split()


def oracle(row):
    if row.category=="reference overview":
        return ""
    if row.id.startswith("ref:/dm/preprocessor"):
        return "BYOND compiler / inspect DMB"
    if row.id in ("ref:/world/proc/isbanned","ref:/client/proc/soundquery"):
        return "stock DD differential" if row.id.endswith("isbanned") else "DreamSeeker + stock DD"
    if row.id in ("ref:/world/proc/reboot","ref:/world/proc/del"):
        return "stock DD lifecycle + headless reconnect" if row.id.endswith("reboot") else "stock DD shutdown fixture"
    if row.id in ("interaction:level-hud","interaction:two-tgui","command:.reconnect","ref:/client/var/show_popup_menus"):
        return "headless HUD picture + DreamSeeker hit test" if row.id=="interaction:level-hud" else "DreamSeeker + stock DD"
    if row.client=="yes":
        return "headless wire/model + stock DD" if row.observer.startswith("headless (") else "DreamSeeker + stock DD"
    return "stock DD differential"


def rank(row):
    return (row.visibility*3 + math.log2(1+(row.count or 0)) + math.log2(1+row.files),row.files,row.count or 0,row.id)


def tier(row):
    if row.status in {"partial","name only","absent"}:
        return 1
    if row.status=="implemented" and not row.tests:
        return 2
    return 3


IMPACTS = {
    "level-hud":"After changing decks or switching cameras, the player can lose visible or clickable HUD buttons.",
    "two-tgui":"Opening another machine or panel can displace the first window or route input to the wrong one.",
    ".reconnect":"The menu or reconnect button can leave a disconnected player outside the round.",
    "show_popup_menus":"Build mode can lose its intended right-click behaviour when it switches the popup-menu flag.",
    "mouse_pointer_icon":"A targeting or aiming mode can keep the ordinary cursor after the game selects a custom pointer.",
    "mouse_over_pointer":"Hovering over an interactive object can leave the wrong cursor when the game supplies a pointer icon.",
    "mouse_drag_pointer":"Dragging an object can lose the custom drag cursor that signalled an available action.",
    "mouse_drop_pointer":"A valid drop target can show the wrong cursor while an object is dragged over it.",
    "show_verb_panel":"A player can keep a stale verb panel after the game changes its visibility.",
    "default_verb_category":"Verbs can stay on the wrong tab after a change of default category.",
    "control_freak":"Keyboard shortcuts or default client controls can keep responding after the game changes input policy.",
    "preload_rsc":"New graphics or sounds can be unavailable when a player first needs them.",
    "command_text":"The text shown in the player's command box can differ from the value set by game code.",
    "show_map":"The map can remain visible or hidden after the game changes the display setting.",
    "edge_limit":"The view can stop scrolling at the wrong distance from the map edge.",
    "lazy_eye":"The camera can follow its target differently from the selected eye mode.",
    "flick":"An effect sent as an icon value can fail to play, although named-state animations work.",
    "json_decode":"A game screen loading permissively formatted JSON can lose data or abort its update.",
    "ftp":"A requested log, map or export can fail to reach the player for an unsupported file-like value.",
    "run":"An offered file can fail to open on the player's client for an unsupported source value.",
    "isbanned":"With a configured native ban and no overriding verdict, a banned player can enter the round.",
    "getconfig":"A server setting read after a restart can revert, changing the configuration seen by players or admins.",
    "setconfig":"An administrator's configuration edit can disappear on the next server start.",
    "allowupload":"An upload relying on the native default can be refused or left incomplete.",
    "soundquery":"An audio tool querying active channels can receive no useful playback state.",
    "profile":"An administrator investigating round lag can receive an empty profiler report.",
    "reboot":"A restart can leave players on the old world instead of reconnecting them to a fresh round.",
    "del":"A sleeping shutdown hook can end before its final save or player notification.",
    "walk":"An entity told to keep moving in a direction can stand still.",
    "walk_to":"An autonomous mover can stop short of the destination it was told to reach.",
    "walk_away":"An entity told to flee can remain beside the thing it should avoid.",
    "walk_rand":"A wandering entity can remain on its starting tile.",
    "walk_towards":"An entity told to follow a target can stay where it is.",
    "issubscribed":"A membership-gated option can give the wrong availability result.",
    "getmedal":"A player checking an earned medal can see no award.",
    "setmedal":"An earned medal can fail to appear on the player's account.",
    "clearmedal":"A revoked medal can remain visible on the player's account.",
    "getscores":"A score display can come up empty.",
    "setscores":"A newly earned score can fail to appear on the scoreboard.",
    "getcredits":"A player checking their credit balance can receive no balance.",
    "addcredits":"A reward can finish without crediting the recipient.",
    "paycredits":"A payment can fail to reach its recipient.",
    "openport":"Players can fail to reach a world that game code tried to open for connections.",
    "repop":"A requested map repopulation can leave the existing scenery in place.",
    "lock":"Concurrent access can interfere with a player's save while the game believes it holds a lock.",
    "unlock":"A save unlock can report success without having protected the player's save.",
    "dbgline":"A runtime failure can point administrators to the wrong DM line.",
    "right":"Right-clicking can trigger the primary interaction or fail to open the expected action.",
    "click":"Clicking a map object can fail to invoke its interaction handler.",
    "shift":"Shift-click can perform the ordinary click action instead of inspecting the target.",
    "ctrl":"Control-click can lose the modified action, such as grabbing a target.",
    "alt":"Alt-click can select the ordinary action in place of the target's alternate action.",
    "left":"A primary click can arrive without its button flag and be ignored by the target.",
    "byond_version":"A compatibility check can offer an interface the connecting client cannot use.",
    "connection":"A verb that distinguishes client types can select the wrong interface.",
    "inactivity":"Idle checks can keep an absent player active or treat an active player as idle.",
    "dbgfile":"A runtime failure can point administrators to the wrong source file.",
    "startup":"Players can be handed a destination for a child world that never starts.",
    "missile":"A projectile visual requested by the game can be missing.",
}


def impact(row):
    leaf = row.label.rsplit("/",1)[-1].lower()
    if row.id.startswith("interaction:"):
        leaf=row.id.split(":")[1]
    aliases={"outputftp":"ftp","outputrun":"run","jsondecode":"json_decode","jsondecodeflags":"json_decode",
             "walkaway":"walk_away","walktowards":"walk_towards","walkto":"walk_to","walkrand":"walk_rand"}
    if aliases.get(leaf,leaf) in IMPACTS:
        return IMPACTS[aliases.get(leaf,leaf)]
    location = row.examples[0].split("/")[-1].split(":")[0] if row.examples else row.label
    return f"A failure can interrupt {row.label} at the game operation in {location}."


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
                        row.files if row.count is not None else "", " | ".join(row.examples),
                        *(row.access_examples.get(k,"") for k in ("r","w","d")), row.binary_sites,
                        row.client,row.observer,row.observer_ref,oracle(row),row.reason])
    used = [r for r in cat.values() if r.count]
    ranked = sorted((r for r in used if tier(r)<3),key=lambda r:(tier(r),tuple(-n for n in rank(r)[:-1]),r.id))
    unknown = sorted((r for r in used if not r.status and r.category!="game-defined client var"),key=rank,reverse=True)
    gaps = ["# Game-used parity gaps","",f"{sum(tier(r)==1 for r in ranked)} rows have a documented implementation gap. Another {sum(tier(r)==2 for r in ranked)} have an executable path and no identified test. Counts are static sites. A bytecode site is one compiled instruction.","",
            "Within each group, priority combines player visibility, number of use sites and number of distinct source files. Failure descriptions are conditional. Test evidence in the matrix means an exercise exists, even when it covers only part of the feature.","",
            "## Four behaviours reported during play","",
            "- Build mode changes `client.show_popup_menus` when entering and leaving. The engine lists the name. A stock DreamSeeker right-click in build mode checks the missing effect. "+link(cat["ref:/client/var/show_popup_menus"].engine,meta),
            "- The owner saw HUD buttons disappear on a level change. The headless picture fixture checks a badge across eye and level changes. A game HUD with multiple buttons and real hit targets needs a separate exercise. "+link("tests/live/check_picture.py:43",meta),
            "- The skin and tgui panel issue `.reconnect`. The server-side reconnect exercise starts a new session directly. The command also needs an end-to-end client check. "+link("game/tgui/packages/tgui-panel/reconnect.tsx:23",meta),
            "- The tgui pool can issue multiple window ids. The live browser-ready fixture checks a single browser. Independent display, input and close behaviour of two simultaneous windows needs DreamSeeker. "+link("tests/live/browser_ready/browser_ready.dme:11",meta),"",
            "## Ranked work",""]
    for i,row in enumerate(ranked,1):
        if i==41:
            gaps += ["","## Remaining ranked work",""]
        crumb = link(row.examples[0],meta) if row.examples else row.origin
        detail = " "+impact(row)+" Oracle — "+oracle(row)+"." if i<=40 else ""
        sites="site" if row.count==1 else "sites"
        evidence = row.engine.split(" | ",1)[0]
        trail = " · "+link(evidence,meta) if i<=40 and evidence else ""
        gaps.append(f"{i}. `{row.id}` ({row.label}) — {row.status}, {row.count:,} {sites}.{detail} {crumb}{trail}")
    gaps += ["","## Game use with unresolved implementation evidence","",f"{len(unknown)} rows need source review. See matrix.tsv for client-owned calls, dynamic forms and the available evidence.",""]
    gaps.extend(f"- `{r.id}` — {r.count:,} sites. {link(r.examples[0],meta) if r.examples else r.origin}" for r in unknown)
    (out/"gaps.md").write_text("\n".join(gaps)+"\n",encoding="utf8")
    checked = check(out,meta["game"],cat,ranked)
    groups = totals(cat)
    report = ["# WP179 coverage inventory","",f"{len(cat):,} feature rows. {len(used):,} have game use. {sum(bool(r.tests) for r in cat.values()):,} have exercise evidence. The ranked work is in [gaps.md](gaps.md) and the complete evidence is in [matrix.tsv](matrix.tsv).","",
              "## Coverage by category","","| Category | Rows | Implemented | Partial | Name only | Absent | Unresolved | Tested | Game-used |","|---|---:|---:|---:|---:|---:|---:|---:|---:|"]
    total = sum(groups.values(), Counter())
    for name,g in list(sorted(groups.items()))+[("All rows",total)]:
        report.append("| "+name+" | "+" | ".join(str(g[k]) for k in ["rows","implemented","partial","name only","absent","unresolved","tested","used"])+" |")
    report += ["","## Regenerate from the engine checkout","", "```powershell",
               f'py -3.11 -B tools/vc/coverage/generate.py --game "{meta["game"]}" --ref "{meta["ref"]}"'+(f' --dmb "{meta["dmb"]}"' if meta["dmb"] else "")+f' --fixture-cache "{meta["cache"]}" --out "{out}"',
               "```","","## Method and decisions","",
               f'- Used the unique wp179.md one directory above the supplied path. Read {meta["anchors"]} installed reference anchors, {meta["dm_files"]} transitively included DM/DME files, interface/skin.dmf and {meta["browser_files"]} tracked tgui source files. Reference anchors remain in the installed help file. Source paths start at the engine unless prefixed with game/.',
               "- Stable ids use reference anchors, numeric instruction or direction/message pairs, skin ids or the digest of a normalized argument expression. DM and browser call forms retain computed arguments for inspection. Rows describe distinct interfaces at different levels, so category totals are not a percentage of BYOND parity.",
               "- Counts are distinct matching source lines per feature and include both sides of conditional compilation, definitions of macros that use the feature and DM overrides of native hooks. Reads and writes overlap for compound operations. Type defaults have a separate column. The first two examples prefer different files. Counts measure source exposure, not runtime frequency.",
               "- An implementation rating requires an executable dispatcher, native operation or publication path. For an instruction, implemented means an executable arm exists. Identified stubs and known partial behaviour override that rating. A blank engine status means a complete implementation or a specific defect could not be established. Client-owned skin presentation is unresolved without end-to-end evidence. The three composite ratings from the owner's play session are reopened when relevant source differs from the observation baseline.",
               "- Tests link differential or live fixture source and Rust test bodies. They identify exercised features at this revision. No tests were run and no pass verdict is implied. An empty test cell means no matching exercise was identified. A fixture with no client cannot demonstrate a client effect.",
               f'- Found opcode evidence in {len(meta["packs"])} cached probe binaries with matching transitive source inputs. Inspected the compiled bodies of numbered test procs present in the source. A compiled branch can exist without being taken; this is static exercise evidence. Missing binaries, helper-only packs and non-numbered cases can hide additional tests. {len(meta["skipped_packs"])} cached inputs were rejected.',
               "- Headless means the client decodes specific state, acts on a request or produces a model result. Frame counts, hardcoded winget replies and simulated browser acknowledgements do not validate stock presentation. DreamSeeker is the oracle for OS windows, input focus, audio and rendered pixels.",
               "- Empty use counts mean source use could not be determined (for example an implicit packet). A zero is a scan with no resolved match. Static typing covers declared receivers, common built-in receivers and lexical owner inheritance. Custom parent_type overrides, arbitrary strings in vars, macro expansion, nested conditional includes and indirect browser callbacks can hide uses. One source line can contain multiple calls. Game-defined client vars are ordinary DM storage; their game-defined effects require separate review.",
               f'- The separately supplied bytecode snapshot is identified independently of game HEAD. {meta.get("dmb_summary","No binary supplied.")}. SHA-256 {meta.get("dmb_hash","unavailable")}. binary_sites includes the compiler library. Opcode game_sites counts instructions associated with included game source by debug file and line, or enclosing declaration where debug information is absent. A debug line attributes an instruction to the compiler source position; it does not prove a branch ran.',
               f'- Static validation passed for {checked:,} distinct local file/line references. Matrix ids are unique, positive claims have evidence, per-mode counts fit their denominators and every ranked entry agrees with the matrix. The generator and its read-only child processes exit synchronously.',
               "","## Inputs and worktree state","",f'- Engine revision `{meta["engine_head"]}`. Game revision `{meta["game_head"]}`. Game used read-only. Branch and local changes at scan time follow.',"","```text",meta["engine_status"],meta["game_status"],"```","",
               "## Unresolved inputs","",f'{len(meta["missing"])} missing literal include(s). {len(meta["diagnostics"])} unbalanced calls or computed browser command targets.',""]
    report.extend("- "+s for s in meta["missing"]+meta["diagnostics"]+meta["skipped_packs"])
    (out/"report.md").write_text("\n".join(report)+"\n",encoding="utf8")
