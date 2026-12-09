"""Readers for the bodies of server-to-client messages, for `compare.py`.

Layouts follow the engine's own writers and readers: src/net/appearance.rs (0x0026), src/net/images.rs
(0x0033-0x0035), src/net/animate.rs (0x00f0), src/net/sound.rs (0x006d), src/net/messages.rs,
src/load_client/picture.rs (0x0076, object arrays). A body a reader cannot follow raises Short; the comparison
counts those per type and says so, it never guesses.
"""
import struct


class Short(Exception):
    pass


class R:
    def __init__(self, body, at=0):
        self.b = body
        self.p = at

    def take(self, n):
        if self.p + n > len(self.b):
            raise Short()
        value = self.b[self.p:self.p + n]
        self.p += n
        return value

    def u8(self):
        return self.take(1)[0]

    def i8(self):
        return struct.unpack("<b", self.take(1))[0]

    def u16(self):
        return struct.unpack("<H", self.take(2))[0]

    def i16(self):
        return struct.unpack("<h", self.take(2))[0]

    def u32(self):
        return struct.unpack("<I", self.take(4))[0]

    def i32(self):
        return struct.unpack("<i", self.take(4))[0]

    def f32(self):
        return struct.unpack("<f", self.take(4))[0]

    def cstr(self):
        end = self.b.find(b"\0", self.p)
        if end < 0:
            raise Short()
        value = self.b[self.p:end]
        self.p = end + 1
        return value.decode("latin-1")

    def empty(self):
        return self.p >= len(self.b)

    def left(self):
        return len(self.b) - self.p


def read_mask(r):
    first = r.u8()
    if first & 0x80 == 0:
        return first
    r.p -= 1
    return r.u32() & ~0x80


def read_pointer(r):
    kind = r.u8()
    if kind == 2:
        return ("look", r.u32())
    return kind


FILTER_FIELDS = ((0x1, "n1", "f"), (0x2, "color", "I"), (0x4, "n4", "f"), (0x8, "n8", "f"), (0x10, "n10", "f"),
                 (0x20, "flags20", "H"), (0x40, "n40", "f"), (0x100, "icon", "I"), (0x200, "name", "s"),
                 (0x400, "matrix", "m"), (0x800, "n800", "f"), (0x1000, "n1000", "f"), (0x2000, "b2000", "B"),
                 (0x4000, "transform", "t"))


def read_filter(r):
    kind = r.u8()
    if kind == 0:
        return dict(kind=0)
    f = dict(kind=kind, flags=r.u8(), id=r.u32())
    mask = read_mask(r)
    f["mask"] = mask
    for bit, key, how in FILTER_FIELDS:
        if not mask & bit:
            continue
        if how == "f":
            f[key] = round(r.f32(), 4)
        elif how == "I":
            f[key] = r.u32()
        elif how == "H":
            f[key] = r.u16()
        elif how == "B":
            f[key] = r.u8()
        elif how == "s":
            f[key] = r.cstr()
        elif how == "m":
            f[key] = [round(r.f32(), 4) for _ in range(20)]
        elif how == "t":
            f[key] = [round(r.f32(), 4) for _ in range(6)] if r.u8() else None
    return f


