"""Compare what stock DreamDaemon and the engine sent one player for the same scripted session.

Input: the load client's frame record (`client-sequence.jsonl`, made with `--sequence --bodies`) of two stock
runs and one engine run. Output: `report.md` and `report.json`, and an exit code.

The comparison is made in layers. Each takes its noise out a different way and says so in the report:

  script    did the player do the same things (same script notes, same frames sent per phase)
  types     which message types appear at all
  counts    how many of each type per phase of the script (fixed phases only)
  order     the order in which types first appear
  rates     messages and bytes per second per type while walking, idle and holding keys
  content   the decoded fields of messages that set what a client shows or plays

Noise is measured: whatever differs between the two stock records at a layer is noise there, and the engine is
only held to what stock did twice. Every difference gets a stable id; `allow.json` gives known ones a class and
a reason. Classes: a = the engine omits or adds something a client would act on, b = the same information
packaged differently, c = noise.
"""
from collections import Counter, defaultdict
import fnmatch
import json
import math
from pathlib import Path
import re
from urllib.parse import unquote_plus

from . import session, wire

HARNESS_CONTROL = "rdmark"
TYPE_NAMES = {
    0x0000: "quit", 0x0001: "handshake", 0x0007: "world state (mobs)", 0x0008: "in view (objects)",
    0x0009: "mob look", 0x000a: "inventory delta (usr.contents)", 0x000e: "resource list", 0x0011: "verb definition", 0x0014: "map delta",
    0x0016: "keepalive", 0x0018: "group", 0x0020: "turf grid", 0x0024: "object look", 0x0026: "appearance",
    0x0027: "text output", 0x0033: "image create", 0x0034: "image delete", 0x0035: "image modify",
    0x0037: "client timing", 0x0038: "client binding", 0x0039: "input resolved", 0x003b: "client config",
    0x003e: "map bounds and view", 0x003f: "input choices", 0x0061: "map grid", 0x0062: "input prompt",
    0x006a: "stat panel", 0x006c: "flick", 0x006d: "sound", 0x006e: "mob gone", 0x006f: "object gone",
    0x0070: "client dir", 0x0071: "own mob", 0x0072: "world info", 0x0076: "screen objects", 0x0079: "link",
    0x0084: "browse", 0x0086: "area look", 0x0087: "area gone", 0x008d: "client script", 0x0090: "sync marker",
    0x0092: "alert", 0x009f: "resource", 0x00a7: "output", 0x00a8: "winset", 0x00a9: "winget",
    0x00af: "skin text", 0x00b1: "winclone", 0x00b2: "winshow", 0x00b4: "window clear", 0x00b6: "host text",
    0x00bf: "connection test", 0x00c7: "flick target", 0x00c8: "tile size", 0x00c9: "remote turf remove",
    0x00ca: "remote turf look", 0x00cb: "remote turf area", 0x00cd: "client ready",
    0x00d8: "vis_contents refresh", 0x00e2: "control_freak", 0x00ef: "skin resource", 0x00f0: "animation",
    0x00f1: "cell refresh", 0x00fc: "measure text", 0x00fd: "sound query", 0x00fe: "browse_rsc",
}
# Link upkeep: present or not by timing alone, nothing a player sees.
LINK_TYPES = {0x0016, 0x0090, 0x00bf}
# Types whose decoded fields the content layer compares: a difference in their count is packaging unless the
# content layer also reports one.
CONTENT_TYPES = {0x0011, 0x0027, 0x0033, 0x0034, 0x0035, 0x0037, 0x0038, 0x003b, 0x003e, 0x006a, 0x006c, 0x006d, 0x0070, 0x0071,
                 0x0076, 0x0084, 0x008d, 0x009f, 0x00a7, 0x00a8, 0x00a9, 0x00af, 0x00b1, 0x00b2, 0x00b4, 0x00e2, 0x00ef, 0x00f0, 0x00fe, 0x0092,
                 0x0062, 0x003f, 0x0079, 0x00c8, 0x0072}
# Map and appearance traffic: what a tile or an atom looks like. Its content is the map picture, which this
# comparison does not rebuild; counts and rates are compared.
MAP_TYPES = {0x0007, 0x0008, 0x0009, 0x0014, 0x0018, 0x0020, 0x0024, 0x0026, 0x0061, 0x006c, 0x006e, 0x006f,
             0x0086, 0x0087, 0x00c7, 0x00d8, 0x00f1}
ANIMATE_TARGETS = {1: "turf", 2: "object", 3: "mob", 4: "area", 5: "client", 13: "image", 0x3b: "filter"}


def type_name(typ):
    return f"0x{typ:04x} {TYPE_NAMES.get(typ, 'unknown')}"


def mask(text):
    """A text with what changes from run to run taken out: object references and numbers."""
    text = re.sub(r"\[0x[0-9a-fA-F]+\]", "[ref]", text)
    text = re.sub(r"\b[0-9a-f]{20,}\b", "<hash>", text)
    return re.sub(r"\d+(\.\d+)?", "#", text)


def strip_tags(html):
    text = re.sub(r"<[^>]*>", "", html)
    for entity, char in (("&nbsp;", " "), ("&quot;", '"'), ("&#39;", "'"), ("&lt;", "<"), ("&gt;", ">"), ("&amp;", "&")):
        text = text.replace(entity, char)
    return re.sub(r"\s+", " ", text).strip()


def clip(text, limit=90):
    return text if len(text) <= limit else text[:limit - 3] + "..."


