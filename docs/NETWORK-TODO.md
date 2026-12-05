# Network layer: what works, what is unverified

Companion to `NETWORK-PROTOCOL.md` (wire grammar) and `RUNTIME-STATUS.md` (runtime
state and suite results).

## FNF / Weird Route follow-up, 2026-11-22

Main and experiments/new are merged. The two-reader
[source review](audit/VOIDCREW-MERGED-REVIEW-2026-11-22.md) separates current
implementation gaps from historical symptoms. Sound construction now executes
the shipped `/sound/New` and sound delivery declares cached files before use.
Live game audio still needs confirmation.

- Trace and implement publication for a nullspace screen holder whose
  `vis_contents` includes the client's own mob (FNF death figure). The current
  map-held-object-only path omits this combination; establish the engine wire
  route before implementing it.
- Preserve the filter target across omitted-target animate continuations and
  interpolate filter changes (Weird Route wave scene). Verify intermediate
  frames and looping against DD, not just final server vars.
- Replay FNF HUD, death buttons/audio and Weird Route on the merged build.
  A ranged screen location alone is not evidence of a server rendering bug;
  stock DreamSeeker parses and expands it.

## Verified against the oracle

| Area | Evidence |
|---|---|
| `/world/Error` for uncaught errors and `throw` | `tests/probes_diff/worlderror` 4/4 vs dd.exe |
| Movement through `Move()`/`step()` | `tests/probes_diff/moveprobe` 7/7 vs dd.exe |
| `0x0026` appearance layout | 9 captured records decoded and re-encoded byte-for-byte; every field and var-tail bit in DD's order and send conditions (`src/net/appearance.rs` tests) |
| `0x0007` initial frame | byte-for-byte vs `WORLDSTATE_INIT` |
| `0x0007` movement frames (4 dirs) | byte-for-byte vs the four captures |
| `0x0061` / `0x0020` framing | byte-for-byte vs captures; `0x0020` cells are area **indices** |
| `0x0008`/`0x0007` record frames above 255, mob routing | `object_frames_split_above_255_and_route_mobs_to_0007`, `initial_inview_sends_every_frame` (unit tests, not a capture) |
| Two clients: own self refs, mob deltas, retraction, input refs | `two_clients_get_their_own_self_records_and_see_each_other` (in-process mock clients) |
| Engine built-in defaults (`world.view`, `glide_size`, `step_size`, `bounds`, `gender`, ...), `new` on a verb typepath (returns the path and adds it to `loc.verbs`) and `splittext` on empty input | `tests/probes_diff/vmdefaults` 5/5 vs dd.exe |
| Live DreamSeeker on a small world | `tests/live`: same picture and behaviour as on dd.exe |

`moveprobe` includes its `.dmm`: without a map every `locate()` is null and
`null == null` passes. A movement probe must assert on `istype`/`locate`, never
on `m.loc == expected` alone.

## Known gaps, in priority order

### P2 — verb refusals and argument pools

Verb dispatch now checks what dd.exe checks (`runtime/ticker.rs`): the src must have
the verb in `verbs` and be within its `set src` range, and a `set src =` verb takes its
src from that range, so mob verbs (default `src = usr`) run on the client's current mob
whatever src ref the client cached; with no `set src`, a verb defined on `/atom` or
`/atom/movable` takes the default of the object it runs on. Each argument is checked
against its `as` type and atom pool (its `in` clause, or `view()` without one). Verbs
and movement keys reach the tick's command queue in the order the client sent them;
their map changes go out at the next tick's flush. An `in <expr>` argument now uses
the client's c2s `0x003f`/`0x0039` round trips: the server evaluates the DMB argproc,
sends back the filtered names, and resolves the typed/picked name to a tagged value;
the final verb trusts that resolved value instead of re-checking list membership.
Still missing: file/icon/sound uploads, the random choice among several `set src =`
candidates, and whatever dd.exe sends the client when it refuses a command (rustyond
only logs `[verb] ... refused`). None of the refusals is compared with dd.exe yet; the
live kit is the place to do it. Object verbs still resolve through the wire ref map and
need a capture of their `0x0002` src refs.

### P1 — per-client culling and mid-session vision updates are unverified

