//! A census of live arena slots, DM lists and mapped coordinates at one tick boundary.
use super::bridge::{self, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use super::jobs::{
    self, JobOutput,
    frozen::{Access, FrozenCx, FrozenSpec, Store},
};
use super::world_read::WorldRead;
use crate::runtime::Val;
use std::collections::BTreeMap;
use std::sync::OnceLock;

const CHUNK: usize = 128;

#[derive(Default)]
struct Counts {
    objects: BTreeMap<u32, u64>,
    tiles: BTreeMap<u32, u64>,
    lists: u64,
    alists: u64,
    checksum: u64,
}

// Stable FNV-1a of tagged little-endian records. Field storage can iterate in
// hash-table order, so fold separately keyed field records commutatively.
struct Record(u64);

impl Record {
    fn new(kind: u8, id: u32) -> Self {
        let mut r = Self(0xcbf29ce484222325);
        r.bytes(&[kind]);
        r.word(id);
        r
    }
    fn bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x100000001b3);
        }
    }
    fn word(&mut self, n: u32) {
        self.bytes(&n.to_le_bytes());
    }
    fn value(&mut self, v: Val) {
        self.bytes(&[v.tag]);
        self.word(v.data);
    }
}

impl Counts {
    fn atom(&mut self, read: &WorldRead<'_>, id: u32, tile_index: Option<usize>) {
        let Some(class) = read.class_of(id) else {
            return;
        };
        let mut r = if let Some(index) = tile_index {
            *self.tiles.entry(class).or_default() += 1;
            let mut r = Record::new(b'T', id);
            r.bytes(&(index as u64).to_le_bytes());
            if let Some(tile) = read.tile(id) {
                r.bytes(&[tile.flags]);
                r.bytes(&tile.image.to_le_bytes());
                if let Some(look) = tile.look {
                    r.word(look.class);
                    r.bytes(&look.image.to_le_bytes());
                    r.bytes(&[look.junction]);
                    r.bytes(&look.variant.to_le_bytes());
                }
            }
            r
        } else {
            *self.objects.entry(class).or_default() += 1;
            Record::new(b'O', id)
        };
        r.word(class);
        let mut fields = 0u64;
        read.own_fields(id, |field, value| {
            let mut f = Record::new(b'F', field);
            f.value(value);
            fields = fields.wrapping_add(f.0);
        });
        r.bytes(&fields.to_le_bytes());
        for &child in read.contents(id) {
            r.word(child);
        }
        self.checksum = self.checksum.wrapping_add(r.0);
    }

    fn list(&mut self, read: &WorldRead<'_>, id: u32) {
        let lists = read.lists();
        let Some(values) = lists.positions(id) else {
            return;
        };
        self.lists += 1;
        let alist = lists.is_alist(id);
        self.alists += u64::from(alist);
        let mut r = Record::new(b'L', id);
        r.bytes(&[u8::from(alist)]);
        r.bytes(&(values.len() as u64).to_le_bytes());
        for &v in values {
            r.value(v);
        }
        for (k, v) in lists.associations(id).unwrap() {
            r.value(k);
            r.value(v);
        }
        self.checksum = self.checksum.wrapping_add(r.0);
    }

    fn merge(&mut self, other: Self) {
        for (class, count) in other.objects {
            *self.objects.entry(class).or_default() += count;
        }
        for (class, count) in other.tiles {
            *self.tiles.entry(class).or_default() += count;
        }
        self.lists += other.lists;
        self.alists += other.alists;
        self.checksum = self.checksum.wrapping_add(other.checksum);
    }
}

struct CensusText(String);

fn census(read: &WorldRead<'_>, cx: &FrozenCx<'_>) -> Result<JobOutput, String> {
    let objects = read.arena_len();
    let tiles_start = objects + read.lists().len();
    let len = tiles_start + read.tile_slots();
    let chunks: Vec<_> = (0..len.div_ceil(CHUNK)).map(|_| OnceLock::new()).collect();
    cx.par_for(len, CHUNK, |i, range, _| {
        let mut counts = Counts::default();
        for index in range {
            if index < objects {
                counts.atom(read, index as u32, None);
            } else if index < tiles_start {
                counts.list(read, (index - objects) as u32);
            } else {
                let cell = index - tiles_start;
                if let Some(id) = read.tile_slot(cell) {
                    counts.atom(read, id, Some(cell));
                }
            }
        }
        chunks[i].set(counts).ok().expect("unique census chunk");
    });
    let mut counts = Counts::default();
    for chunk in chunks {
        counts.merge(chunk.into_inner().expect("completed census chunk"));
    }
    let result = serde_json::json!({
        "objects": counts.objects.values().sum::<u64>(),
        "objects_by_class": counts.objects,
        "lists": counts.lists,
        "alists": counts.alists,
        "tiles": counts.tiles.values().sum::<u64>(),
        "tiles_by_class": counts.tiles,
        "checksum": format!("{:016x}", counts.checksum),
    });
    Ok(Box::new(CensusText(result.to_string())))
}