class Run:
    """One record: frames with their phase, the script's notes, and the decoded client-visible events."""

    def __init__(self, folder, name):
        self.folder = Path(folder)
        self.name = name
        self.frames = []            # (phase, visit, ms, type, wire length, body or None)
        self.sent = Counter()       # (phase, type) of frames the player sent
        self.notes = []             # (phase, event, detail): marks that timed out, targets not found
        self.phases = []            # phase names in script order
        self.spans = defaultdict(float)   # phase -> seconds
        self.events = []            # (phase, kind, coarse, fine)
        self.states = defaultdict(dict)   # phase -> kind -> Counter of (coarse, fine) at the end of the phase
        self.unread = Counter()     # type -> bodies no reader could follow
        self.repeats = Counter()    # phase -> appearance definitions identical to the one the client already had
        self.verbs = set()          # verb names defined via 0x0011 in the session
        self.player_name = None     # randomized character name for this run, normalized to <player>
        self.server_marks = []
        self.visit_ends = {}        # visit -> end detail
        self.read()
        self.detect_player_name()
        self.decode()

    def detect_player_name(self):
        for _phase, _visit, _ms, typ, _length, body in self.frames:
            if body is None or typ not in (0x0027, 0x00a7):
                continue
            try:
                text = wire.text_output(body) if typ == 0x0027 else wire.output(body)[0]
                if typ == 0x00a7 and "%22" in text:
                    text = unquote_plus(text)
            except Exception:
                continue
            m = re.search(r"([A-Za-z][A-Za-z .'-]{1,40}) has assumed acting command of the vessel\.", strip_tags(text))
            if not m:
                m = re.search(r'([A-Za-z][A-Za-z .\'-]{1,40}) says, "Hello from the session script"', strip_tags(text))
            if m:
                self.player_name = m.group(1).strip()
                return

    def mask_text(self, text):
        if self.player_name and self.player_name in text:
            text = text.replace(self.player_name, "<player>")
        return mask(text)

    # ---- reading ----
    def read(self):
        path = self.folder / "client-sequence.jsonl"
        visit_phase = {}
        visit_begun = {}        # visit -> (phase, ms) of the open span
        visit_last_ms = {}      # visit -> last ms
        raw_frames = []         # (visit, seq_idx, phase, ms, typ, len, body)
        seq_idx = 0
        with path.open(encoding="utf-8") as stream:
            for line in stream:
                if not line.endswith("\n"):
                    break
                row = json.loads(line)
                visit = row.get("visit", 1)
                event = row.get("event")
                ms = row.get("ms", visit_last_ms.get(visit, 0.0))
                if event == "connect":
                    phase = ("login" if visit == 1 else
                             "relogin" if visit == 2 else
                             "replace_login" if visit == 3 else f"relogin_{visit}")
                    visit_phase[visit] = phase
                    self.enter(phase)
                    visit_begun[visit] = (phase, 0.0)
                    visit_last_ms[visit] = 0.0
                    continue
                if event == "end":
                    self.visit_ends[visit] = row.get("detail", "")
                    if visit in visit_begun:
                        p0, ms0 = visit_begun.pop(visit)
                        self.spans[p0] += max(0.0, (visit_last_ms.get(visit, ms0) - ms0) / 1000.0)
                    continue
                phase = visit_phase.get(visit, "login")
                if event == "mark":
                    if visit in visit_begun:
                        p0, ms0 = visit_begun[visit]
                        self.spans[p0] += max(0.0, (ms - ms0) / 1000.0)
                    phase = row["detail"]
                    visit_phase[visit] = phase
                    self.enter(phase)
                    visit_begun[visit] = (phase, ms)
                elif event == "server-mark":
                    self.server_marks.append((phase, row["detail"].split()[1] if len(row["detail"].split()) > 1 else row["detail"]))
                elif event:
                    self.notes.append((phase, event, row["detail"]))
                else:
                    typ = int(row["type"], 16)
                    if row["dir"] == "c2s":
                        self.sent[(phase, typ)] += 1
                    else:
                        body = bytes.fromhex(row["hex"]) if "hex" in row else None
                        raw_frames.append((visit, seq_idx, phase, ms, typ, row["len"], body))
                        seq_idx += 1
                visit_last_ms[visit] = max(visit_last_ms.get(visit, 0.0), ms)
        for visit, (p0, ms0) in visit_begun.items():
            self.spans[p0] += max(0.0, (visit_last_ms.get(visit, ms0) - ms0) / 1000.0)
        raw_frames.sort(key=lambda item: (item[0], item[1]))
        self.frames = [(phase, visit, ms, typ, length, body) for visit, _idx, phase, ms, typ, length, body in raw_frames]

    def enter(self, phase):
        if phase not in self.phases:
            self.phases.append(phase)

    # ---- decoding ----
    def decode(self):
        looks = {}            # appearance id -> body
        decoded = {}          # body -> dict or None
        wide = False
        static_res = None     # initial static resource count from 0x003b
        screen = []           # the client's screen list: dicts of kind, ref, look
        images = {}           # image id -> coarse text
        client_look = None
        pointer = None
        explicit_eye = None
        verbs = set()
        phase_of_last = None
        # Track animated target alpha ranges per phase to catch colour-matrix alpha drops
        # even when descent step counts vary between runs.
        anim_chains = defaultdict(list)  # (target, ref) -> list of (plane, layer, has_matrix, shown_alpha)

        def look(look_id):
            body = looks.get(look_id)
            if body is None:
                return None
            if body not in decoded:
                try:
                    decoded[body] = wire.appearance(body, wide)
                except (wire.Short, UnicodeDecodeError, IndexError):
                    decoded[body] = None
            return decoded[body]

        def bucket_alpha(v):
            if v <= 5:
                return 0
            if v >= 250:
                return 255
            return int(round(v / 25.0) * 25)

        def snapshot(phase):
            if phase is None:
                return
            rows = Counter()
            for item in screen:
                a = look(item["look"])
                rows[screen_text(a, self.mask_text)] += 1
            self.states[phase]["screen object"] = rows
            if anim_chains:
                by_layer = defaultdict(list)
                for (target, _ref), pts in anim_chains.items():
                    if not pts:
                        continue
                    plane, layer, has_matrix, _ = pts[-1]
                    alphas = [p[3] for p in pts]
                    by_layer[(target, plane, layer, has_matrix)].append(alphas)
                for (target, plane, layer, has_matrix), chains in sorted(by_layer.items()):
                    fades = any((max(c) - min(c)) >= 10 for c in chains)
                    min_b = min(bucket_alpha(min(c)) for c in chains)
                    max_b = max(bucket_alpha(max(c)) for c in chains)
                    end_b = sorted({bucket_alpha(c[-1]) for c in chains})
                    self.event(phase, "animated alpha",
                               f"on a {target} | plane {plane} layer {layer:.4g} | matrix={has_matrix}",
                               f"fades={fades} min={min_b} max={max_b} end={end_b}", once=True)
                anim_chains.clear()

        next_phase = 0
        for phase, _visit, _ms, typ, _length, body in self.frames:
            if phase != phase_of_last:
                if phase in self.phases[next_phase:]:
                    while self.phases[next_phase] != phase:
                        snapshot(self.phases[next_phase])
                        next_phase += 1
                else:
                    snapshot(phase_of_last)
                phase_of_last = phase
            if body is None:
                continue
            try:
                if typ == 0x0001:
                    wide = len(body) > 10 and bool(body[10] & 2)
                    # a new connection starts with an empty screen and no images
                    screen.clear()
                    images.clear()
                    looks.clear()
                    explicit_eye = None
                elif typ == 0x0007:
                    head = wire.worldstate_head(body)
                    if head["explicit_eye"] is not None and head["explicit_eye"] != explicit_eye:
                        explicit_eye = head["explicit_eye"]
                        self.event(phase, "eye mode", "explicit eye" if explicit_eye else "follows mob", "")
                    if head["flags"] & 0x08:
                        has_xy = head["eye_x"] is not None and head["eye_y"] is not None
                        f40 = ("area" if head.get("area_ref", 0) != 0 else "zero") if (head["flags"] & 0x40) else "none"
                        self.event(phase, "worldstate viewport",
                                   f"eye_xy={has_xy} f40={f40}",
                                   f"flags=0x{head['flags']:02x}")
                elif typ == 0x0026:
                    look_id = int.from_bytes(body[:4], "little")
                    if looks.get(look_id) == body:
                        self.repeats[phase] += 1
                    looks[look_id] = body
                    a = look(look_id)
                    if a and a.get("filters"):
                        kinds = ",".join(filter_coarse(f) for f in a["filters"])
                        self.event("session", "look with filters", f"plane {a['plane']} | {mask(a['name']) or '(unnamed)'} | filter kinds {kinds}",
                                   json.dumps([clean_filter(f, static_res) for f in a["filters"]], sort_keys=True), once=True)
                elif typ == 0x0027:
                    text = wire.text_output(body)
                    plain = strip_tags(text)
                    self.event(phase, "text output", clip(self.mask_text(plain), 80), self.mask_text(plain))
                elif typ == 0x0076:
                    for op in wire.hud(body):
                        if op["op"] == "remove":
                            del screen[op["pos"]:op["pos"] + op["count"]]
                        elif op["op"] == "add":
                            screen.append(op)
                        else:
                            for index, item in enumerate(screen):
                                if (item["kind"], item["ref"]) == (op["kind"], op["ref"]):
                                    screen[index] = op
                elif typ in (0x0033, 0x0035):
                    im = wire.image(body)
                    text = image_text(look(im["look"]), im, static_res)
                    if typ == 0x0033 or im["image"] not in images:
                        self.event(phase, "image shown", *text)
                    elif images[im["image"]] != text:
                        self.event(phase, "image changed", *text)
                    images[im["image"]] = text
                elif typ == 0x0034:
                    r = wire.R(body)
                    while not r.empty():
                        gone = images.pop(r.u32(), None)
                        if gone:
                            self.event(phase, "image removed", *gone)
                elif typ == 0x00f0:
                    a = wire.animate(body)
                    target = ANIMATE_TARGETS.get(a["kind"], f"kind {a['kind']}")
                    self.event(phase, "animation target kind", f"on a {target}", "", once=True)
                    steps = []
                    for s in a["steps"]:
                        before_l = look(s["frm"])
                        after_l = look(s["to"])
                        steps.append(step_text(s, before_l, after_l))
                        if after_l is not None:
                            anim_chains[(target, a["ref"])].append(
                                (after_l["plane"], round(after_l["layer"], 3),
                                 after_l.get("color_matrix") is not None, wire.shown_alpha(after_l))
                            )
                    loops = sorted({s["loop"] for s in a["steps"]})
                    self.event(phase, "animation", f"on a {target} | {len(a['steps'])} step(s) | loop {','.join(map(str, loops)) or '-'}",
                               " ; ".join(steps))
                elif typ == 0x006c:
                    fl = wire.flick(body)
                    fk = {0: "mob", 1: "turf", 2: "obj", 3: "mob", 4: "area"}.get(fl["kind"], f"kind {fl['kind']}")
                    if fl["mode"] == 0:
                        self.event(phase, "flick", f"state {fl['state']!r} | {fk}", f"icon 0x{fl['icon']:x}")
                    else:
                        self.event(phase, "flick", f"resource 0x{fl['ordinal']:x} | {fk}", f"mode {fl['mode']}")
                elif typ == 0x006d:
                    s = wire.sound(body)
                    ch = "dyn" if 1 <= s["channel"] <= 1009 else str(s["channel"])
                    if s["file"] == 0xffff:
                        what = "stop/update"
                    elif ch in ("dyn", "1010", "1018"):
                        what = "voice" if ch == "1010" else ("ambience" if ch == "1018" else "play")
                    else:
                        what = f"file 0x{s['file']:x}"
                    fine_file = "" if ch == "1010" else f"file 0x{s['file']:x} "
                    self.event(phase, "sound", f"{what} | ch {ch} | status {s['status']} | repeat {s['repeat']}",
                               f"{fine_file}vol {s['volume']} pan {s['pan']} env {s['environment']} pos {bool(s.get('pos'))} echo {bool(s.get('echo'))}")
                elif typ == 0x006a:
                    sp = wire.stat_panel(body)
                    rows_brief = [(n, v[0]) for n, v, _ in sp["rows"]]
                    self.event(phase, "stat panel",
                               f"flags 0x{sp['flags']:02x} | tabs {sp['tabs']} | sel {sp['selected']} | rows {len(sp['rows'])} | clears {len(sp['clears'])}",
                               json.dumps(rows_brief))
                elif typ == 0x0037:
                    t = wire.timing(body)
                    self.event(phase, "client timing", f"tick {t['tick_ms']}ms frame {t['frame_ms']}ms", "")
                elif typ == 0x003b:
                    c = wire.config(body)
                    if static_res is None:
                        static_res = c["resource_count"]
                    self.event(phase, "client config",
                               f"switches {c['switches']} flags 0x{c['format_flags']:08x} local {c['local']}/{c['local2']} verb_cat {c['verb_category']!r}",
                               f"ver {c['server_ver']} min {c['min_client']} has_build {c.get('build') is not None} res {c['resource_count']}")
                elif typ == 0x003e:
                    b = wire.bounds(body)
                    self.event(phase, "map bounds and view",
                               f"world {b['world'][0]}x{b['world'][1]} win {b['window'][0]}x{b['window'][1]} view {b['view'][0]}x{b['view'][1]} inner {b['inner'][0]}x{b['inner'][1]}",
                               f"markers {b['markers']}")
                elif typ == 0x00c8:
                    t = wire.tile_size(body)
                    self.event(phase, "tile size", f"{t['width']}x{t['height']} format 0x{t['map_format']:04x}", "")
                elif typ == 0x0071:
                    ref = wire.R(body).u32()
                    self.event(phase, "own mob", "bound" if ref != 0xffff else "none", "")
                elif typ == 0x0072:
                    info = wire.world_info(body)
                    self.event(phase, "world info", f"has_name={bool(info['name'])}", info["name"])
                elif typ == 0x00af:
                    sk = wire.skin_text(body)
                    self.event(phase, "skin text", f"{len(sk['dmf'])} bytes | control_freak {sk['control_freak']} | hub {sk['hub']!r}", "")
                elif typ == 0x00ef:
                    sk = wire.skin_res(body)
                    self.event(phase, "skin resource", f"has_res {sk['res_id'] != 0xffffffff} | control_freak {sk['control_freak']} | hub {sk['hub']!r}", f"res 0x{sk['res_id']:08x}")
                elif typ == 0x008d:
                    self.event(phase, "client script", f"{len(body)} bytes", "")
                elif typ == 0x00b1:
                    t1, t2 = wire.two_strings(body)
                    self.event(phase, "winclone", f"{mask(t1)} -> {mask(t2)}", f"{t1} -> {t2}")
                elif typ == 0x00b2:
                    ws = wire.winshow(body)
                    self.event(phase, "winshow", f"{mask(ws['window'])} show={ws['show']}", f"{ws['window']} show={ws['show']}")
                elif typ == 0x00b4:
                    ctl = wire.single_string(body)
                    self.event(phase, "window clear", mask(ctl), ctl)
                elif typ == 0x0079:
                    url = wire.single_string(body)
                    self.event(phase, "link", clip(mask(url), 80), url)
                elif typ == 0x00a8:
                    control, params = wire.two_strings(body)
                    names = sorted({part.split("=", 1)[0].strip() for part in re.split(r"(?<!\\);", params) if "=" in part})
                    self.event(phase, "winset", f"{mask(control) or '(no control)'} | {' '.join(names)}", f"{control} | {params}")
                elif typ == 0x00a9:
                    control, params = wire.two_strings(body)
                    self.event(phase, "winget", f"{mask(control)} | {mask(params)}", f"{control} | {params}")
                elif typ == 0x0084:
                    page, options, close = wire.browse(body)
                    window = re.search(r"window=([^;&]*)", options)
                    name = window.group(1) if window else "(no window)"
                    kind = "browse closes" if close or not page else "browse"
                    self.event(phase, kind, name, f"{options} | page {len(page)} bytes")
                elif typ == 0x00a7:
                    text, control = wire.output(body)
                    text = text.rstrip("\n")
                    if control == HARNESS_CONTROL:
                        continue
                    for kind, coarse, fine in output_events(text, control, self.mask_text):
                        self.event(phase, kind, coarse, fine)
                elif typ == 0x00fe:
                    for _resource, name in wire.browse_rsc(body):
                        self.event(phase, "file sent for a page", mask(name), name)
                elif typ == 0x009f:
                    offer = wire.resource_offer(body)
                    if offer["pkt"] == 0:
                        name = offer["name"].strip()
                        action = offer["action"]
                        self.event(phase, "resource offer", f"{action} | {name}",
                                   f"compressed={offer['compressed']} plain={offer['plain_size']}")
                elif typ == 0x0011:
                    r = wire.R(body)
                    while not r.empty():
                        _ = r.u32() if wide else r.u16()
                        name = r.cstr()
                        verbs.add(name)
                        self.verbs.add(name)
                        # the rest of a definition (category, flags) is not compared
                        break
                elif typ in SIMPLE:
                    for kind, coarse, fine in SIMPLE[typ](body):
                        self.event(phase, kind, coarse, fine)
                elif typ == 0x0038:
                    client_look, mob_fine = clientbind(body)
                    self.event(phase, "client binding", "sent", mob_fine)
                elif typ in CONTENT_TYPES:
                    self.event(phase, type_name(typ), "sent", body.hex()[:120])
                if typ in (0x0026, 0x0038) and client_look is not None:
                    a = look(client_look)
                    if a is not None:
                        now = pointer_text(a)
                        if now != pointer:
                            pointer = now
                            self.event(phase, "mouse pointer", now, "")
            except (wire.Short, ValueError, IndexError, UnicodeDecodeError):
                self.unread[typ] += 1
        while next_phase < len(self.phases):
            snapshot(self.phases[next_phase])
            next_phase += 1

    def event(self, phase, kind, coarse, fine, once=False):
        if once:
            key = (phase, kind, coarse)
            if key in self._once():
                return
            self._once().add(key)
        self.events.append((phase, kind, coarse, fine))

    def _once(self):
        if not hasattr(self, "_seen"):
            self._seen = set()
        return self._seen

    # ---- views ----
    def counts(self):
        """(phase, type) -> (messages, bytes), harness marks left out."""
        table = defaultdict(lambda: [0, 0])
        for phase, _visit, _ms, typ, length, body in self.frames:
            if typ == 0x00a7 and body is not None and body.endswith(HARNESS_CONTROL.encode() + b"\0"):
                continue
            row = table[(phase, typ)]
            row[0] += 1
            row[1] += length
        return table

    def first_seen(self, phase):
        order = []
        for at, _visit, _ms, typ, _length, _body in self.frames:
            if at == phase and typ not in order and typ not in LINK_TYPES:
                order.append(typ)
        return order

    def longest_gap(self, phases):
        worst = 0.0
        last = None
        for phase, visit, ms, _typ, _length, _body in self.frames:
            if phase not in phases:
                last = None
                continue
            if last and last[0] == (phase, visit):
                worst = max(worst, ms - last[1])
            last = ((phase, visit), ms)
        return worst