def appearance(body, wide_verbs=False):
    """One 0x0026 record."""
    r = R(body)
    a = dict(id=r.u32(), name=r.cstr(), suffix=r.cstr(), icon=r.u32(), icon_state=r.cstr(), text=r.cstr(),
             maptext=r.cstr())
    a["maptext_size"] = [r.u16(), r.u16()]
    a["maptext_offset"] = [r.i16(), r.i16()]
    a["dir"] = r.u8()
    a["word"] = r.u32()
    a["pointers"] = [read_pointer(r) for _ in range(3)]
    a["icon_ref"] = r.u32()
    count = r.u16()
    a["verbs"] = [r.u32() if wide_verbs else r.u16() for _ in range(count)]
    a["overlays"] = [r.u32() for _ in range(r.u16())]
    a["underlays"] = [r.u32() for _ in range(r.u16())]
    a["layer"] = r.f32()
    a["screen_loc"] = r.cstr()
    mask = read_mask(r)
    a["mask"] = mask
    a.update(color=[255, 255, 255, 255], plane=0, transform=None, blend=0, pixel=[0, 0, 0, 0])
    if mask & 0x1:
        a["infra"] = r.u8()
    if mask & 0x2:
        a["lum"] = r.u8()
    if mask & 0x4:
        a["invisibility"] = r.u8()
    if mask & 0x8:
        a["pixel"] = [r.i16() for _ in range(4)]
    if mask & 0x10:
        a["glide"] = r.f32()
    if mask & 0x20:
        a["transform"] = [r.f32() for _ in range(6)]
    if mask & 0x40:
        a["color"] = list(r.take(4))
    if mask & 0x100:
        a["blend"] = r.u8()
    if mask & 0x200:
        a["plane"] = r.i16()
    if mask & 0x400:
        a["color_matrix"] = [round(r.f32(), 4) for _ in range(20)]
    if mask & 0x800:
        a["filters"] = [read_filter(r) for _ in range(r.u8())]
    if mask & 0x1000:
        a["render_source"] = r.cstr()
        a["render_target"] = r.cstr()
    if mask & 0x2000:
        a["vis_flags"] = r.u16()
    if mask & 0x4000:
        a["flags2"] = r.u32()
    if mask & 0x8000:
        a["icon_wz"] = [r.i16(), r.i16()]
    if not r.empty():
        a["trailing"] = r.left()
    a["appearance_flags"] = a["word"] >> 21
    return a


def shown_alpha(a):
    """The alpha (0-255) a client draws a look with: with a colour matrix, the matrix's alpha term."""
    m = a.get("color_matrix")
    if m is not None:
        return max(0.0, min(255.0, m[15] * 255.0))
    return float(a["color"][3])


def animate(body):
    """One 0x00f0 frame: the target (kind byte and reference) and its steps."""
    r = R(body)
    head = dict(kind=r.u8(), ref=r.u32(), ver=r.u16(), delay=r.f32(), fresh=r.u8(), steps=[])
    count = r.u16()
    want_tag = bool(head["fresh"])
    after_slice = False
    for _ in range(count):
        s = dict(frm=r.u32(), to=r.u32(), time=r.f32(), loop=r.i32(), easing=r.u8())
        flags = r.u8()
        if flags & 0x80:
            flags = (flags & 0x7f) | (r.u16() << 16)
        s["flags"] = flags
        is_head = bool(flags & 0x40000004)
        if is_head or after_slice:
            s["delay"] = r.f32()
        s["seq"] = r.u16()
        if is_head:
            want_tag = True
        if want_tag:
            s["tag"] = r.u32()
            want_tag = False
        if flags & 0x10000000:
            s["command"] = r.cstr()
        after_slice = bool(flags & 0x8)
        if after_slice:
            s["slice"] = r.f32()
        head["steps"].append(s)
    if not r.empty():
        head["trailing"] = r.left()
    return head


def image(body):
    """0x0033 / 0x0035: an image, its look, what it is attached to and its vis_contents."""
    r = R(body)
    im = dict(image=r.u32(), look=r.u32(), loc_kind=r.u8(), loc=r.u32())
    im["vis"] = [(r.u8(), r.u32()) for _ in range(r.u16())]
    if not r.empty():
        im["trailing"] = r.left()
    return im


def hud(body):
    """0x0076: operations on the client's screen list."""
    r = R(body)
    ops = []
    while not r.empty():
        op = r.u8()
        end = r.u16()
        if op == 1:
            ops.append(dict(op="remove", pos=r.u32(), count=r.u16()))
        elif op in (2, 3):
            ops.append(dict(op="add" if op == 2 else "change", kind=r.u8(), ref=r.u32(), ver=r.u16(), look=r.u32()))
        else:
            raise Short()
        if end != r.p:
            raise Short()
    return ops


def two_strings(body):
    r = R(body)
    return r.cstr(), r.cstr()


def browse(body):
    """0x0084: the page, its options, and whether it closes the window."""
    r = R(body)
    page = r.take(body.index(b"\0", r.p) - r.p)
    r.p += 1
    options = r.cstr()
    close = r.u8() if not r.empty() else 0
    return page, options, close


def output(body):
    """0x00a7: (text, control). The control is the last string of the body."""
    trimmed = body[:-1] if body.endswith(b"\0") else body
    at = trimmed.rfind(b"\0")
    if at < 0:
        return trimmed.decode("latin-1"), ""
    return trimmed[:at].rstrip(b"\0").decode("utf-8", "replace"), trimmed[at + 1:].decode("latin-1")