view()/viewers() follow dd.exe's line of sight, lighting, invisibility and sight flags
(`src/runtime/vision.rs`), but the map send does not use them: every turf and atom in the
client's view rectangle is sent and DreamSeeker is left to darken and hide. Whether dd.exe
leaves out atoms behind walls, on dark tiles or with invisibility above the mob's
`see_invisible` has not been captured (needs a wire log of a client next to a wall, a
dark area and an invisibility 101 obj). The engine source (101d6d30, MapObjectBag::Add)
has no opacity, light or invisibility test in the map send, and a live capture
(`tests/live/check_vision.py`) shows dd.exe sending an invisibility-30 obj to a client
with see_invisible 25. `sight`, `see_invisible`, `see_in_dark` and `client.pixel_*`
changes after login are sent as dd.exe sends them (per-client diff, `VisionSent`).

Movables: DD collects them each tick from a window of view+2 (plus margins) around the
view centre and names an obj that leaves it in the `new` array of the next `0x0008`
(captured: the obj behind the player when the origin passes it). rustyond keeps every
record inside the whole map cache instead.

View origin: the engine's `0x0007` builder (byond-re 101e4d00) has no teleport path. Each
axis bit (0x02 x, 0x04 y) is set when that tile differs from what the client was last sent,
and each origin bit (0x08, 0x10) when the origin differs from the per-client record, which
then holds exactly the value written. A `0x0008` header with its own origin record
(101e6040) goes out just before it. rustyond keeps one record (`Client::view_origin_sent`)
for both, and steps, teleports and resyncs all go through `send_view_origin` and
`view_origin_clamped` (`teleports_send_and_record_the_clamped_view_origin`). The teleport
`0x0007` still sends the x axis when neither axis changed, so the eye block goes out.
With the eye in place, the only eye-block send is a glide size change: the engine compares
the eye's two floats with what it sent and sets the x axis bit (`WireWorld::glide_body`).
It does not compare `eye_flags` or `view_mode`; a change there goes out with the next frame
that has the eye block. `sight`, `see_*` and `client.pixel_*` alone go in a `vision_body`.
Open: the engine clamps the origin at 0 only (101d6d30), shifting it by a per-client bounds
offset that 101e3f60 sets. rustyond clamps it at the far world edge too. No capture exists
of a client standing at the east or north edge.

### P1 — viewport eye position is guessed for large worlds

The `0x0007` world state reports the eye at `(view - 1) / 2`. That reproduces the 12x12
capture (eye 6 on a 13-tile view), but no capture exists of a world larger than
the window, so the clamped-camera case is unverified.

The camera-extras decision (`initial_worldstate_flags`, the boot `0x0008`
header) only special-cases `MAP_ISOMETRIC`. Once the DMB tail parses
`map_format` correctly, /tg/station reports `SIDE_MAP` (2), which takes the
top-down path; whether stock DD treats `SIDE_MAP` like top-down there is
unverified.

### P1 — `0x000a`/`0x006d` are unimplemented or untested

- `0x006d` sound follows DD's builder (`net::messages::sound_play`): every flag block
  (echo, environment, wide channel, extra files, offset, flag word, pitch, params, atom,
  transform), DD's pan/volume/status byte conversion and the clamp tables. Not yet
  compared with a capture; the atom block's last u16 is taken to be the record's
  generation key (as in flick), and a client that holds no record of the atom gets the
  play without that block. DD sends sounds only to links whose rsc-accept flags allow
  them (`& 0xc`); rustyond doesn't track those flags and always sends.
- `link()` (s2c 0x0079), `winclone` (0x00b1) and `winshow` (0x00b2) use Fugue's layouts;
  the s2c ids are not in the annotated DD set.
- c2s 0x0002 subtype 7 (MouseDrag 0x93, MouseDrop 0x92, MouseWheel 0x10a) is dispatched
  with the client's argument list; a `/client` override gets all of it, the default
  forwards to the first argument's atom proc. DD's own subtype-7 handler is not
  decompiled, so other proc ids are dropped with a `[rustyond]` line.
- `0x000a` (the `usr.contents` delta) is never sent.
- `0x00c7` (flick target) and `0x006c` (flick state) are sent by `send_flick`
  for screen atoms and for map records the client holds; `aux` is the record's
  generation key. Icon-value flicks (the other `0x006c` variants) are not sent.