def screen_text(a, masker=mask):
    if a is None:
        return ("(look not sent)", "")
    name = a["name"] or a["icon_state"] or "(unnamed)"
    return (f"{masker(name)} at {a['screen_loc'] or '(no screen_loc)'}",
            f"state {a['icon_state']!r} plane {a['plane']} layer {a['layer']:.4g} alpha {wire.shown_alpha(a):.0f}")


def look_brief(a):
    if a is None:
        return "look not sent"
    parts = [f"plane {a['plane']}", f"layer {a['layer']:.3g}"]
    if a["maptext"]:
        parts.append(f"text {clip(mask(strip_tags(a['maptext'])), 40)!r}")
    elif a["name"]:
        parts.append(f"name {mask(a['name'])!r}")
    return " ".join(parts)


def icon_label(icon_id, static_res):
    if icon_id in (0xffff, 0xffffffff):
        return "none"
    if static_res is not None and icon_id >= static_res:
        return "dynamic"
    return f"static:{icon_id}"


def clean_num(v):
    if isinstance(v, float):
        return 0.0 if v == 0.0 else v
    if isinstance(v, list):
        return [clean_num(x) for x in v]
    return v


def filter_coarse(f):
    k = str(f["kind"])
    if f["kind"] in (7, 8, 13):
        if f.get("icon") not in (None, 0xffff, 0xffffffff):
            return f"{k}(icon)"
        if f.get("name"):
            return f"{k}(src)"
        return f"{k}(no_icon)"
    return k


