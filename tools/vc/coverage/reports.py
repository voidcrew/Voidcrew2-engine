"""Render the reader's gap list, reproducibility notes and line-addressable matrix."""
import csv
from collections import Counter
import math

from catalog import ROOT, totals
from verify import check

FIELDS = (
    "id category feature source engine engine_evidence tests test_verdict test_evidence "
    "game_sites read_sites write_sites default_sites game_files game_examples "
    "read_example write_example default_example binary_sites needs_client observer "
    "observer_evidence client_check oracle notes"
).split()

GAP_STATUSES = {"partial", "name only", "absent"}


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
    if row.status in GAP_STATUSES:
        return 1
    if row.status=="implemented" and not row.tests:
        return 2
    return 3


IMPACTS = {
    "level-hud":"After changing decks or switching cameras, the player can lose visible or clickable HUD buttons.",
    "two-tgui":"Opening another machine or panel can displace the first window or route input to the wrong one.",
    ".reconnect":"The menu or reconnect button can leave a disconnected player with an unusable second-session interface.",
    "show_popup_menus":"Build mode can lose its intended right-click behaviour when it switches the popup-menu flag.",
    "mouse_pointer_icon":"A targeting or aiming mode can keep the ordinary cursor after the game selects a custom pointer.",
    "mouse_over_pointer":"Hovering over an interactive object can leave the wrong cursor when the game supplies a pointer icon.",
    "mouse_drag_pointer":"Dragging an object can lose the custom drag cursor that signalled an available action.",
    "mouse_drop_pointer":"A valid drop target can show the wrong cursor while an object is dragged over it.",
    "mouse_drop_zone":"Dropping an item onto a dynamically toggled drop target can fail because runtime mouse_drop_zone writes never reach the client.",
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
    # Newly decided WP186 gaps:
    "browse":"Opening a browser window backed by a compile-time HTML resource (such as asset cache validation on login) shows raw path text instead of the page.",
    "output":"Sending a compile-time HTML file to a skin control (such as the typing indicator spy) delivers the filename string instead of HTML, and output(null, ctl) fails to clear.",
    "winset":"List-form winset calls (such as enabling browser devtools) corrupt special characters like '+' because values are not URL-encoded.",
    "winclone":"Cloning a map popup window during early login can be dropped or arrive ahead of the skin definition.",
    "winshow":"Showing or hiding a popup window during early login can be dropped or arrive ahead of the skin definition.",
    "particles":"Particle effects (fire, smoke, weather, sparks, echolocation) are completely invisible to players because atom.particles is never serialized on the wire.",
    "appearance":"Copying an atom's appearance directly via atom.appearance = other can leave stale visuals on screen until another update flushes, and vars[\"appearance\"] reads null.",
    "gender":"Chat emotes and examine messages using BYOND pronoun macros (\\he/\\him/\\his/\\himself) drop pronouns completely, leaving broken sentences.",
    "x":"Moving an object by assigning atom.x directly silently leaves it on its old tile instead of relocating it.",
    "y":"Moving an object by assigning atom.y directly silently leaves it on its old tile instead of relocating it.",
    "z":"Moving an object across Z-levels by assigning atom.z directly silently leaves it on its old deck.",
    "contents":"Code that mutates a turf/mob/obj's contents via .Add(), .Remove(), or a cached reference fails to move items into or out of containers.",
    "type":"Admin/VV edits to datum.vars[\"type\"] can corrupt a datum's type instead of rejecting the write, and /vector.type displays 'type89'.",
    "parent_type":"Type-hierarchy checks on a subtype whose parent happens to be DMB class index 0 read null instead of the parent type.",
    "vars":"View-Variables and reflection code that indexes .vars[1], accesses special vars via .vars[\"appearance\"], or checks static vars sees missing/stale values.",
    "tag":"Setting an empty tag \"\" can cause locate(\"\") to return that datum unexpectedly instead of null.",
    "locs":"Multi-tile objects and large structures are missing from overlapped turfs' contents and lose multi-tile tracking on tiled maps.",
    "bound_width":"Multi-tile hitboxes ignore bound_width in movement/collision and break bounds() queries on tiled worlds.",
    "bound_height":"Multi-tile hitboxes ignore bound_height in movement/collision and break bounds() queries on tiled worlds.",
    "bound_x":"Pixel bounding-box offsets are ignored by movement and break bounds() on tiled worlds.",
    "bound_y":"Pixel bounding-box offsets are ignored by movement and break bounds() on tiled worlds.",
    "step_x":"Sub-tile pixel offsets passed to Move() or step() are ignored, forcing coarse full-tile snaps.",
    "step_y":"Sub-tile pixel offsets passed to Move() or step() are ignored, forcing coarse full-tile snaps.",
    "step_size":"Custom pixel step_size values are completely ignored by step(), moving entities a full tile regardless of speed.",
    "key":"A mob spawned with a compile-time key default loses its key/ckey identity, and rewriting key on an occupied mob skips client transfer.",
    "ckey":"A mob spawned with a compile-time key default loses its ckey identity, breaking player-owned mob lookups.",
    "initial":"Reading initial(atom.color) on a color-matrix atom shares the backing list across calls (mutations leak), and initial(/client::var) returns null.",
    "arglist":"Spawning via arglist or calling new T(arglist(list())) without a custom New() diverges from DreamDaemon.",
    "floor":"Calling floor() on a /pixloc value fails because /pixloc is unimplemented.",
    "call_ext":"Native libraries loaded via load_ext() / call_ext(loaded_fn) fail with an unimplemented opcode error.",
    "issaved":"Persistence tools checking issaved(typepath:var) on a typepath get 0 instead of 1.",
    "overload":"Custom datum operator overloads for <<, >>, <, >, <=, >=, ~=, ~!, %%, and turn() fail or return wrong values.",
    "<<":"Custom datum operator<< overloads are silently ignored instead of invoking the datum's handler.",
    ">>":"Custom datum operator>> overloads are silently ignored instead of invoking the datum's handler.",
    "output_op":"Outputting keys via OutputKey fails and custom datum operator<< overloads are skipped.",
    "args":"Procs that resize args.len mutate the list instead of matching DreamDaemon's runtime error.",
    "callee":"Metrics and stack inspection reading callee.type error, istype(callee, /callee) returns 0, and dynamic writes to callee.name corrupt src.name.",
    "const":"Admin/VV edits to class var/const fields via obj.vars[...] overwrite constants instead of rejecting the write.",
    "global":"Admin/VV reads/writes of class var/static fields via obj.vars[...] read stale values and mutate per-instance slots instead of the shared static var.",
    "set":"In worlds with >= 65,536 procs, high-indexed verbs disappear from the client's verb list and set invisibility is not checked server-side.",
    "view":"Runtime writes to world.vars[\"view\"] corrupt world.view without updating view() range instead of rejecting the write.",
    "port":"Server identity, DB logging, and server-hop links always read world.port as 0 instead of the listening port.",
    "address":"Local-host comparisons and logs reading world.address always see null instead of the server IP.",
    "internet_address":"Ban logs, DB metadata, and admin links formatting world.internet_address always see null.",
    "sleep_offline":"Empty servers keep ticking at full rate because world.sleep_offline is never read by the tick loop.",
    "hub_password":"Hub configuration reads world.hub_password as null and no BYOND hub reporting occurs.",
    "host":"Host-key checks reading world.host always see an empty string.",
    "hub":"Hub listings never publish because world.hub is ignored by the server.",
    "status":"Hub status strings written to world.status are never published to external status queries.",
    "game_state":"Server state values stored in world.game_state are never read or exposed.",
    "reachable":"Admin server diagnostics checking !world.reachable always report the server as unreachable.",
    "cache_lifespan":"Setting world.cache_lifespan has no resource-cache TTL effect and reading it returns null instead of DreamDaemon's write-only error.",
    "error":"Game error handlers calling ..() inside /world/Error() emit an unimplemented-proc error instead of default runtime logging.",
    "export":"Outbound HTTP/BYOND requests via world.Export() (TGS, BYOND member checks, ahelp relay) and client.Export() (round-end audio preload) fail and return null.",
    "isbyondmember":"BYOND-membership checks always return 0 even for member accounts and fail on ..().",
    "dir":"Setting client.dir has no effect on viewport orientation or movement controls.",
    "color":"Screen-wide color filters applied to client.color (flashes, hallucinations, night-vision tint) never appear on the player's screen.",
    "next":"Regex loops that seek or rewind a global regex by writing R.next = N ignore the write and skip or miss matches.",
}