fn submit(cx: &BridgeCx, _: &[Val]) -> BridgeResult {
    let spec = FrozenSpec {
        system: "census",
        seed: 0,
        // Two numeric-key histograms plus fixed JSON fields and builtin classes.
        bytes_hint: 1024 + cx.vm.class_paths.len() * 128,
        access: Access::new(
            &[
                Store::Objects,
                Store::Lists,
                Store::Tiles,
                Store::Columns,
                Store::Contents,
            ],
            None,
        ),
        run: Box::new(census),
        output_hash: |v| {
            v.downcast_ref::<CensusText>()
                .map(|s| jobs::digest(s.0.bytes()))
        },
    };
    let handle = cx.vm.engine.jobs.submit_frozen(cx.vm.now.get(), spec)?;
    Ok(BridgeOut::Value(Val::num(handle.map_or(0, |h| h.0) as f32)))
}

fn result(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let h = jobs::handle(cx, args)?;
    let jobs = &cx.vm.engine.jobs;
    let bytes = jobs.take_output::<CensusText>(h)?;
    jobs.record_commit(cx.vm.now.get(), h)?;
    Ok(BridgeOut::Value(bridge::make_text(cx, &bytes.0)))
}

pub(super) fn entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_instance_census_extent",
            system: "census",
            min_args: 0,
            max_args: 0,
            call: |cx, _| Ok(BridgeOut::Value(Val::num(cx.frame.heap().arena_len() as f32))),
        },
        BridgeEntry {
            name: "rd_instance_census_page",
            system: "census",
            min_args: 5,
            max_args: 5,
            call: instance_page,
        },
        BridgeEntry {
            name: "rd_census",
            system: "census",
            min_args: 0,
            max_args: 0,
            call: submit,
        },
        BridgeEntry {
            name: "rd_census_result",
            system: "census",
            min_args: 1,
            max_args: 1,
            call: result,
        },
    ]
}

/// Count a bounded part of one live instance-census walk. Z zero selects the
/// object arena. Physical planes use the width captured at the start of the
/// walk so an XY expansion between pages cannot shift existing coordinates.
fn instance_page(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    use crate::engine::tiles::tile_id;
    use crate::runtime::atom_coords;

    let z = bridge::arg_int(cx, args, 0)?;
    let width = bridge::arg_int(cx, args, 1)?;
    let first = bridge::arg_int(cx, args, 2)?;
    let len = bridge::arg_int(cx, args, 3)?;
    let filter = args[4];
    if !(0..=2048).contains(&z) || !(1..=1024).contains(&width)
        || !(0..=i64::from(u32::MAX)).contains(&first) || !(1..=4096).contains(&len)
        || (z != 0 && first + len > width * 1024)
        || (z == 0 && first + len > i64::from(u32::MAX))
    {
        return Err("invalid instance census page".into());
    }
    if filter != Val::null() {
        bridge::arg_class(cx, args, 4)?;
    }
    let heap = cx.frame.heap();
    let mut types = BTreeMap::new();
    let mut by_z = BTreeMap::new();
    let mut total = 0;
    for index in first..first + len {
        let id = if z == 0 { index as u32 } else {
            tile_id((index % width + 1) as u16, (index / width + 1) as u16, z as u16)
        };
        let kind = heap.kind_of(id);
        if kind == 0 { continue; }
        if filter == Val::null() {
            if !matches!(kind, 0x08..=0x0b) { continue; }
            if matches!(kind, 0x08 | 0x09) {
                let level = atom_coords(cx.frame, id).map_or(0, |(_, _, level)| level);
                *by_z.entry(level).or_insert(0u32) += 1;
            }
        } else if !cx.vm.istype_value(cx.frame, Val::object(id), filter) {
            continue;
        }
        let ty = heap.get(id, cx.vm.type_field).unwrap_or_else(Val::null);
        *types.entry((ty.tag, ty.data)).or_insert(0u32) += 1;
        total += 1;
    }
    let lists = cx.frame.lists();
    let type_counts = bridge::make_list(cx, &[]);
    for ((tag, data), count) in types {
        lists.set(type_counts.data, Val { tag, data }, Val::num(count as f32));
    }
    let levels = bridge::make_list(cx, &[]);
    for (level, count) in by_z {
        lists.set(levels.data, bridge::make_text(cx, &level.to_string()), Val::num(count as f32));
    }
    Ok(BridgeOut::Value(bridge::make_list(cx, &[Val::num(total as f32), type_counts, levels])))
}