def clean_filter(f, static_res):
    out = {}
    for k, v in f.items():
        if k == "id":
            continue
        if k == "icon":
            out[k] = icon_label(v, static_res)
        else:
            out[k] = clean_num(v)
    return out


def image_text(a, im, static_res=None):
    attached = {7: "a turf", 1: "an object", 2: "a mob", 4: "an area", 0: "nothing"}.get(im["loc_kind"], f"kind {im['loc_kind']}")
    if a is None:
        return (f"on {attached} | look not sent", "")
    fine = f"icon {icon_label(a['icon'], static_res)} state {a['icon_state']!r} alpha {wire.shown_alpha(a):.0f} pixel {a['pixel']} transform {rounded(a['transform'])}"
    return (f"on {attached} | {look_brief(a)}", fine)


def rounded(values, digits=2):
    return None if values is None else [round(v, digits) for v in values]


def step_text(s, before, after):
    """One animation step: its time, easing and loop, and what the look changes to."""
    parts = [f"{s['time']:.3g} ds", f"easing {s['easing']}"]
    if s["flags"]:
        parts.append(f"flags 0x{s['flags']:x}")
    if after is None:
        parts.append("to a look not sent" if s["to"] != 0xffff else "no look")
        return " ".join(parts)
    changes = []
    for field, show in (("transform", rounded), ("pixel", lambda v: v), ("color", lambda v: v), ("layer", lambda v: round(v, 3)),
                        ("plane", lambda v: v), ("dir", lambda v: v), ("icon_state", lambda v: v), ("maptext_offset", lambda v: v),
                        ("color_matrix", lambda v: "matrix" if v else None)):
        new = after.get(field)
        if before is None or before.get(field) != new:
            changes.append(f"{field} {show(new)}")
    if before is not None and wire.shown_alpha(before) != wire.shown_alpha(after):
        changes.append(f"alpha {wire.shown_alpha(after):.0f}")
    old_filters = (before or {}).get("filters")
    if after.get("filters") != old_filters:
        changes.append("filters " + json.dumps([{k: v for k, v in f.items() if k not in ("id", "mask", "flags")} for f in after.get("filters") or []], sort_keys=True))
    parts.append("to " + (", ".join(changes) if changes else "the same look"))
    return " ".join(parts)