def browse_rsc(body):
    """0x00fe: the files offered, (resource id, name)."""
    r = R(body)
    files = []
    while not r.empty():
        files.append((r.u32(), r.cstr()))
    return files


def timing(body):
    """0x0037: world tick_lag and client frame period in milliseconds."""
    r = R(body)
    return dict(tick_ms=r.u32(), frame_ms=r.u32())


def config(body):
    """0x003b: world/client configuration flags and version."""
    r = R(body)
    c = dict(switches=list(r.take(8)), resource_count=r.u32(), format_flags=r.u32(),
             server_ver=r.u16(), min_client=r.u16(), local=r.u8(), local2=r.u8())
    c["prefix"] = r.cstr()
    c["verb_category"] = r.cstr()
    if c["verb_category"] == "" and not r.empty():
        c["default_verb_category_null"] = r.u8()
    if r.left() >= 5:
        c["sentinel"] = r.u8()
        c["build"] = r.u32()
    return c


def bounds(body):
    """0x003e: map bounds and viewport dimensions."""
    r = R(body)
    return dict(world=[r.u16(), r.u16()], window=[r.u16(), r.u16()], view=[r.u16(), r.u16()],
                inner=[r.u16(), r.u16()], markers=[r.u16() for _ in range(4)])


def tile_size(body):
    """0x00c8: tile width, height and map_format."""
    r = R(body)
    return dict(width=r.u16(), height=r.u16(), map_format=r.u16())


def world_info(body):
    """0x0072: world name (the trailing host words are process-specific)."""
    r = R(body)
    return dict(name=r.cstr())


def text_output(body):
    """0x0027: direct text output (no skin control)."""
    trimmed = body[:-1] if body.endswith(b"\0") else body
    return trimmed.decode("utf-8", "replace").rstrip("\n")


def sound(body):
    """0x006d: sound play/update message (see src/net/messages.rs sound_play)."""
    r = R(body)
    s = dict(file=r.u32(), repeat=r.u8(), wait=r.u8(), head_channel=r.u8(), volume=r.u16(),
             flags=0, pan=0x80, frequency=0.0, priority=0, status=0, environment=-1)
    s["channel"] = s["head_channel"]
    if r.empty():
        return s
    flags = r.u8()
    s["flags"] = flags
    if flags & 0x01:
        s["pan"] = r.u16()
        s["frequency"] = round(r.f32(), 4)
        s["priority"] = r.u8()
        s["status"] = r.u8()
        s["environment"] = r.i8()
    if flags & 0x02:
        s["pos"] = [round(r.f32(), 3) for _ in range(4)]
    if flags & 0x04:
        s["echo"] = [round(r.f32(), 3) for _ in range(18)]
    if flags & 0x08:
        s["env_params"] = [round(r.f32(), 3) for _ in range(23)]
    if flags & 0x10:
        s["channel"] = r.u16()
    if flags & 0x20:
        s["extra_files"] = [r.u32() for _ in range(r.u8())]
    if flags & 0x40:
        s["offset"] = round(r.f32(), 3)
    if flags & 0x80:
        flags = r.u32()
        s["flags"] = flags
    if flags & 0x100:
        s["pitch"] = round(r.f32(), 4)
    if flags & 0x200:
        s["params"] = r.cstr()
    if flags & 0x400:
        s["atom_kind"] = r.u8()
        s["atom_ref"] = r.u32()
        s["atom_key"] = r.u16()
    if flags & 0x800:
        s["transform"] = [round(r.f32(), 4) for _ in range(9)]
    if not r.empty():
        s["trailing"] = r.left()
    return s


def _read_stat_value(r):
    tag = r.u8()
    if tag == 0:
        return ("null", None)
    if tag == 0x06:
        return ("text", r.cstr())
    if tag == 0x2a:
        return ("num", round(r.f32(), 4))
    if tag == 0x01:
        return ("turf", (r.u32(), r.u32()))
    if tag in (0x02, 0x03):
        return ("obj" if tag == 2 else "mob", (r.u32(), r.u16(), r.u32()))
    if tag == 0x0f:
        return ("list", [_read_stat_value(r) for _ in range(r.u16())])
    raise Short()