- `0x00f0` (animate) is built by `net/animate.rs` from DD's sender layout for a
  516.1667 client (a unit test decodes it the way Fugue's decoder does; Fugue's u16
  `tag` is DD's sequence id and its u32 `TimeBase` the tag string). `Server::send_animations`
  sends it to clients holding the obj/mob record, to the client whose own mob it is
  (`self_rec`), for a screen atom (HUD placement ref and ver, bodies from the HUD
  builder) and for an `/image` (kind `0x0d`, that client's image id, version zero).
  DD sends one frame per `animate()` call: the first is fresh (chain byte 1) and a
  continuing call appends (chain byte 0), normally with one step each. The net loop
  groups recorded steps by call id, so calls made in one flush no longer become one
  packed frame. The header delay is the step's start minus DD's previous tick value
  (`world.time - tick_lag`), so a step made this tick gets `0.500` as in dd.exe. A
  record, self binding, placement or image that is first sent still gets one fresh
  frame holding the whole current list. Shape and delays were compared with a fresh
  dd.exe balloon/runechat capture (`tools/proxy/animate_summary.py`: 92 image
  frames — 30 fresh, 61 append, 1 stop; delays `0.500` in 91 of them). Each step's
  bodies are built once from the VM fields recorded at that step and their ids kept
  per step until it leaves the list; a recycled id is invalidated first. Missing:
  turfs/areas (kind 1/4), `client.color` (kind 5), filters, the slice node, and
  DD's exact bookkeeping for stop/named-sequence changes. The own mob's frame names
  map-builder bodies, not its identity body.

### Done — overlays on screen objects and the live mob

Screen atoms, the live `/client/mob` and map atoms now share the same overlay cache
(`LiveOverlays`): their `0x0026` bodies name overlay and underlay appearance ids, and
the server publishes those children before the parent in login, HUD and identity
frames. TG's HUD buttons and the player's worn items reach the client.

### P1 — vis_contents records for atoms the client has not been sent

`Server::flush_vis_contents` sends `0x00d8` (`src/net/vis.rs`, byte-checked against the
stock captures in Fugue's `visanim-world`, `zas-world` and `dragout-world`) for turf
holders in a client's map cache and for obj/mob holders it holds, whenever the VM's
vis_contents change (`Swap` included), a holder or item record is gained, lost or
re-keyed, or the cache moves; an emptied or deleted holder is cleared on clients that
still have its record, and leaves the server's state. Still missing, all seen in those
captures:

- an entry the client holds no record for is left out (a one-time `[rustyond]` line says
  how many). dd.exe first sends such atoms as records of their own (`0x0026`, then
  `0x0008` `pos` `ffff,ffff,ffff`): TG's nullspace effects and plane relays need this;
- a turf entry outside the client's map cache is left out (counted in the same line).
  dd.exe sends that turf first (`0x00f1`, its own `0x00d8` record) and the movables on it;
- the per-record array 9 of `0x0008`/`0x0007` stays empty; dd.exe repeats the list there
  when it first sends a holder's record;
- screen-object holders (HUD records are a separate path); image holders are now
  handled below;
- the `0x00f1` dd.exe sends for a holder turf just before its `0x00d8`.

### P2 — `client.images` (`0x0033`-`0x0035`) still has known differences

The VM records each `client.images` change as an event (`src/runtime/client_images.rs`):
an add, a removal (`-=`, `Remove`, `Cut`, `client.images = L`, deleting the image),
and an update when an image's visual var or loc changes or its loc obj/mob is
deleted. `src/net/images.rs` replays them in order the way byond-re's senders do:
an add publishes the `0x0026`, flushes the client's pending removals as one
`0x0034` (newest first), then sends `0x0033`; an update sends `0x0035` to every
client holding the image; what is still queued goes out at the end of the tick.
The loc and vis_contents use `NetRef_EncodeTypeId` / raw value types (area: kind 4
with its area id). The image's `0x0026` has no name fallback, no verbs and the
word `0x04` plus `override` (`0x40000`). Seen by a stock DreamSeeker on TG after
the image-target fix: balloon alerts and runechat both worked. Known differences
from dd.exe: every frame carries the image as it is after the
tick's VM work, so two writes in one tick give two identical `0x0035`; image ids
are handed out at first send, not at image creation; an image's `animate()` list
is sent after its `0x0033` as `0x00f0` kind `0x0d` (image id, version zero), with
endpoints built like its `0x0033` appearance — this fixed TG balloon alerts and
runechat in a user live check. The per-call frame shape was then aligned with a
dd.exe capture and confirmed in a fresh rustyond TG wire capture: each call sends
one frame (chain 1, 0, 0) with `0.500` delays. Whole-list frames still appear when
TG re-adds images (its `client.images = list()` path); byond-re's sender uses the
same un-clamped start-minus-tick subtraction for those. A non-default image
`mouse_opacity` is not encoded in the word; index writes, `len`, `Swap`,
`Splice`, `&=` and `^=` on `client.images`
change the list without sending anything (a `[rustyond]` line says so once); an
area with no map cells has no area id and goes out as a null loc (also reported).

The movable children named by an image's `vis_contents` are now published too.
They are not reachable through the ordinary vis pass: a blank image holder has no
`0x00d8` record, so its children are named only by the `0x0033`/`0x0035` frame.
`src/net/server.rs` builds their `0x0026` appearance and `0x0008`/`0x0007` records
and sends them **after** that frame, matching dd.exe's image rescan
(`FUN_101d6d30` -> `FUN_101cd8e0`); sending them first made stock DreamSeeker skip
the slices, so TG's radial menus were invisible and unclickable. A later
`holder.vis_contents += slice` is already covered by `image_write_done`, which
sends one `0x0035`. The hidden-client fixture `tests/live/radial.dme` checks pixel
parity plus click/hover on the slices; stock DreamSeeker only sends
`MouseEntered` for the first image-vis slice it reaches, so that is what the check
asserts.

### P1 — stat panels

- `0x006a` stat-cycle frames (statobj, tabs, selected tab, statobj loc, rows, clears) and
  c2s `0x006b` tab selects follow the decompiled server (`runtime/statpanel.rs`,
  `Server::send_stat_frame`; functions listed at the top of `statpanel.rs`). PLAUSIBLE:
  nothing compares them with dd.exe yet. The check needs a harness that injects c2s
  `0x006b` and records `0x006a` from both servers for one `Stat()`.
- Moves and teleports no longer send their own `0x006a`. The new loc goes out in the next
  cycle's frame (section 8), as in dd.exe, where the cycle-end builder is the only sender.
- A row naming an atom that is not on this connection's map (inventory items) is sent as
  null; dd.exe sends the atom's record first. Areas, icons and resources are also null.
  Rows that name atoms are re-sent only when the value changes; dd.exe also re-sends
  when the atom's appearance changes.
- Clicking a stat row (c2s `0x0002` with the panel as location, turf rows as `[07][id]`)
  is not resolved. c2s `0x006a`/`0x0078` (the client changing statobj, or setting it to
  its loc) are not handled.

### Captured constants still replayed

Not derivable from Fugue, the RE notes or the DMB, so they stay literal and are
commented at their definition: the `0x0072` digest and process word, the
`0x006a` stat body. (The `0x003b` words
`0x0204`/`0x01ea` are explained: DD's server protocol version 516 and minimum
client version 490, `SERVER_PROTOCOL_VERSION` / `MIN_CLIENT_VERSION`.) Still
constant in `0x003b`: flag bytes 0-2 and 4, the bit-31 extra flags word,
`client.command_text` (always empty) and the trailing DMB compile version
(always 516).

## How the wire layer keeps state

### The scene: boot snapshot plus live journal

`WireWorld` is built once at startup and then patched in place from the VM's map
journal (`MapMutation`). What that covers now:

- Every movable standing on a turf is in the scene (`ids::ObjectIndex`, keyed by VM
  id with a 16-tile chunk index), not only the ones inside the boot cache. Created
  atoms appear when they reach a turf, deleted ones are retracted, moved ones
  follow, and an atom that enters a container leaves the map.
- Positions are read from the live VM when the journal is drained, not from the
  entry, so a journal that keeps one entry per atom (or repeats one) still
  converges. The journal could therefore be a set of touched ids.
- A turf whose appearance changes gets a fresh (interned) appid and an `0x00f1`
  to the clients whose map cache covers the cell; others pick it up from the live
  grid on their next `0x0061`. A ChangeTurf replacement updates `turf_ids`.
- Movable appearance changes (`Visual` on an obj/mob) rebuild its body and resend
  its record to the clients holding it.
- Area appearance changes only refresh the cached body (no capture of a live area
  change exists).

The map cache follows the eye: past 4 tiles of drift from the centre it was sent for,
a `0x0014` carries only the new cells and a `0x0020` binds only the areas new to the
client (`Client::follow_eye`, matched with dd.exe by `tests/live/check_vision.py`).
Still not covered: area membership changes of a cell, and the cache margins DD derives
from client pixel offsets and dir (`0x003e` re-sends).

### Per-connection object state

Each connection keeps the records it holds (`Client::held`, by table and ref) and
the footprint its last `0x0061` armed. Boot, view resync, own movement, teleport
and journal flushes all diff against that: new or changed records go out as table
frames after their `0x0026` bodies, records that left the cache get an OffView
`pos` with their real key, and destroyed ones are named in the `new` array.
Nothing map-related is sent to a connection before its world burst.

Input (verb src/args, mouse over/location) resolves obj and mob refs only against
what that connection holds, its own mob and its screen atoms. An unknown ref is
refused; it is never read as a raw VM object id.

c2s `0x000b`/`0x003d` (the client's atom-table poll, Fugue `model/resync.h`) are
answered with `0x0009`/`0x0024` binds, or `0x006e`/`0x006f` for ids no longer in
the scene. No capture of DD's answer exists; the shapes follow Fugue.

### Record ids: per table, allocated once

`ids::WireRefs` hands out refs per table (mob, obj) keyed by VM object id, with
a wrapping generation key that skips 0. Map movables and `client.screen` atoms
share it, so a screen obj can never collide with a map obj. A destroyed atom's
ref is recycled with a new key, which makes the client tear the old record down.
The boot preview mob owns mob ref 0 (the single-client captures); every live
client gets its own mob's ref as its self record (`0x0071`, `0x0009`, the
`0x0007` object arrays, teleports, flicks).

Mobs other than the client's own go in the mob table, which only `0x0007`
addresses, so they are sent as a `0x0007` with flags 1 (no eye prologue) carrying
just the object arrays. A dd.exe capture of `tests/live` confirms the shape: the
wandering NPC arrives and moves in exactly such frames.

Ref numbers are not DD's (DD's are its slot indices), and a client whose mob is
not the preview gets ref 1+ where a stock single-player world would use 0. Any
consistent numbering works for DreamSeeker; matching DD exactly needs a capture.

### Appearance ids: one allocator

`ids::AppidAllocator` is the only source of appids: boot scene, HUD screen atoms,
client verb refreshes and journaled map changes. Its low-range cursor starts at 6
as stock's first post-login id does and skips reserved ids; HUD runs start at the
high-water mark. Map bodies are interned (identical bodies share an id) and
reference counted; an id with no users is recycled, and every connection is made
to receive its new body before a frame names it.

Overlays and underlays: building a map atom's body first builds the body of each
appearance in its `overlays`/`underlays` (recursively) and interns it the same way;
the parent body names those ids, layer-sorted the way DD sorts them, and
`ensure_appid` sends every id a body names (`appearance::referenced_appids`) before
the body. Overlay bodies are cached by VM appearance value (`WireWorld::layered_appids`,
seeded by the boot snapshot): each value is built and interned once and holds one user
of its id, so a rebuild or another atom with the same overlay costs a lookup. Overlay
records carry the appearance's `appearance_flags` in bits 21 and up of the appearance
word (TILE_MOVER in the variable tail), as `MakeProtoObjAppearance` packs them.
Known difference: rustyond never frees appearance values, so their overlay ids are never
recycled either; dd.exe refcounts appearances and frees an overlay id with its last
user. The cache is bounded by the VM's distinct appearances, not by atoms or rebuilds.

### Login

The world burst waits for the VM to place the client's mob, as before, but a mob
inside a container binds to the outermost turf and one in nullspace binds to the
fallback view. If the mob is still not placed `BURST_WAIT` (10 s) after the
client asked for the world, the burst goes out anyway. Pre-skin UI buffering is
capped at 16 MiB. What stock DD sends for a nullspace eye is not captured.

A login's computer id follows DD's key handler: the byte six from the end of
the `0x001a` body codes the tail length, the tail holds a 16-byte machine
digest, and the id is the resource CRC of the digest's lowercase hex (up to its
last nonzero byte). The leading cstring is the connect URL's TopicData, never
the key; it is passed to `client/New(TopicData)`, and the built-in `client/New`
calls `client/Topic` with it once the mob is bound. A mode-0 record is decoded
locally with DD's fixed Tfm key and the transformed `world.domain` bytes; its
account name becomes `client.key`/`client.ckey` (the `|gender` suffix is
dropped). Nothing here is hub-certified, so the key is display-only. Mode 0xff,
a `Guest` record, or a record that fails the checksums falls back to
`Guest-<computer id>`. Two clients using the same key are resolved as
`Login_KickDuplicateKey` does: links match on ckey, and with no login priority
the link whose latest input tick is not later than the other's gets `0x0000`
reason 3 (a tie drops the newcomer). An older link that is ended has its
`client/Del` run before the newcomer's `client/New`. Unverified: rustyond
starts a link's input tick at its connect time; the annotation does not show
the initial value, and two Guest clients on dd.exe have not been compared. A
guest body without a valid check word is logged (dd.exe refuses it with reason
6) but kept.

### Optional admission gate for uncertified keys

Pass `--require-hub-cert` with `--listen` to require a trusted verdict before a member
claim can reach DM, including on loopback. This first pass has no hub verifier.
Member logins therefore end with certificate failure (quit 9) within five seconds
of the login record being processed. An unsolicited certificate answer cannot
admit a member. Reason 7 is available to a server-side clock-skew verdict. The
native clock comparison, stock challenge and acknowledgment/re-key are still open.

A recognized guest record with a valid guest check word can proceed under its
engine-derived guest name and through the normal VM ban gate. A bad guest record
ends with quit 6. A checked guest cannot evict an existing or already waiting
guest of the same key (quit 3). Strict links skip raw socket logging and map replay
capture, which would otherwise store handshake material. The default login behavior
is the one described above.

### Logins vouched for by a stock DreamDaemon door

`--login-mode required --door-url byond://<host>:<port> --door-issuer 127.0.0.1:<port>`
(with `--listen`) admits only a login whose connect query is `rd=<pass>`. The pass comes
from a tiny world on stock DreamDaemon (`tools/door/`), which is where BYOND verifies the
account. `client.key` and `client.ckey` come from the pass, never from the login record;
the game sees an empty connect query. A login without a live pass is sent to the door with
a link. A start with these flags prints `[net] login mode: required (...)`; a supervisor
should require that line before it lets anyone reach the game port.

- The 64 hex digit shared secret is read from standard input (one line, an anonymous pipe)
  before the world loads. A terminal, a missing or malformed secret, a non-loopback issuer
  address, or an argument that only resembles a gate flag (`--login_mode`,
  `--login-mode=required`, `--door_url`) ends the start with exit code 2. Setting
  `RUSTYOND_REQUIRE_DOOR` in the service environment makes a start without the door fail
  the same way, so a lost flag cannot open the server.
- The door proves itself per request; the secret never crosses the socket. It fetches
  `GET /challenge` (64 hex digits, single use, 10 s) and then
  `GET /issue/<challenge>/<proof>/<addr>/<key>/<ckey>`, where the last three are the
  lowercase hex of the player's address, key and ckey as stock DreamDaemon reports them and
  `proof = sha1(secret "/" sha1(secret "/" challenge "/" addr "/" key "/" ckey))` over the
  text exactly as sent. A pass is issued only when the engine's own `ckey()` of the key
  equals the door's.
- A pass is 256 random bits, lives 20 s, works once, and is bound to one key, one peer
  address and one engine process. One pending pass per ckey, eight per address, 4,096 in
  all. Issuing starts once the world can take players (after `Master` initialization on
  /tg/station).
- The first presentation waits one second before `world/IsBanned`. The same pass
  presented again from the same address ends every link on it; from any other address it
  is refused and nothing else changes. A fresh pass for a key that is already connected
  replaces the older link (quit 3), as a second login does on DreamDaemon.
- A stock client that reconnects returns to the address it was last sent to: the game
  port, with the pass that admitted it. The engine remembers the last 4,096 passes it
  admitted a player with and the address each was issued to. A spent pass from its own
  address admits nobody; its presenter is sent to the door for a new one (with
  `?retry=1`), even when its own query carries `&retry=1`, and the attempt is not
  counted as a failed proof. So Reconnect costs one trip round the door every time, and
  repeating it never bans the address. A spent pass from any other address, and a pass
  nobody was issued, are refused as before and do count. A link already closing after
  its own quit is not treated as a second presenter of its pass, and neither is a link
  carried over a round restart that offers its own pass again on the same socket. When
  the older link is past its one-second hold, the second presenter is sent to the door
  as well; inside the hold a second presenter with `&retry=1` is still refused.
- A link that has not sent its login within 15 s is closed. `world/Topic` is not handed
  the sender's `Keys` list in this mode (nor with `--require-hub-cert`): nothing can
  verify it.
- `RUSTYOND_DOOR_EVENTS` prints `[door]` event lines without names or pass values:
  `pass issued`, `pass redeemed`, `returning pass`, `redirect`,
  `sign-in retry refused`, `link closed before handshake`, `link closed before login`
  and the VM identity match. `duplicate pass; revoking associated links` is always
  printed. Every login behind the door leaves one of them and so does every link that
  ends without one, so a log shows how far a returning player got. Raw socket logging
  and replay capture stay off, as with `--require-hub-cert`.

Not compared with dd.exe: nothing here has a stock counterpart except the duplicate-login
quit reason.

## World lifecycle on the wire

With the VM serving, a login waits for `world/IsBanned(key, address,
computer_id, "seeker")` before the link gets its config, skin and resource
frames, as in DD's `CheckBans`; an `IsBanned` that sleeps is waited for (the
engine hooks the suspended call and finishes the login when it returns). A
refusal sends `0x00b6` "Banned by host: <message>" (when the result list has a
`message`, or else a `desc`) and `0x0000` reason 10. Once `client/New`
returns, however long it sleeps, a client with no mob gets `0x0000` reason 0
and is deleted (`Link_FinishLogin`). New's return value is not read: dd.exe's
check ignores it, so a `client/New` that calls `..()` and returns null keeps
its client, despite the DM reference. A `0x0083` world Topic on a fresh link
(TGS, status tools) calls `world/Topic(T, "ip[:port]", null, Keys)` (Keys is
null unless flag 2 names a key) and gets `0x0083 [0x2a][f32]` or
`[0x06][cstring]` back, also after a sleep. DD's per-IP limiter applies
(`ServerRecordSrv2SrvMessage`: loopback and the world's own address exempt; 100
messages within 5 s or 200 within 10 s ban the IP for the session and drop the
link). A shutdown (`del world`, `shutdown()`) runs `world/Del` and closes every
link.