def pointer_text(a):
    shown = []
    for value in a["pointers"]:
        shown.append("a custom icon" if isinstance(value, tuple) else f"built-in {value}")
    return "pointers " + " / ".join(shown) + (f" | icon {a['icon_ref']}" if a["icon_ref"] not in (0, 0xffff, 0xffffffff) else "")


def clientbind(body):
    r = wire.R(body)
    rest = body.hex()
    look = None
    # [client look u32] leads the body; the rest binds the client to its mob and eye (see SIMPLE readers)
    if len(body) >= 4:
        look = r.u32()
    return look, f"{len(body)} bytes {rest[8:]}"


def output_events(text, control, masker=mask):
    """What an output() shows: a chat line, a tgui message, a stat panel message, or plain text."""
    if ":" not in control:
        plain = strip_tags(text)
        return [("output", f"to {control or 'the default output'} | {clip(masker(plain), 70)}", masker(plain))]
    try:
        message = json.loads(unquote_plus(text))
    except ValueError:
        return [("page call", f"{mask(control)} | {len(text)} bytes not JSON", clip(text, 200))]
    if not isinstance(message, dict):
        return [("page call", f"{mask(control)} | {type(message).__name__}", clip(text, 200))]
    kind = str(message.get("type"))
    payload = message.get("payload")
    window = control.split(":")[0].split(".")[0]
    if kind == "chat/message":
        if isinstance(payload, str):
            try:
                payload = json.loads(payload)
            except ValueError:
                pass
        if isinstance(payload, dict):
            content = payload.get("content", payload)
            if isinstance(content, dict):
                shown = strip_tags(str(content.get("html") or content.get("text") or ""))
                return [("chat line", f"{content.get('type', 'untyped')} | {clip(masker(shown), 80)}", masker(shown))]
    if window == "statbrowser":
        return [("stat panel message", kind, clip(mask(json.dumps(payload, sort_keys=True)), 300))]
    if isinstance(payload, dict) and isinstance(payload.get("config"), dict):
        config = payload["config"]
        interface = (config.get("interface") or {}).get("name") if isinstance(config.get("interface"), dict) else config.get("interface")
        data = sorted((payload.get("data") or {}).keys()) if isinstance(payload.get("data"), dict) else []
        static = sorted((payload.get("static_data") or {}).keys()) if isinstance(payload.get("static_data"), dict) else []
        return [("tgui window message", f"{interface} | {kind} | status {config.get('status')}",
                 f"title {config.get('title')!r} data {data} static {static}")]
    return [("page message", f"{mask(window)} | {kind}", clip(mask(json.dumps(payload, sort_keys=True)), 200))]


def hex_event(name):
    def read(body):
        return [(name, body.hex(), "")]
    return read


# Small fixed bodies whose every byte is client-visible state: compared as they are.
SIMPLE = {
    0x0070: hex_event("client dir"),
    0x00e2: hex_event("control_freak"),
}


# ---------------------------------------------------------------- comparison

class Finding:
    def __init__(self, ident, layer, cls, title, stock="", ours="", detail=""):
        self.id = ident
        self.layer = layer
        self.cls = cls
        self.title = title
        self.stock = stock
        self.ours = ours
        self.detail = detail
        self.reason = ""
        self.listed = False

    def row(self):
        return {"id": self.id, "layer": self.layer, "class": self.cls, "title": self.title, "stock": self.stock,
                "ours": self.ours, "detail": self.detail, "reason": self.reason, "in_allow_list": self.listed}


def slug(text):
    return re.sub(r"[^A-Za-z0-9#._-]+", "_", text).strip("_")[:80]


def band(values):
    return min(values), max(values)


def outside(ours, low, high, slack):
    return ours < low - slack or ours > high + slack


