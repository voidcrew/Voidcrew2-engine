"""Shared evidence model and installed DM reference inventory."""

from collections import Counter
from dataclasses import dataclass, field
from pathlib import Path
import re
import sys
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "tools/scripts"))
import dmref


@dataclass
class Row:
    id: str
    category: str
    label: str
    origin: str
    client: str = "no"
    observer: str = ""
    observer_ref: str = ""
    status: str = ""
    engine: str = ""
    reason: str = ""
    count: int | None = None
    binary_sites: int | None = None
    reads: int = 0
    writes: int = 0
    defaults: int = 0
    files: int = 0
    examples: list = field(default_factory=list)
    last_file: str = ""
    file_lines: dict = field(default_factory=dict,repr=False)
    access_examples: dict = field(default_factory=dict)
    tests: dict = field(default_factory=dict)
    tested_pass: int = 0
    tested_fail: int = 0
    client_check: str = ""
    visibility: int = 1

    def use(self, path, line, modes):
        first_file = path != self.last_file
        if first_file:
            self.file_lines.clear()
        previous = self.file_lines.get(line)
        self.file_lines[line] = modes if previous is None else previous | modes
        fresh = modes if previous is None else modes - previous
        self.count = (self.count or 0) + (previous is None)
        self.reads += "r" in fresh
        self.writes += "w" in fresh
        self.defaults += "d" in fresh
        loc = f"game/{path}:{line}"
        for mode in fresh & {"r","w","d"}:
            self.access_examples.setdefault(mode,loc)
        if first_file:
            self.files += 1
            self.last_file = path
            if len(self.examples) < 2:
                self.examples.append(loc)
            elif self.files == 2:
                self.examples[1] = loc
        elif len(self.examples) == 1 and loc != self.examples[0]:
            self.examples.append(loc)

    def test(self, path, line, kind, unit=""):
        self.tests.setdefault((kind, path, unit), f"{kind} {path}:{line}" + (f" ({unit})" if unit else ""))

    def verdict(self):
        if self.tested_pass and self.tested_fail:
            return "mixed"
        if self.tested_fail:
            return "fail"
        if self.tested_pass:
            return "pass"
        return ""


class Catalog(dict):
    def add(self, key, category, label, origin, client=False):
        if key not in self:
            self[key] = Row(key, category, label, origin)
            if client:
                self[key].client = "yes"
                self[key].observer = "DreamSeeker"
                self[key].visibility = 3
        return self[key]


STATEMENTS = set("break continue del do for goto if new return set spawn switch throw try var while".split())
CLIENT_PROCS = set("alert animate browse browse_rsc flick ftp input link missile output run sound stat statpanel winclone winexists winget winset winshow".split())
RENDER_VARS = set("""
alpha animate_movement appearance appearance_flags blend_mode color dir filters glide_size icon icon_state icon_w icon_z
infra_luminosity invisibility layer luminosity maptext maptext_width maptext_height maptext_x maptext_y mouse_drag_pointer
mouse_drop_pointer mouse_drop_zone mouse_opacity mouse_over_pointer name opacity overlays override particles pixel_x pixel_y
pixel_w pixel_z plane render_source render_target screen_loc suffix text transform underlays verbs vis_contents vis_flags
see_in_dark see_infrared see_invisible sight
""".split())
MOUSE = set("click dblclick mousedown mousedrag mousedrop mouseentered mouseexited mousemove mouseup mousewheel".split())


def ref_id(anchor):
    return "ref:" + anchor.lower()


def load_reference(catalog, path):
    entries = dmref.load(path)
    for anchor in entries:
        parts = anchor.split("/")[1:]
        first, leaf = parts[0], parts[-1]
        lower = leaf.lower()
        client = False
        if first == "{skin}":
            category = {"commands": "client command", "control": "skin control type", "param": "skin parameter"}.get(parts[1] if len(parts)>2 else "", "skin reference")
            if len(parts) > 3 or leaf == "embed":
                category = "browser API" if "browser" in parts else "skin reference"
            client = True
        elif len(parts) >= 3 and parts[-2] == "var":
            category = "/".join(parts[:-2]) + " var"
            client = first in {"client", "sound"} or (first in {"atom", "mob", "image"} and lower in RENDER_VARS) or (first == "world" and lower in {"view","icon_size","map_format","status","visibility"})
        elif len(parts) >= 2 and parts[-2] == "proc" and lower != "var":
            category = ("statement" if lower in STATEMENTS else "global proc") if first == "proc" else "/".join(parts[:-2]) + " proc"
            client = first in {"client","mob"} or lower in MOUSE or (first == "proc" and lower in CLIENT_PROCS) or (first == "atom" and lower == "stat") or (first in {"world","datum"} and lower in {"topic","isbanned"})
        elif first == "operator" and len(parts) > 1:
            category = "operator"
            client = leaf == "output"
        elif first == "savefile":
            category = "savefile language"
        elif len(parts) == 1 or leaf in {"var", "proc"}:
            category = "reference overview"
        else:
            category = "language"
        if first == "verb" or anchor.startswith(("/client/var/script/", "/DM/mouse", "/DM/sound", "/DM/icon", "/DM/text/style", "/DM/text/tags", "/{notes}/filters", "/{notes}/HUD", "/{notes}/renderer", "/{notes}/particles")):
            client = True
        row = catalog.add(ref_id(anchor), category, unquote(anchor), "ref#" + anchor, client)
        if category in {"reference overview","language","skin reference","browser API","savefile language"}:
            row.reason = "Reference topic; no automatic source-to-behaviour crosswalk."
    # Most dot commands have a definition-list entry but no individual anchor.
    for command in re.findall(r"(?im)^\s*(\.[\w-]+)(?: [^\n]*)?$", dmref.text(entries["/{skin}/commands"])):
        command_row(catalog, command, "ref#/{skin}/commands")
    for match in re.finditer(r"built-in verbs like <tt>(\.[\w-]+)</tt>", entries["/{skin}/control/input"]):
        command_row(catalog, match[1], "ref#/{skin}/control/input")
    for keys in re.findall(r"<li(?: [^>]*)?>([a-z-]+(?:, [a-z-]+)*):", entries["/DM/mouse"]):
        for key in keys.split(", "):
            catalog.add("mouse-key:"+key,"mouse parameter",key,"ref#/DM/mouse",True)
    for axis in ("x","y","z"):
        catalog.add("field:/sound/var/"+axis,"sound var","/sound/var/"+axis,"ref#/sound/var/xyz",True)
    return len(entries)


def command_row(catalog, name, origin, create=True):
    name = name.lower()
    key = ref_id("/{skin}/commands/%2e" + name[1:]) if name.startswith(".") else ""
    if key in catalog:
        return catalog[key]
    category = "client command" if name.startswith(".") else "skin/tgui verb"
    if not create:
        return catalog.get("command:" + name)
    return catalog.add("command:" + name, category, name, origin, True)


def skin_param(catalog, name, origin):
    name = name.lower()
    return catalog.get(ref_id("/{skin}/param/" + name)) or catalog.add("skin-param:" + name, "skin parameter", name, origin, True)


def totals(catalog):
    groups = {}
    for row in catalog.values():
        group = groups.setdefault(row.category, Counter())
        group["rows"] += 1
        group[row.status or "unresolved"] += 1
        group["tested"] += bool(row.tests)
        group["used"] += bool(row.count)
    return groups