def stat_panel(body):
    """0x006a: legacy stat panel frame (see src/net/server.rs stat_frame_body)."""
    r = R(body)
    flags = r.u8()
    token = r.u8()
    out = dict(flags=flags, token=token, statobj=None, tabs=None, selected=None, loc=None, rows=[], clears=[])
    if flags & 0x01:
        out["statobj"] = _read_stat_value(r)
    if flags & 0x02:
        out["tabs"] = [r.cstr() for _ in range(r.u16())]
    if flags & 0x04:
        out["selected"] = r.u16()
    if flags & 0x08:
        out["loc"] = _read_stat_value(r)
    row_count = r.u16()
    for _ in range(row_count):
        name = r.cstr()
        val = _read_stat_value(r)
        ordinal = r.u16()
        out["rows"].append((name, val, ordinal))
    clear_count = r.u16()
    out["clears"] = [r.u16() for _ in range(clear_count)]
    # DD sometimes leaves uncounted trailing clear ordinals when clears_uncounted is set.
    while r.left() >= 2:
        out["clears"].append(r.u16())
    if not r.empty():
        out["trailing"] = r.left()
    return out


def worldstate_head(body):
    """Header of 0x0007 (mobs/eye state): eye coords, explicit_eye, offsets, vision sub-flags."""
    r = R(body)
    flags = r.u8()
    out = dict(flags=flags, eye_x=None, eye_y=None, explicit_eye=None, sub_flags=0)
    if flags & 0x02:
        out["eye_x"] = r.u16()
        out["eye_x_off"] = r.i16()
    if flags & 0x04:
        out["eye_y"] = r.u16()
        out["eye_y_off"] = r.i16()
    if flags & 0x06:
        explicit = r.u8() == 0
        out["explicit_eye"] = explicit
        if explicit:
            out["eye_ref"] = (r.u8(), r.u32())
        r.take(21)
    if flags & 0x08:
        out["flag8"] = r.u16()
    if flags & 0x10:
        out["flag10"] = r.u16()
    if flags & 0x20:
        out["flag20"] = r.u8()
    if flags & 0x40:
        tag = r.u8()
        if tag != 4:
            raise Short()
        out["area_ref"] = r.u32()
        out["area_look"] = r.u32()
    if flags & 0x80:
        sub = r.u8()
        out["sub_flags"] = sub
        for bit, size in ((1, 1), (2, 1), (4, 4), (8, 8), (16, 4), (32, 8), (64, 8)):
            if sub & bit:
                r.take(size)
    return out


def skin_text(body):
    """0x00af: skin DMF text, hub and control_freak."""
    r = R(body)
    return dict(dmf=r.cstr(), hub=r.cstr(), control_freak=r.u16())


def skin_res(body):
    """0x00ef: skin resource id, hub and control_freak."""
    r = R(body)
    return dict(res_id=r.u32(), hub=r.cstr(), control_freak=r.u16())


def winshow(body):
    """0x00b2: show/hide window."""
    r = R(body)
    return dict(window=r.cstr(), show=bool(r.u8()))


def single_string(body):
    r = R(body)
    return r.cstr()


def flick(body):
    """0x006c: temporary icon state or icon resource flick on an atom."""
    r = R(body)
    mode = r.u8()
    if mode == 0:
        state = r.cstr()
        kind = r.u8()
        ref = r.u32()
        icon = r.u32()
        aux = r.u16() if r.left() >= 2 else 0
        return dict(mode=0, state=state, kind=kind, ref=ref, icon=icon, aux=aux)
    ordinal = r.u32()
    kind = r.u8()
    ref = r.u32()
    aux = r.u16() if r.left() >= 2 else 0
    return dict(mode=mode, ordinal=ordinal, kind=kind, ref=ref, aux=aux)


def resource_offer(body):
    """0x009f: resource/file offer (pkt == 0) or data packet (pkt > 0)."""
    r = R(body)
    rid = r.u32()
    request = r.u32()
    pkt = r.u32()
    out = dict(rid=rid, request=request, pkt=pkt)
    if pkt != 0:
        return out
    out["total_packets"] = r.u32()
    out["compressed"] = r.u8()
    out["plain_size"] = r.u32()
    out["kind"] = r.u8()
    out["name"] = r.cstr()
    out["action"] = r.cstr()
    if not r.empty():
        flag = r.u8()
        out["flag"] = flag
        if flag and r.left() >= 4:
            out["compressed_size"] = r.u32()
    return out