class Comparison:
    def __init__(self, stocks, ours):
        self.stocks = stocks
        self.ours = ours
        self.findings = []
        self.noise = defaultdict(list)      # layer -> examples of what the stock runs disagree on
        self.tables = {}

    def add(self, *args, **kwargs):
        self.findings.append(Finding(*args, **kwargs))

    def phases(self):
        return [p for p in self.stocks[0].phases if p in self.ours.phases and all(p in s.phases for s in self.stocks)]

    # ---- script ----
    def script(self):
        for run in (*self.stocks, self.ours):
            for phase, event, detail in run.notes:
                self.add(f"script/{run.name}/{event}/{slug(detail)}@{phase}", "script", "invalid",
                         f"{run.name}: {event} {detail!r} in phase {phase}",
                         detail="the script could not do this step on this server; the phase is not comparable")
        expected = self.stocks[0].phases
        for run in (*self.stocks[1:], self.ours):
            if run.phases != expected:
                missing = [p for p in expected if p not in run.phases]
                self.add(f"script/{run.name}/phases", "script", "invalid", f"{run.name} did not reach every phase",
                         detail=f"missing: {missing}")
        rows = []
        for phase in self.phases():
            for typ in sorted({t for run in (*self.stocks, self.ours) for (p, t) in run.sent if p == phase}):
                stock = [s.sent[(phase, typ)] for s in self.stocks]
                ours = self.ours.sent[(phase, typ)]
                low, high = band(stock)
                if outside(ours, low, high, 0):
                    rows.append((phase, typ, stock, ours))
        for visit in sorted({v for run in (*self.stocks, self.ours) for v in run.visit_ends}):
            s_ends = [s.visit_ends.get(visit, "") for s in self.stocks]
            o_end = self.ours.visit_ends.get(visit, "")
            if len(set(s_ends)) == 1 and o_end != s_ends[0]:
                self.add(f"content/visit_end/differs/visit_{visit}", "content", "a",
                         f"visit {visit} close reason differs",
                         stock=s_ends[0] or "(still open)", ours=o_end or "(still open)")
        self.tables["sent"] = rows

    # ---- types ----
    def types(self):
        def seen(run):
            return {typ for (_phase, typ) in run.counts()}
        stock_all = set.intersection(*(seen(s) for s in self.stocks))
        stock_any = set.union(*(seen(s) for s in self.stocks))
        ours = seen(self.ours)
        for typ in sorted(stock_all - ours):
            total = [sum(n for (p, t), (n, _b) in s.counts().items() if t == typ) for s in self.stocks]
            cls = "c" if typ in LINK_TYPES else "a"
            self.add(f"types/missing/0x{typ:04x}", "types", cls, f"the engine never sends {type_name(typ)}",
                     stock=f"{'/'.join(map(str, total))} in the session", ours="0")
        for typ in sorted(ours - stock_any):
            total = sum(n for (p, t), (n, _b) in self.ours.counts().items() if t == typ)
            cls = "c" if typ in LINK_TYPES else "a"
            self.add(f"types/extra/0x{typ:04x}", "types", cls, f"only the engine sends {type_name(typ)}",
                     stock="0", ours=f"{total} in the session")
        for typ in sorted(stock_any - stock_all):
            self.noise["types"].append(f"{type_name(typ)} appears in one stock run only")

    # ---- counts ----
    def counts(self):
        tables = [s.counts() for s in self.stocks]
        mine = self.ours.counts()
        rows = []
        for phase in self.phases():
            if session.variable(phase):
                continue
            types = sorted({t for table in (*tables, mine) for (p, t) in table if p == phase})
            for typ in types:
                if typ in LINK_TYPES:
                    continue
                stock = [table[(phase, typ)][0] if (phase, typ) in table else 0 for table in tables]
                ours = mine[(phase, typ)][0] if (phase, typ) in mine else 0
                low, high = band(stock)
                spread = high - low
                slack = max(2, math.ceil(0.25 * high), spread)
                if not outside(ours, low, high, slack):
                    if spread > max(2, 0.25 * high):
                        self.noise["counts"].append(f"{type_name(typ)} in {phase}: stock {stock}")
                    continue
                rows.append((phase, typ, stock, ours))
        self.tables["counts"] = rows
        by_type = defaultdict(list)
        for phase, typ, stock, ours in rows:
            by_type[typ].append((phase, stock, ours))
        for typ, items in sorted(by_type.items()):
            more = sum(1 for _p, stock, ours in items if ours > max(stock))
            fewer = len(items) - more
            absent = [p for p, stock, ours in items if ours == 0]
            added = [p for p, stock, ours in items if max(stock) == 0]
            cls = "b"
            if typ not in CONTENT_TYPES and typ not in MAP_TYPES and (absent or added):
                cls = "a"
            shown = "; ".join(f"{p} {'/'.join(map(str, stock))} vs {ours}" for p, stock, ours in items[:8])
            self.add(f"counts/0x{typ:04x}", "counts", cls,
                     f"{type_name(typ)}: count differs in {len(items)} phase(s) ({more} more, {fewer} fewer)",
                     stock="see detail", ours="see detail", detail=shown + (" ..." if len(items) > 8 else ""))
        rep_rows = []
        for phase in self.phases():
            stock = [s.repeats[phase] for s in self.stocks]
            ours = self.ours.repeats[phase]
            if outside(ours, *band(stock), max(2, band(stock)[1] - band(stock)[0])):
                rep_rows.append((phase, stock, ours))
        self.tables["repeats"] = rep_rows
        if rep_rows:
            total_stock = [sum(s.repeats.values()) for s in self.stocks]
            self.add("counts/appearance-resent", "counts", "a",
                     "appearance definitions sent again with the same id and the same bytes",
                     stock=f"{'/'.join(map(str, total_stock))} in the session", ours=f"{sum(self.ours.repeats.values())} in the session",
                     detail="; ".join(f"{p} {'/'.join(map(str, stock))} vs {ours}" for p, stock, ours in rep_rows[:10]))

    # ---- order ----
    def order(self):
        rows = []
        for phase in ("login", "joined", "relogin", "replace_login"):
            if phase not in self.phases():
                continue
            orders = [s.first_seen(phase) for s in self.stocks]
            ours = self.ours.first_seen(phase)
            common = [t for t in orders[0] if all(t in o for o in orders) and t in ours]

            def before(order):
                index = {t: i for i, t in enumerate(order)}
                return {(a, b) for a in common for b in common if a != b and index[a] < index[b]}
            stable = set.intersection(*(before(o) for o in orders))
            swapped = sorted((a, b) for (a, b) in stable if (b, a) in before(ours))
            moved = Counter()
            for a, b in swapped:
                moved[a] += 1
                moved[b] += 1
            rows.append((phase, [f"0x{t:04x}" for t in orders[0]], [f"0x{t:04x}" for t in ours], len(swapped)))
            if swapped:
                worst = ", ".join(f"{type_name(t)} ({n})" for t, n in moved.most_common(6))
                self.add(f"order/{phase}", "order", "b", f"first appearance order differs in phase {phase}: {len(swapped)} pair(s) swapped",
                         stock=" ".join(f"{t:04x}" for t in orders[0]), ours=" ".join(f"{t:04x}" for t in ours),
                         detail=f"types in the most swapped pairs: {worst}")
        self.tables["order"] = rows

    # ---- rates ----
    def rates(self):
        rows = []
        gaps = []
        for group, names in session.RATE_PHASES.items():
            names = [n for n in names if n in self.phases()]
            if not names:
                continue

            def rate(run):
                seconds = sum(run.spans[n] for n in names) or 1.0
                table = defaultdict(lambda: [0.0, 0.0])
                for (phase, typ), (count, size) in run.counts().items():
                    if phase in names and typ not in LINK_TYPES:
                        table[typ][0] += count / seconds
                        table[typ][1] += size / seconds
                        table["all"][0] += count / seconds
                        table["all"][1] += size / seconds
                return table
            stock = [rate(s) for s in self.stocks]
            ours = rate(self.ours)
            gaps.append((group, [round(s.longest_gap(names)) for s in self.stocks], round(self.ours.longest_gap(names))))
            for typ in sorted({t for table in (*stock, ours) for t in table}, key=lambda t: (t == "all", t if t != "all" else 0)):
                s_rate = [table[typ][0] if typ in table else 0.0 for table in stock]
                o_rate = ours[typ][0] if typ in ours else 0.0
                s_bytes = [table[typ][1] if typ in table else 0.0 for table in stock]
                o_bytes = ours[typ][1] if typ in ours else 0.0
                low, high = band(s_rate)
                differs = o_rate > high * 1.5 + 1.0 or o_rate < low / 1.5 - 1.0
                rows.append((group, typ, s_rate, o_rate, s_bytes, o_bytes, differs))
                if differs and typ != "all":
                    factor = f"{o_rate / high:.1f} times" if high > 0 else "stock sends none"
                    self.add(f"rates/{group}/0x{typ:04x}", "rates", "b",
                             f"while {group}: {type_name(typ)} at {o_rate:.1f}/s against stock {low:.1f}-{high:.1f}/s ({factor})",
                             stock=f"{low:.1f}-{high:.1f}/s, {min(s_bytes):.0f}-{max(s_bytes):.0f} B/s", ours=f"{o_rate:.1f}/s, {o_bytes:.0f} B/s")
        self.tables["rates"] = rows
        self.tables["gaps"] = gaps

    # ---- content ----
    def content(self):
        def tally(run, by_phase):
            table = defaultdict(Counter)
            fine = defaultdict(list)
            for phase, kind, coarse, detail in run.events:
                key = (phase if by_phase else "", kind, coarse)
                table[(kind, coarse)][phase if by_phase else ""] += 1
                fine[key].append(detail)
            return table, fine
        stock = [tally(s, False) for s in self.stocks]
        ours, ours_fine = tally(self.ours, False)
        stock_phase = [tally(s, True)[0] for s in self.stocks]
        ours_phase = tally(self.ours, True)[0]
        keys = sorted({k for table, _f in stock for k in table} | set(ours))
        grouped = defaultdict(list)
        for key in keys:
            kind, coarse = key
            totals = [table[key][""] for table, _fine in stock]
            mine = ours[key][""]
            if len(set(totals)) > 1:
                # stock disagrees with itself on how many: only a clean absence or addition is held against the engine
                if mine == 0 and min(totals) > 0:
                    grouped[(kind, "missing")].append((coarse, totals, mine, key))
                else:
                    self.noise["content"].append(f"{kind}: {clip(coarse, 70)} (stock {totals}, engine {mine})")
                continue
            if mine != totals[0]:
                direction = "missing" if mine < totals[0] else "extra"
                grouped[(kind, direction)].append((coarse, totals, mine, key))
                continue
            if mine == 0:
                continue
            details = [sorted(fine[("", kind, coarse)]) for _table, fine in stock]
            if any(d != details[0] for d in details[1:]):
                self.noise["content"].append(f"{kind}: {clip(coarse, 70)} (same count, stock's own details differ)")
                continue
            mine_details = sorted(ours_fine[("", kind, coarse)])
            if mine_details != details[0]:
                pair = next(((a, b) for a, b in zip(details[0], mine_details) if a != b), ("", ""))
                grouped[(kind, "differs")].append((coarse, pair[0], pair[1], key))
        for (kind, direction), items in sorted(grouped.items()):
            if direction == "differs":
                for coarse, stock_text, ours_text, _key in items:
                    self.add(f"content/{slug(kind)}/differs/{slug(coarse)}", "content", "a", f"{kind} differs: {clip(coarse, 100)}",
                             stock=clip(stock_text, 400), ours=clip(ours_text, 400))
                continue
            verb = "the engine does not send" if direction == "missing" else "only the engine sends"
            for coarse, totals, mine, key in items:
                where = []
                for phase in self.stocks[0].phases:
                    s = [table[key][phase] for table in stock_phase]
                    o = ours_phase[key][phase]
                    if any(s) or o:
                        where.append(f"{phase} {'/'.join(map(str, s))} vs {o}")
                few = "" if (mine == 0 or max(totals) == 0) else " as often"
                self.add(f"content/{slug(kind)}/{direction}/{slug(coarse)}", "content", "a",
                         f"{verb}{few}: {kind}: {clip(coarse, 100)}", stock=f"{'/'.join(map(str, totals))}", ours=str(mine),
                         detail="; ".join(where[:6]) + (" ..." if len(where) > 6 else ""))
        self.states()
        self.verbs_diff()

    def verbs_diff(self):
        stock_all = set.intersection(*(s.verbs for s in self.stocks))
        stock_any = set.union(*(s.verbs for s in self.stocks))
        ours = self.ours.verbs
        for name in sorted(stock_all - ours):
            self.add(f"content/verb_defined/missing/{slug(name)}", "content", "a",
                     f"the engine never defines verb {name!r}", stock="defined in all stock runs", ours="never defined")
        extra = sorted(ours - stock_any)
        if extra:
            counts = "/".join(str(len(s.verbs)) for s in self.stocks)
            sample = ", ".join(repr(n) for n in extra[:10])
            self.add("content/verb_defined/extra_eager", "content", "b",
                     f"the engine pre-defines {len(extra)} extra unused DMB verb(s) at login",
                     stock=f"{counts} verbs defined lazily", ours=f"{len(ours)} verbs defined eagerly",
                     detail=f"examples: {sample}{' ...' if len(extra) > 10 else ''}")
        for name in sorted(stock_any - stock_all):
            self.noise["content"].append(f"verb defined in one stock run only: {name!r}")

    def states(self):
        phases = [p for p in self.phases() if not session.variable(p)]
        problems = defaultdict(lambda: defaultdict(list))
        for phase in phases:
            kinds = {k for run in (*self.stocks, self.ours) for k in run.states.get(phase, {})}
            for kind in kinds:
                tables = [run.states.get(phase, {}).get(kind, Counter()) for run in self.stocks]
                mine = self.ours.states.get(phase, {}).get(kind, Counter())

                def coarse(table):
                    out = Counter()
                    for (text, _fine), count in table.items():
                        out[text] += count
                    return out
                stock = [coarse(t) for t in tables]
                ours = coarse(mine)
                for text in set(ours) | {t for s in stock for t in s}:
                    counts = [s[text] for s in stock]
                    if len(set(counts)) > 1:
                        self.noise["content"].append(f"{kind} at the end of {phase}: {clip(text, 60)} (stock {counts})")
                        continue
                    if ours[text] != counts[0]:
                        problems[(kind, text)]["count"].append((phase, counts[0], ours[text]))
                        continue
                    fine = [sorted(f for (t, f), n in table.items() if t == text for _ in range(n)) for table in tables]
                    mine_fine = sorted(f for (t, f), n in mine.items() if t == text for _ in range(n))
                    if all(f == fine[0] for f in fine) and mine_fine != fine[0]:
                        problems[(kind, text)]["fine"].append((phase, fine[0][0] if fine[0] else "", mine_fine[0] if mine_fine else ""))
        for (kind, text), found in sorted(problems.items()):
            if found["count"]:
                phase, stock, ours = found["count"][0]
                direction = "missing" if ours < stock else "extra"
                verb = "the engine does not show" if ours < stock else "only the engine shows"
                self.add(f"content/{slug(kind)}/{direction}/{slug(text)}", "content", "a", f"{verb}: {kind}: {clip(text, 100)}",
                         stock=str(stock), ours=str(ours),
                         detail=f"at the end of {len(found['count'])} phase(s), first {phase}")
            elif found["fine"]:
                phase, stock, ours = found["fine"][0]
                self.add(f"content/{slug(kind)}/differs/{slug(text)}", "content", "a", f"{kind} differs: {clip(text, 100)}",
                         stock=clip(stock, 300), ours=clip(ours, 300),
                         detail=f"at the end of {len(found['fine'])} phase(s), first {phase}")

    def unread(self):
        for run in (*self.stocks, self.ours):
            for typ, count in sorted(run.unread.items()):
                self.add(f"unread/{run.name}/0x{typ:04x}", "content", "invalid",
                         f"{run.name}: {count} {type_name(typ)} bodies the reader could not follow",
                         detail="their content is not compared; fix the reader in clientdiff/wire.py")

    def run(self):
        self.script()
        self.types()
        self.counts()
        self.order()
        self.rates()
        self.content()
        self.unread()
        return self