def impact(row):
    if row.id == "ref:/client/var/gender":
        return "Account gender is discarded on login, so newly spawned player mobs default to null/neuter instead of the player's BYOND account gender."
    if row.id == "ref:/world/var/contents":
        return "Reflection tools reading world.vars[\"contents\"] get null instead of the live world contents list."
    if row.id == "ref:/datum/proc/del":
        return "Calling ..() inside a /datum/Del() override logs a spurious unimplemented-proc runtime error."
    if row.id == "ref:/operator/%3c%3c/output":
        return IMPACTS["output_op"]
    if row.id == "call:dm/browse/b7b82c94028c74131ce8":
        return "On login, asset-cache validation receives literal filename text instead of validate_assets.html, breaking client asset verification."
    if row.id == "call:dm/output/d636fbca02a1dc8e3db3":
        return "The typing-indicator helper receives literal filename text instead of typing_indicator.html, breaking typing indicators."
    if row.id.startswith("call:dm/winset/") and "| list(" in row.label:
        return "List-form winset calls (such as enabling browser devtools with '+devtools') corrupt encoded parameters in DreamSeeker."
    if row.id.startswith("call:dm/winclone/"):
        return "Cloning popupwindow for map popups during early login can be dropped or arrive before the skin is installed."
    if row.id.startswith("call:dm/winshow/"):
        return "Showing or hiding popup/browser windows during early login can be dropped or arrive before the skin is installed."
    if row.id == "call:dm/link/8efa679e743ff61d809a":
        return "Opening the admin sendmaps debug-profiler window fails because server debug-profile topics are unimplemented."
    if ".reconnect" in row.label:
        return IMPACTS[".reconnect"]
    if row.id.startswith("call:dm/ftp/"):
        return IMPACTS["ftp"]
    if row.id.startswith("call:dm/run/"):
        return IMPACTS["run"]

    leaf = row.label.rsplit("/",1)[-1].lower()
    if row.id.startswith("interaction:"):
        leaf = row.id.split(":")[1]
    aliases = {
        "outputftp":"ftp","outputrun":"run","jsondecode":"json_decode","jsondecodeflags":"json_decode",
        "walkaway":"walk_away","walktowards":"walk_towards","walkto":"walk_to","walkrand":"walk_rand",
        "browseopt":"browse","winoutput":"output","winset":"winset","winclone":"winclone","winshow":"winshow",
    }
    key = aliases.get(leaf, leaf)
    if key in IMPACTS:
        return IMPACTS[key]
    location = row.examples[0].split("/")[-1].split(":")[0] if row.examples else row.label
    return f"A failure can interrupt {row.label} at the game operation in {location}."


