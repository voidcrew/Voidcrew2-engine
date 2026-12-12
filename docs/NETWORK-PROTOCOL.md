# Network protocol reference — Fugue

`toomykins/fugue` (Unlicense, https://github.com/toomykins/fugue) is a native BYOND
client with one decoder per s2c message under `proto/`. It is the best available
behavioural reference for the desktop wire; check its layouts against a real
dd.exe capture before relying on a field.

This note records only the message grammar Rustyond needs, so the code has a
cited source rather than guesses. It is a behaviour summary, not copied code.

## Framing and ordering

- s2c: `[type u16 BE][len u16 BE][body]`.
- 0x0007 and 0x0008 share **one** object-update grammar, `proto/g3_inview.cpp`.
  Counts are **u8**, not u16/u32.
- `0x0061` (map refresh) arms a footprint; the following `0x0020` consumes it.
- Appearances (`0x0026`) must be published before anything references their ids.

## 0x0008 / 0x0007 object arrays

Ten counted arrays, in this order; every record starts `[id u32][key u16]`:

| # | Array | Payload after the record header |
|---|---|---|
| 1 | `new` | none (bare records) |
| 2 | `pos` | `x u16, y u16, z u16` |
| 3 | `bind` | `other u32` |
| 4 | `dir` | `dir u8` |
| 5 | `appearance` | `appid u32` |
| 6 | `pixel` | four `s16` |
| 7 | `bounds` | four `s16` |
| 8 | `step` | `s16, s16, u32` |
| 9 | `visContents` | `u16` count, then `[type u8][value u32]` |
| 10 | `particles` | `u32 particleID`; if not `0xffff`, `u16` len + block, then generators |

Arrays 6–10 are present only while bytes remain; a body may stop after array 5.
`0x0007` prefixes this with `[flags u8]` and optional eye/vision fields.

Each array is **independently** u8-counted. Above 255 objects the update must be
split into several complete frames; chunking each array separately corrupts the
stream.

`id` is a record identity that later arrays reuse; `key` is the generation.
Using `0` for every object makes DreamSeeker treat them as one atom.

Record ids are **per table**: `0x0008` addresses the obj table and
`0x0007`/`0x0009` the mob table, and the client ORs `0x8000_0000` for mobs
itself. So a mob and an obj may both be id 0, and the single-object capture's
obj is id 0.

`new` is *not* required to introduce a record: `pos` creates one
(`record(..., fresh=true)` in Fugue's model). `new` is for a bare record with no
position, and sending an object in both `new` and `pos` retracts the position
that follows.

The stock capture's shape, per object: `new`, `pos`, `bind`, `dir`,
`appearance`, a zeroed `pixel` record, then `bounds`/`step`/`visContents`/
`particles` as zero counts, then one tail byte.

## 0x003e bounds

Twelve u16: `maxX, maxY, winW, winH, ?, ?, viewW, viewH, …`. `winW/winH` are the
map window in tiles and drive the refresh footprint; do not substitute the view.

## 0x0061 / 0x0020 refresh pair
- `0x0061`: `[originX u16][originY u16][z u16]` then wide RLE cells of turf
  appearance ids. Full refresh every time.
- `0x0020`: wide RLE of **area indices** (not appearance ids) for the footprint
  armed by the refresh, then `[count u16]` × `[index u32][appid u32]` binds.

Both use `lastID = 0xffff` and a run marker `0xffffffff`; the first cell of a run
is emitted only when the value changes.

## 0x0009 / 0x0024 / 0x0038

- `0x0009`: `[ref u32][appid u32][pad]` binds a **mob** record (the self/player).
- `0x0024`: same shape, binds an **obj** record.
- `0x0038`: `[appid u32]` + 1–4 `u16`; rebinds the client flyweight.

## 0x0026 appearance

`[appid u32][name cstr][suffix cstr][icon_res u32][icon_state cstr][text cstr]`
`[maptext cstr][w u16][h u16][x s16][y s16][dir u8][appearance_flags u32]`
three `[tag u8 (+ id u32 iff tag==2)]`, `[icon_ref u32]`,
`[nverbs u16][u16…]`, `[noverlays u16][u32…]`, `[nunderlays u16][u32…]`,
`[layer f32][screen_loc cstr][vars_mask]` then per-bit payloads.

The captured `world.rs` templates are a subset of this; they remain the
byte-exact fixtures for the minimal world.

`src/net/appearance.rs` writes this layout field by field. All five stock
records (mob, client, floor, area, obstacle) plus the four directional mob
frames rebuild byte-for-byte from `KindDefaults` + VM fields; the capture is the
test, not the template.

### Alpha of a colour matrix

Measured on dd.exe 516.1689 with the load client's `--wire` record (a world of named HUD
objects, images and overlays; the byond-re source was not on the machine, so this is a
table of cases, not the rule from the source). Vars bit `0x40` is the colour word (RGBA
bytes), bit `0x400` the 20-float matrix whose 16th float is the alpha term.

For an atom or an `/image` with a matrix in `color`:

| DM, in order | colour word | alpha term | `alpha` reads |
|---|---|---|---|
| `color = M(aa 1)`, `alpha = 128` | absent | 128/255 | 128 |
| class `alpha = 0`, `color = M(aa 1)`, `alpha = 128` | `ff ff ff 00` | 128/255 | 128 |
| `alpha = 128`, `color = M(aa 1)` | `ff ff ff 80` | 1.0 | 255 |
| `color = M(aa 0.5)` | absent | 0.5 | 127 |
| `color = M(aa 0.5)`, `alpha = 255` | absent | 1.0 | 255 |
| `alpha = 128`, `color = ` 12 numbers | `ff ff ff 80` | 128/255 | 128 |
| `color = ` 12 numbers, `alpha = 128` | absent | 128/255 | 128 |
| `color = M`, `alpha = 128`, `color = null` | absent, no matrix | | 255 |
| `color = M`, `alpha = 128`, `color = "#ff0000"` | `ff 00 00 80`, no matrix | | 128 |
| `color = M`, then `animate(alpha = 0, time = 30)` | absent in both looks | 1.0 to 0.0 | 0 |

So `alpha = N` stores N/255 in the matrix and leaves the colour word as it was before the
matrix was assigned; `alpha` reads back from the matrix; a 16-or-more number list is taken
as given. A real client draws such an appearance from its matrix: the game's landing view
planet is sent with colour word alpha 0 for its whole visible life.

rustyond stores N/255 in the matrix on every `alpha` write to an atom or image whose
`color` is a list (`alpha_in_color_matrix`, `src/runtime/state.rs`). Differences left:
`alpha` still reads the last value written (rows 3 to 5 read 128, 255 and 255), the colour
word carries that value instead of dd.exe's stale one, and `color = null` or a new
12-number list after a fade leaves the alpha at its last value (on dd.exe the alpha went
with the old matrix: 255 again). A `/mutable_appearance` is not covered: dd.exe drops
its matrix when `alpha` is written after `color` on a fresh one (the overlay goes out with
colour word alpha N and no matrix) but keeps it, alpha term N/255, on one copied from an
atom. `animate(color = M, alpha = N)` in one call also drops the matrix on dd.exe, while
`animate(alpha = N, color = M)` sends colour word alpha N with the matrix as given. A
matrix in a type's compiled `color` is sent by dd.exe; rustyond sends an `/image` type's
but not an atom type's.

## 0x006d sound

`[resID u32][repeat u8][wait u8][channel u8][volume u16]`, then a marker byte:
`0x01` → pan u16, frequency f32, priority u8, status u8, environment i8;
`0x02` → x/y/z/falloff f32; `0x10` → wide channel u16. Markers combine. A sound
with no marker is 10 bytes.