def apply_allow(findings, allow_path):
    entries = json.loads(allow_path.read_text(encoding="utf-8-sig")) if allow_path and allow_path.is_file() else []
    used = [False] * len(entries)
    for finding in findings:
        for index, entry in enumerate(entries):
            if fnmatch.fnmatchcase(finding.id, entry["match"]):
                used[index] = True
                finding.listed = True
                finding.reason = entry["reason"]
                if finding.cls != "invalid":
                    finding.cls = entry.get("class", finding.cls)
                break
    stale = [entry for entry, hit in zip(entries, used) if not hit]
    return stale


LAYER_NOTES = {
    "script": "Did the player do the same things. Ignores nothing: a step the script could not do on one server "
              "(a HUD object or map object it did not find, a mark that never came) makes that phase incomparable.",
    "types": "Which message types appear at all in the session. Ignores how many, when and what they carry. "
             "Keepalive, sync marker and connection test are link upkeep and are left out.",
    "counts": "Messages of each type per phase of the script. Ignores content and order. Phases that last as long "
              "as the server needs (names ending in _wait, login, relogin, quit, end) are left out, and a count is "
              "only reported when it is outside what the two stock runs showed by more than their own spread, 2 "
              "messages or a quarter of the count, whichever is largest.",
    "order": "The order in which message types first appear after login, after the join and after the return. "
             "Ignores counts and content; a pair of types counts only when both stock runs agree on its order.",
    "rates": "Messages and bytes per second per type, pooled over the walking phases, the idle phases and the "
             "phases where a key is held standing still. Ignores content; reported when the engine is above 1.5 "
             "times stock's higher rate plus 1/s or below stock's lower rate over 1.5 minus 1/s.",
    "content": "Decoded fields of the messages that set what a client shows or plays: client timing, config, "
               "map bounds/view, tile size, world info, skin resource/text, screen objects (name, screen_loc, state, "
               "plane, layer, alpha at the end of every fixed phase), winset, winget, browser documents and sizes, "
               "files sent for pages, chat lines, plain text output, tgui and stat panel messages, legacy stat panel, "
               "sounds, flicks, animations (target kind, steps, times, end values, colour-matrix alpha ranges), "
               "images, looks that carry filters, the mouse pointer, and verb definitions (missing verbs vs eager "
               "pre-declaration). Ignores object reference numbers, numbers inside texts, the run's randomized "
               "character name (<player>) and station name, dynamic resource ordinals (>= initial resource count), "
               "dynamic sound channel allocator ids (1..1009), random voice/footstep/ambience SFX file rolls when "
               "stock runs disagree, and when in the session an event came (totals are compared; phases are shown). "
               "An item whose count differs between the two stock runs is noise, except when the engine never sends it at all.",
}