Unverified against dd.exe: the reply bytes (the reply callback is not
decompiled; the format matches OpenDream and status tools), what DD sends for
a null or object result (rustyond sends nothing and prints a `[rustyond]`
line), and whether DD closes a topic link after replying (rustyond leaves it
open, so idle topic links are not timed out). A login from an IP the limiter
banned is logged but not refused (dd.exe treats it as a host ban).

Still missing (re-queued as their own packages): `world/Reboot()`'s built-in
(s2c `0x001e` to every link, the recycled-link re-handshake, and reloading the
DMB in-process; `run()` has to keep the `Server` across a VM rebuild; `..()`
prints a `[rustyond]` line and the world keeps running), `world.Export` to
`byond://` and `http://`, `world.Import`, c2s `0x002a`, `0x0000` reasons 6-9,
and the encrypted key tail of `0x0083`.

## Things that are correct but look wrong

- `0x0008`'s `new` array is empty by design. `pos` creates the record
  (`fresh=true` in Fugue's model). Sending both retracts the position.
- Mobs and objs are numbered independently; both may be id 0. The client sets
  `0x8000_0000` for mobs itself, so lookups (input refs, polls) always carry the
  table.
- The initial `0x0007` names the player's **base** appearance (flags `0x86`);
  all four movement frames name directional records (flags `0x286`).
- The tool sees two different `0x0037` meanings: our capture uses it for tick
  timing (`[tick ms][frame ms]`), while an older code path used it for extended
  configuration. Verify before changing either.

## Verification commands

```
cargo test --release
powershell -NoProfile -ExecutionPolicy Bypass -File tests\probes_diff\run_diff.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File tests\probes_diff\run_diff.ps1 -Probe moveprobe
```

The harness runs `target/<build>/byond-dmb.exe` (`-Build`, default release) and
never builds it; `cargo test` doesn't either. Run `cargo build --release` (or
`--profile fast` with `-Build fast`) after changing `src/`, or the suite tests
the previous build.

## Reference

`toomykins/fugue` (Unlicense) is the authority used here. Read
`proto/g3_inview.cpp` for the object arrays, `proto/g2_mapview.cpp` for the
refresh machine, and `model/world.cpp` for what a record does to the client's
model. Behaviour only; do not copy code into this repo.