def link(loc,meta):
    path,sep,line = loc.rpartition(":")
    if not sep or not line.isdigit():
        return loc
    target = meta["game"]/path[5:] if path.startswith("game/") else ROOT/path
    return f"[{path}:{line}](<{target.as_uri()}#L{line}>)"


def regen_command(meta):
    parts = [
        "py -3.11 -B C:/Users/you/code/tg-tools/rdheavy/heavy.py run fixture --owner wp186 --",
        "py -3.11 -B tools/vc/coverage/generate.py",
        f'--game "{meta["game"]}"',
        f'--ref "{meta["ref"]}"',
    ]
    if meta["dmb"]:
        parts.append(f'--dmb "{meta["dmb"]}"')
    parts.append(f'--fixture-cache "{meta["cache"]}"')
    if meta.get("engine_bin"):
        parts.append(f'--run-fixtures --engine "{meta["engine_bin"]}"')
    elif meta.get("results_path"):
        parts.append(f'--fixture-results "{meta["results_path"]}"')
    if meta.get("baseline_path"):
        parts.append(f'--baseline "{meta["baseline_path"]}"')
    parts.append(f'--out "{meta["out"]}"')
    return " ".join(parts)


def write(cat,meta,out):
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
            w.writerow([
                row.id,row.category,row.label,row.origin,row.status,row.engine,
                len(row.tests) or "",row.verdict()," | ".join(sorted(row.tests.values())),
                row.count if row.count is not None else "",
                row.reads if var else "",row.writes if var else "",row.defaults if var else "",
                row.files if row.count is not None else ""," | ".join(row.examples),
                *(row.access_examples.get(k,"") for k in ("r","w","d")),row.binary_sites,
                row.client,row.observer,row.observer_ref,row.client_check,oracle(row),row.reason
            ])

    used = [r for r in cat.values() if r.count]
    ranked = sorted((r for r in used if tier(r)<3),key=lambda r:(tier(r),tuple(-n for n in rank(r)[:-1]),r.id))
    needs_client = sorted((r for r in used if r.status=="needs a client"),key=rank,reverse=True)
    unknown = sorted((r for r in used if not r.status),key=rank,reverse=True)

    baseline = meta.get("baseline") or {}
    new_gaps_from_unresolved = []
    downgraded_gaps = []
    if baseline:
        for r in used:
            if r.status not in GAP_STATUSES:
                continue
            prev = baseline.get(r.id)
            prev_status = prev["engine"] if prev else ""
            if prev_status not in GAP_STATUSES:
                if prev_status == "":
                    new_gaps_from_unresolved.append(r)
                else:
                    downgraded_gaps.append((r, prev_status))
        new_gaps_from_unresolved.sort(key=rank, reverse=True)
        downgraded_gaps.sort(key=lambda pair: rank(pair[0]), reverse=True)
    all_new_gaps = sorted(new_gaps_from_unresolved + [r for r, _ in downgraded_gaps], key=rank, reverse=True)

    gaps = [
        "# Game-used parity gaps","",
        f"{sum(tier(r)==1 for r in ranked)} rows have a documented implementation gap. Another {sum(tier(r)==2 for r in ranked)} have an executable path and no identified test. {len(needs_client)} client-only rows need a live DreamSeeker check. {len(unknown)} rows remain unresolved. Counts are static sites. A bytecode site is one compiled instruction.","",
        "Within each group, priority combines player visibility, number of use sites and number of distinct source files. Failure descriptions are conditional. Executed differential tests record PASS/FAIL/OURS_ERR/OURS_UNIMPL verdicts against stock DreamDaemon.","",
        "## Four behaviours reported during play","",
        f"- Build mode changes `client.show_popup_menus` when entering and leaving. Status is now `{cat['ref:/client/var/show_popup_menus'].status}` (7743b68 wired `NO_POPUP_MENUS` in `S2C_CONFIG` and live click verification). "+link(cat["ref:/client/var/show_popup_menus"].engine.split(" | ",1)[0],meta),
        "- The owner saw HUD buttons disappear on a level change. The headless picture fixture checks a badge across eye and level changes. A game HUD with multiple buttons and real hit targets needs a separate exercise. "+link("tests/live/check_picture.py:43",meta),
        "- The skin and tgui panel issue `.reconnect`. 7743b68 added `C2S_QUIT` acknowledgement and native reconnect re-login, while full second-session UI usability (second `winget`/chat) still needs end-to-end DreamSeeker confirmation. "+link("tests/live/check_return_interface.py:1",meta),
        "- The tgui pool can issue multiple window ids. The live browser-ready fixture checks a single browser. Independent display, input and close behaviour of two simultaneous windows needs DreamSeeker. "+link("tests/live/browser_ready/browser_ready.dme:11",meta),"",
        "## Ranked work",""
    ]
    for i,row in enumerate(ranked,1):
        if i==41:
            gaps += ["","## Remaining ranked work",""]
        crumb = link(row.examples[0],meta) if row.examples else row.origin
        detail = " "+impact(row)+" Oracle — "+oracle(row)+"." if i<=40 else ""
        sites="site" if row.count==1 else "sites"
        evidence = row.engine.split(" | ",1)[0]
        trail = " · "+link(evidence,meta) if i<=40 and evidence else ""
        gaps.append(f"{i}. `{row.id}` ({row.label}) — {row.status}, {row.count:,} {sites}.{detail} {crumb}{trail}")

    if baseline:
        gaps += [
            "","## New gaps since WP179","",
            f"{len(all_new_gaps)} game-used rows moved to `partial`, `name only`, or `absent` since WP179 ({len(new_gaps_from_unresolved)} newly decided from WP179's 586 unresolved rows, plus {len(downgraded_gaps)} previously `implemented` rows downgraded to `partial` after deeper source/differential inspection). Top 40 include what a player would see.",""
        ]
        for i,row in enumerate(all_new_gaps,1):
            prev_st = baseline[row.id]["engine"] if row.id in baseline else "(new)"
            prev_lbl = prev_st or "unresolved"
            sites = "site" if row.count==1 else "sites"
            crumb = link(row.examples[0],meta) if row.examples else row.origin
            evidence = row.engine.split(" | ",1)[0]
            trail = " · "+link(evidence,meta) if evidence else ""
            verdict = f" [{row.verdict()}]" if row.verdict() else ""
            detail = " " + impact(row) if i <= 40 else ""
            gaps.append(f"{i}. `{row.id}` ({row.label}) — `{prev_lbl}` -> **{row.status}**{verdict}, {row.count:,} {sites}.{detail} {crumb}{trail}")

    gaps += [
        "","## Client-only rows needing DreamSeeker","",
        f"{len(needs_client)} game-used rows are passed opaquely by the server and cannot be settled without DreamSeeker. Each entry names the smallest client check.",""
    ]
    for r in needs_client:
        crumb = link(r.examples[0],meta) if r.examples else r.origin
        gaps.append(f"- `{r.id}` ({r.label}) — {r.count:,} sites. Check: {r.client_check} {crumb}")

    gaps += ["","## Game use with unresolved implementation evidence","",f"{len(unknown)} rows need source review.",""]
    gaps.extend(f"- `{r.id}` — {r.count:,} sites. {link(r.examples[0],meta) if r.examples else r.origin}" for r in unknown)
    (out/"gaps.md").write_text("\n".join(gaps)+"\n",encoding="utf8")

    checked = check(out,meta["game"],cat,ranked)
    groups = totals(cat)
    report = [
        "# WP186 coverage inventory","",
        f"{len(cat):,} feature rows. {len(used):,} have game use. {sum(bool(r.tests) for r in cat.values()):,} have exercise evidence ({sum(bool(r.verdict()) for r in cat.values()):,} with executed differential verdicts). The ranked work and new gaps are in [gaps.md](gaps.md) and the complete evidence is in [matrix.tsv](matrix.tsv).","",
        "## Coverage by category","",
        "| Category | Rows | Implemented | Partial | Name only | Absent | Needs client | Unresolved | Tested | Game-used |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    ]
    total = sum(groups.values(), Counter())
    cols = ["rows","implemented","partial","name only","absent","needs a client","unresolved","tested","used"]
    for name,g in list(sorted(groups.items()))+[("All rows",total)]:
        report.append("| "+name+" | "+" | ".join(str(g[k]) for k in cols)+" |")

    if baseline:
        base_unres_used = [r_id for r_id, br in baseline.items() if int(br["game_sites"] or 0) > 0 and not br["engine"]]
        now_by_status = Counter((cat[r_id].status or "unresolved") if r_id in cat else "removed" for r_id in base_unres_used)
        report += [
            "","## Resolution of WP179's 586 unresolved game-used rows","",
            f"Of WP179's {len(base_unres_used):,} unresolved game-used rows, **{len(base_unres_used) - now_by_status['unresolved']:,}** are now decided and **{now_by_status['unresolved']:,}** remain unresolved:","",
            "| New status | Rows | Share |",
            "|---|---:|---:|",
        ]
        for st in ["implemented","partial","name only","absent","needs a client","unresolved"]:
            n = now_by_status[st]
            pct = (100.0 * n / len(base_unres_used)) if base_unres_used else 0.0
            report.append(f"| {st} | {n} | {pct:.1f}% |")

        # Before vs After per category (game-used unresolved -> decided).
        base_cat_counts = {}
        for br in baseline.values():
            c = base_cat_counts.setdefault(br["category"], Counter())
            c["rows"] += 1
            st = br["engine"] or "unresolved"
            c[st] += 1
            if int(br["game_sites"] or 0) > 0:
                c["used"] += 1
                if not br["engine"]:
                    c["used_unres"] += 1
        now_used_unres = Counter()
        for r in cat.values():
            if r.count and not r.status:
                now_used_unres[r.category] += 1
        report += [
            "","## Before vs After by category (WP179 -> WP186)","",
            "| Category | WP179 Unres (used) | WP186 Unres (used) | WP179 Impl | WP186 Impl | WP179 Gaps | WP186 Gaps | WP186 Needs client |",
            "|---|---:|---:|---:|---:|---:|---:|---:|"
        ]
        all_cats = sorted(set(base_cat_counts) | set(groups))
        tot_b_uu = tot_n_uu = tot_b_im = tot_n_im = tot_b_g = tot_n_g = tot_n_nc = 0
        for cname in all_cats:
            bc = base_cat_counts.get(cname, Counter())
            nc = groups.get(cname, Counter())
            b_uu = bc["used_unres"]
            n_uu = now_used_unres[cname]
            b_im = bc["implemented"]
            n_im = nc["implemented"]
            b_g = bc["partial"] + bc["name only"] + bc["absent"]
            n_g = nc["partial"] + nc["name only"] + nc["absent"]
            n_nc = nc["needs a client"]
            tot_b_uu += b_uu; tot_n_uu += n_uu; tot_b_im += b_im; tot_n_im += n_im
            tot_b_g += b_g; tot_n_g += n_g; tot_n_nc += n_nc
            if b_uu or n_uu or b_im != n_im or b_g != n_g or n_nc:
                report.append(f"| {cname} | {b_uu} | {n_uu} | {b_im} | {n_im} | {b_g} | {n_g} | {n_nc} |")
        report.append(f"| **All categories** | **{tot_b_uu}** | **{tot_n_uu}** | **{tot_b_im}** | **{tot_n_im}** | **{tot_b_g}** | **{tot_n_g}** | **{tot_n_nc}** |")

    report += [
        "","## Regenerate everything in one command","","```powershell",
        regen_command(meta),
        "```","","## Method and decisions","",
        f'- Read {meta["anchors"]} installed reference anchors, {meta["dm_files"]} transitively included DM/DME files, interface/skin.dmf and {meta["browser_files"]} tracked tgui source files. Reference anchors remain in the installed help file. Source paths start at the engine unless prefixed with game/.',
        "- Implementation ratings still strictly obey 'a name match is not implementation': every `implemented` row links to an executable dispatcher, VM operation, wire serializer, or compile-time DMB lowering honored by the runtime. Table-only entries are `name only`; missing paths are `absent`; verified defects or failing differential checks downgrade a row to `partial`.",
        "- Client-only skin definitions, client-local dot commands, browser JS bridge calls, and argument-specific DM UI call forms without a server-side defect are rated `needs a client` with their server passthrough anchor in `engine_evidence` and the smallest DreamSeeker check in `client_check`.",
    ]
    if meta.get("fixture_results"):
        fr = meta["fixture_results"]
        report.append(
            f'- Executed bulk differential fixtures against stock DreamDaemon ({fr["byond_version"]}) and `{fr["engine_name"]}` (SHA-256 `{fr["engine_sha256"]}`): {fr["probes"]} packs, totals `{fr["totals"]}`, covering {fr["rows_covered"]} matrix rows with per-row PASS/FAIL/OURS_ERR/OURS_UNIMPL verdicts.'
        )
    report += [
        f'- Found static opcode evidence in {len(meta["packs"])} cached probe binaries with matching transitive source inputs. {len(meta["skipped_packs"])} cached inputs were rejected.',
        f'- The separately supplied bytecode snapshot is identified independently of game HEAD. {meta.get("dmb_summary","No binary supplied.")}. SHA-256 {meta.get("dmb_hash","unavailable")}.',
        f'- Static validation passed for {checked:,} distinct local file/line references. Matrix ids are unique, positive claims have evidence, every `needs a client` row has a concrete `client_check`, per-mode counts fit their denominators and every ranked entry agrees with the matrix.',
        "","## Inputs and worktree state","",
        f'- Engine revision `{meta["engine_head"]}`. Game revision `{meta["game_head"]}`. Game used read-only. Branch and local changes at scan time follow.',"",
        "```text",meta["engine_status"],meta["game_status"],"```","",
        "## Unresolved inputs","",
        f'{len(meta["missing"])} missing literal include(s). {len(meta["diagnostics"])} unbalanced calls or computed browser command targets.',""
    ]
    report.extend("- "+s for s in meta["missing"]+meta["diagnostics"]+meta["skipped_packs"])
    (out/"report.md").write_text("\n".join(report)+"\n",encoding="utf8")