def write_report(comparison, stale, out, runs):
    findings = comparison.findings
    out.mkdir(parents=True, exist_ok=True)
    by_class = defaultdict(list)
    for finding in findings:
        by_class[finding.cls].append(finding)
    new = [f for f in by_class["a"] if not f.listed]
    lines = [f"{len(by_class['a'])} (a)-class differences ({len(new)} not in the allow-list), {len(by_class['b'])} (b), "
             f"{len(by_class['c'])} (c), {len(by_class['invalid'])} problems with the run itself.", ""]
    lines += ["Runs: " + "; ".join(f"{name} `{folder}`" for name, folder in runs), ""]
    titles = {"a": "(a) the engine omits or adds something a client would act on",
              "b": "(b) the same information, packaged differently",
              "c": "(c) noise", "invalid": "Problems with the run or the reader (nothing is concluded from these)"}
    for cls in ("invalid", "a", "b", "c"):
        if not by_class[cls]:
            continue
        lines += [f"## {titles[cls]}", ""]
        for finding in sorted(by_class[cls], key=lambda f: (f.layer, f.id)):
            mark = "" if cls != "a" else (" [allow-listed]" if finding.listed else " [NEW]")
            lines.append(f"- **{finding.title}**{mark}")
            lines.append(f"  - id `{finding.id}` (layer {finding.layer})")
            if finding.stock or finding.ours:
                lines.append(f"  - stock: {finding.stock}")
                lines.append(f"  - engine: {finding.ours}")
            if finding.detail:
                lines.append(f"  - {finding.detail}")
            if finding.reason:
                lines.append(f"  - {finding.reason}")
        lines.append("")
    if stale:
        lines += ["## Allow-list entries that matched nothing (fixed, or the id changed)", ""]
        lines += [f"- `{entry['match']}`: {entry['reason']}" for entry in stale] + [""]
    lines += ["## Layers and what each ignores", ""]
    for layer, note in LAYER_NOTES.items():
        examples = comparison.noise.get(layer, [])
        lines.append(f"- **{layer}**: {note}")
        if examples:
            lines.append(f"  - noise measured between the two stock runs: {len(examples)} item(s), for example: "
                         + "; ".join(examples[:5]))
    lines.append("")
    lines += ["## Rates (messages per second, stock run a / run b / engine)", ""]
    lines += ["| while | type | stock a | stock b | engine | stock B/s | engine B/s | |", "|---|---|---:|---:|---:|---:|---:|---|"]
    for group, typ, s_rate, o_rate, s_bytes, o_bytes, differs in comparison.tables.get("rates", []):
        if max(*s_rate, o_rate) < 0.2:
            continue
        name = "all types" if typ == "all" else type_name(typ)
        second = f"{s_rate[1]:.1f}" if len(s_rate) > 1 else ""
        lines.append(f"| {group} | {name} | {s_rate[0]:.1f} | {second} | {o_rate:.1f} | {max(s_bytes):.0f} | {o_bytes:.0f} | {'differs' if differs else ''} |")
    lines.append("")
    lines += ["Longest silence between two messages (ms): "
              + "; ".join(f"{group}: stock {'/'.join(map(str, stock))}, engine {ours}" for group, stock, ours in comparison.tables.get("gaps", [])), ""]
    lines += ["## Counts per phase outside what stock showed", "", "| phase | type | stock | engine |", "|---|---|---:|---:|"]
    for phase, typ, stock, ours in comparison.tables.get("counts", []):
        lines.append(f"| {phase} | {type_name(typ)} | {'/'.join(map(str, stock))} | {ours} |")
    lines.append("")
    if comparison.tables.get("sent"):
        lines += ["## What the player sent differently (a consequence of what it was sent, or a script problem)", "",
                  "| phase | type | stock | engine |", "|---|---|---:|---:|"]
        for phase, typ, stock, ours in comparison.tables["sent"]:
            lines.append(f"| {phase} | 0x{typ:04x} | {'/'.join(map(str, stock))} | {ours} |")
        lines.append("")
    lines += ["## Phases (seconds: stock a / stock b / engine)", ""]
    for phase in comparison.stocks[0].phases:
        spans = [f"{run.spans.get(phase, 0):.1f}" for run in (*comparison.stocks, comparison.ours)]
        lines.append(f"- {phase}{' (as long as the server needs)' if session.variable(phase) else ''}: {' / '.join(spans)}")
    (out / "report.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    (out / "report.json").write_text(json.dumps({
        "summary": {cls: len(items) for cls, items in by_class.items()}, "new_a": [f.id for f in new],
        "findings": [f.row() for f in findings], "stale_allow_entries": stale,
        "noise": {layer: items for layer, items in comparison.noise.items()},
    }, indent=1) + "\n", encoding="utf-8")
    return lines[0], new, by_class


def main(stock, stock2, ours, out, allow):
    stocks = [Run(stock, "stock a")] + ([Run(stock2, "stock b")] if stock2 else [])
    engine = Run(ours, "engine")
    comparison = Comparison(stocks, engine).run()
    stale = apply_allow(comparison.findings, allow)
    runs = [(run.name, run.folder) for run in (*stocks, engine)]
    first, new, by_class = write_report(comparison, stale, out, runs)
    print(first)
    for finding in new:
        print(f"  NEW (a): {finding.title}  [{finding.id}]")
    print(f"report: {out / 'report.md'}")
    if by_class["invalid"]:
        for finding in by_class["invalid"]:
            print(f"  PROBLEM: {finding.title}")
        return 2
    return 1 if new else 0
