//! S2C `0x00f0`: an object's animate() step list.
//!
//! Layout for a 516.1667 client (DD's ServerSendAnimateMsg; Fugue `dec_s2c_00f0_animate.cpp`):
//!
//! ```text
//! [kind u8][ref u32][ver u16][delay f32][chain u8 = !is_chain][count u16]
//! per step:
//!   [from appid u32][to appid u32][time f32][loop i32][easing u8]
//!   [flags u8, with 0x80 set when a u16 of flags >> 16 follows]
//!   [delay f32]   first step of a sequence, or the step after a slice step
//!   [seq u16]
//!   [tag u32]     the message's first step when `fresh`, and every sequence's first step
//!   [command \0]  when flags has 0x10000000
//!   [slice f32]   when flags has 0x8
//! ```
//!
//! Fugue names the u16 `tag` and the u32 `TimeBase`; the bytes are the same. DD's step
//! node holds the sequence id it takes from its global counter at offset 0x34 (the u16)
//! and the tag string id at 0x40 (the u32), which is where these names come from. Only
//! a step that starts a sequence takes a fresh id; appended steps keep stale bytes.
//!
//! `delay` values are the step's start minus the send time. The byte after the
//! delay is `!is_chain`: 1 for a fresh message, 0 for one that appends to the last
//! sequence. DD sends one message per `animate()` call, so a fresh message usually
//! holds one step too; a whole list is sent when an object enters view. DD never
//! sends the internal 0x8000 bit, nor bit 31 for an object other than the one it
//! reserves it for.

use super::bytes::Writer;
use super::snapshot::PagedMap;
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::sync::Arc;

pub const S2C_ANIMATE: u16 = 0x00f0;

/// One step as it goes on the wire.
#[derive(Clone, Debug, PartialEq)]
pub struct WireAnimStep {
    pub from: u32,
    pub to: u32,
    pub time: f32,
    pub loops: i32,
    pub easing: u8,
    pub flags: u32,
    /// World time the step starts (deciseconds).
    pub start: f64,
    pub seq: u16,
    pub tag: u32,
    pub command: Option<String>,
    pub slice: f32,
}

const HEAD_FLAGS: u32 = 0x4000_0000 | 0x4;
const SLICE: u32 = 0x8;
const HAS_COMMAND: u32 = 0x1000_0000;

/// Build the `0x00f0` body for one object. `chain` is DD's `is_chain`: an
/// `animate()` call that extends the last sequence sends `true` (wire byte 0);
/// a fresh list or a replay sends `false` (wire byte 1). `send_time` is DD's
/// `DAT_1042dad8`, the previous tick's time; step starts are the active tick
/// value, so a step made this tick has a delay of one `tick_lag`.
pub fn animate_body(
    kind: u8,
    reference: u32,
    ver: u16,
    chain: bool,
    steps: &[WireAnimStep],
    send_time: f64,
) -> Vec<u8> {
    let mut w = Writer::with_capacity(14 + steps.len() * 32);
    let delay = steps.first().map_or(0.0, |s| (s.start - send_time) as f32);
    w.u8(kind).u32le(reference).u16le(ver).f32le(delay).u8(!chain as u8).u16le(steps.len() as u16);
    // Fugue writes the u32 tag on the first step of a fresh list. An append
    // frame writes it only when a step carries the head (0x40000004) flags.
    let mut want_tag = !chain;
    let mut after_slice = false;
    for step in steps {
        let flags = step.flags & !0x8000 & !0x8000_0000;
        w.u32le(step.from).u32le(step.to).f32le(step.time).u32le(step.loops as u32).u8(step.easing);
        if flags & 0xffff_0000 != 0 {
            w.u8((flags as u8) | 0x80).u16le((flags >> 16) as u16);
        } else {
            w.u8(flags as u8);
        }
        let head = flags & HEAD_FLAGS != 0;
        if head || after_slice {
            w.f32le((step.start - send_time) as f32);
        }
        w.u16le(step.seq);
        if head {
            want_tag = true;
        }
        if want_tag {
            w.u32le(step.tag);
            want_tag = false;
        }
        if flags & HAS_COMMAND != 0 {
            // DD's animate writer copies the command string id verbatim with
            // NetMsg::PutStr, so text macros stay raw `FF xx` here too.
            w.cstr_wire(step.command.as_deref().unwrap_or(""));
        }
        after_slice = flags & SLICE != 0;
        if after_slice {
            w.f32le(step.slice);
        }
    }
    w.finish()
}

/// One recorded step handed to the net loop: the bodies (built with id 0) of the
/// appearance before and after it, or `None` when the net loop already holds its ids.
pub struct AnimStepInput {
    pub uid: u64,
    /// The animate() call that recorded this step. Steps from one call make one
    /// `0x00f0`, as they do in DD.
    pub call_id: u64,
    /// Whether that call continued the last sequence (wire byte 0, not 1).
    pub continued: bool,
    pub from: Option<Vec<u8>>,
    pub to: Option<Vec<u8>>,
    /// `from`/`to` are filled in from the interned ids.
    pub step: WireAnimStep,
    /// World time this sequence ends. A retired step keeps its appearance ids
    /// until then: an old image can still be fading on a client after its VM
    /// object has been reused by a new message.
    pub retain_until: f64,
}

/// One object's new step list.
pub struct AnimInput {
    pub object: u32,
    pub steps: Vec<AnimStepInput>,
    /// Send the list to the clients that see the object (an animate() call changed it).
    /// False when only finished sequences were dropped.
    pub send: bool,
    /// Images publish individual calls; map and screen atoms publish their full list.
    pub immediate: bool,
}

/// A step in the list last sent, with the call that made it and the appearance ids it
/// holds (one acquire each for `from` and `to`). Kept steps reuse those ids when the
/// list is sent again; an object entering a client's view replays the whole list.
#[derive(Clone)]
pub struct CachedAnimStep {
    pub uid: u64,
    pub call_id: u64,
    pub continued: bool,
    pub step: WireAnimStep,
    pub retain_until: f64,
}

/// The step lists the clients were last sent, plus steps retired by a new
/// sequence on a reused object. Retired steps keep their appearance ids alive
/// until their animation would have finished on the client.
#[derive(Default)]
pub struct AnimCache {
    objects: PagedMap<u32, Arc<Vec<CachedAnimStep>>>,
    retired: BinaryHeap<Reverse<RetiredEndpoints>>,
}

/// Only the two references and their expiry survive retirement. A long loop at
/// the front of the old list forced every later pruning pass to revisit it.
struct RetiredEndpoints {
    expires: f64,
    from: u32,
    to: u32,
}

impl Ord for RetiredEndpoints {
    fn cmp(&self, other: &Self) -> Ordering {
        self.expires.total_cmp(&other.expires)
            .then_with(|| (self.from, self.to).cmp(&(other.from, other.to)))
    }
}

impl PartialOrd for RetiredEndpoints {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}
impl PartialEq for RetiredEndpoints {
    fn eq(&self, other: &Self) -> bool { self.cmp(other) == Ordering::Equal }
}
impl Eq for RetiredEndpoints {}

impl AnimCache {
    pub(super) fn census(&self, vm: &crate::runtime::Vm<'_>) -> serde_json::Value {
        let now = vm.world.time.get();
        let mut image_steps = 0;
        let mut indefinite = 0;
        let mut overdue = 0;
        let mut long_future = 0;
        let mut invalid = 0;
        let mut bytes = self.objects.memory_bytes() + self.retired.capacity() * size_of::<RetiredEndpoints>();
        let mut classes = std::collections::BTreeMap::<&str, [usize; 3]>::new();
        let heap = vm.heap();
        for (&object, steps) in self.objects.entries() {
            let class = heap.class_of(object).and_then(|id| vm.class_paths.get(id as usize))
                .map_or("<gone>", String::as_str);
            let row = classes.entry(class).or_default();
            row[0] += 1;
            row[1] += steps.len();
            bytes += crate::engine::memory::vec_bytes(steps);
            if vm.is_image_object(object) { image_steps += steps.len(); }
            for step in steps.iter() {
                bytes += step.step.command.as_ref().map_or(0, String::capacity);
                let end = step.retain_until;
                if !end.is_finite() { invalid += 1; }
                else if end < 0.0 { indefinite += 1; row[2] += 1; }
                else if end < now - 3.5 { overdue += 1; }
                else if end > now + 600.0 { long_future += 1; }
            }
        }
        serde_json::json!({"objects": self.objects.len(),
            "step_capacity_bytes": bytes, "by_class": classes,
            "class_columns": ["targets", "steps", "indefinite_steps"],
            "active_steps": self.objects.values().map(|s| s.len()).sum::<usize>(),
            "image_steps": image_steps, "indefinite_steps": indefinite, "overdue_steps": overdue,
            "end_over_60s_ahead_steps": long_future, "nonfinite_end_steps": invalid,
            "retired_steps": self.retired.len()})
    }

    pub(super) fn snapshot(&self) -> PagedMap<u32, Arc<Vec<CachedAnimStep>>> { self.objects.clone() }

    /// Stock sends the chain already recorded at the instant an image is shown.
    /// Later calls in the same network pass are sent individually to that viewer.
    pub(super) fn before_create(&self, object: u32, order: u64) -> Vec<WireAnimStep> {
        self.objects.get(&object).into_iter().flat_map(|steps| steps.iter())
            .filter(|s| s.call_id < order).map(|s| s.step.clone()).collect()
    }

    /// The uids of the steps already interned for `object`. The send pass reuses their
    /// appearance ids, so it need not build their bodies again.
    pub(super) fn cached_uids(&self, object: u32) -> std::collections::HashSet<u64> {
        self.objects.get(&object).map(|steps| steps.iter().map(|s| s.uid).collect()).unwrap_or_default()
    }

    pub fn take(&mut self, object: u32) -> Vec<CachedAnimStep> {
        self.objects.remove(&object).map(Arc::unwrap_or_clone).unwrap_or_default()
    }

    pub fn put(&mut self, object: u32, steps: Vec<CachedAnimStep>) {
        if steps.is_empty() {
            self.objects.remove(&object);
        } else {
            self.objects.insert(object, Arc::new(steps));
        }
    }

    /// Keep steps dropped from an object's list alive for as long as their
    /// animation can still run on a client.
    pub fn retire(&mut self, steps: impl IntoIterator<Item = CachedAnimStep>, now: f64) {
        self.retired.extend(steps.into_iter().map(|step| {
            // A negative end denotes an active infinite loop. Once replaced,
            // stopped or deleted, that loop finishes at the retirement boundary.
            let end = if step.retain_until >= 0.0 { step.retain_until } else { now };
            Reverse(RetiredEndpoints { expires: end + 3.5, from: step.step.from, to: step.step.to })
        }));
    }

    /// Release looks whose animations have finished. `world` is passed by the
    /// caller so the allocator can recycle their ids only now.
    pub fn prune(&mut self, world: &mut super::wire::WireWorld, now: f64) {
        while self.retired.peek().is_some_and(|next| next.0.expires < now) {
            let Reverse(step) = self.retired.pop().unwrap();
            world.release_appearance(step.from);
            world.release_appearance(step.to);
        }
    }
}

thread_local! {
    static NOTED: std::cell::RefCell<std::collections::HashSet<&'static str>> = Default::default();
}

/// Say once per kind that rustyond does not send a frame DD would send.
pub fn note_unsent(what: &'static str) {
    if NOTED.with(|n| n.borrow_mut().insert(what)) {
        eprintln!("[rustyond] animate(): no 0x00f0 frame is sent for {what} yet");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(flags: u32) -> WireAnimStep {
        WireAnimStep {
            from: 10, to: 11, time: 5.0, loops: 1, easing: 0, flags,
            start: 100.0, seq: 3, tag: 0, command: None, slice: 0.0,
        }
    }

    #[test]
    fn retired_steps_keep_their_looks_until_the_animation_ends() {
        let mut world = super::super::wire::capture_world_for_tests();
        let (from, _, _) = world.intern_appearance(vec![0, 0, 0, 0, 0x33]);
        let (to, _, _) = world.intern_appearance(vec![0, 0, 0, 0, 0x44]);
        let mut wire_step = step(0);
        wire_step.from = from;
        wire_step.to = to;
        let mut cache = AnimCache::default();
        cache.retire([CachedAnimStep {
            uid: 1,
            call_id: 1,
            continued: false,
            step: wire_step,
            retain_until: 50.0,
        }], 10.0);
        let allocation = cache.retired.as_slice().as_ptr();
        let capacity = cache.retired.capacity();
        for _ in 0..1_024 {
            cache.prune(&mut world, 50.0);
            assert_eq!(cache.retired.as_slice().as_ptr(), allocation);
            assert_eq!(cache.retired.capacity(), capacity);
        }
        assert!(world.appearances.contains_key(&from), "a live fade still names its old look");
        assert!(world.appearances.contains_key(&to));
        cache.prune(&mut world, 60.0);
        assert!(!world.appearances.contains_key(&from));
        assert!(!world.appearances.contains_key(&to));
    }

    #[test]
    fn stopped_infinite_animation_releases_both_endpoints_after_grace() {
        let mut world = super::super::wire::capture_world_for_tests();
        let (from, _, _) = world.intern_appearance(vec![0, 0, 0, 0, 0x99]);
        let (to, _, _) = world.intern_appearance(vec![0, 0, 0, 0, 0x98]);
        let mut wire = step(0);
        wire.from = from;
        wire.to = to;
        wire.loops = -1;
        let mut cache = AnimCache::default();
        cache.put(7, vec![CachedAnimStep {
            uid: 1, call_id: 1, continued: false, step: wire, retain_until: -1.0,
        }]);
        cache.prune(&mut world, 1_000.0);
        assert!(world.appearances.contains_key(&to));
        let stopped = cache.take(7);
        cache.retire(stopped, 1_000.0);
        cache.prune(&mut world, 1_003.5);
        assert!(world.appearances.contains_key(&from));
        cache.prune(&mut world, 1_004.0);
        assert!(!world.appearances.contains_key(&from));
        assert!(!world.appearances.contains_key(&to));
    }

    /// A reader that follows Fugue's `dec_s2c_00f0_animate.cpp` field by field, so the
    /// writer is checked against an independent decoder rather than against itself.
    #[derive(Debug, PartialEq)]
    struct Decoded {
        kind: u8,
        reference: u32,
        ver: u16,
        delay: f32,
        chain: u8,
        steps: Vec<DecodedStep>,
    }

    #[derive(Debug, PartialEq)]
    struct DecodedStep {
        from: u32,
        to: u32,
        time: f32,
        loops: i32,
        easing: u8,
        flags: u32,
        /// Fugue's u16 `tag`.
        fugue_tag: u16,
        delay: Option<f32>,
        /// Fugue's u32 `TimeBase`.
        time_base: Option<u32>,
        text: String,
        ext: Option<f32>,
    }

    fn fugue_decode(body: &[u8]) -> Decoded {
        let mut at = 0usize;
        let mut take = |n: usize| {
            let s = &body[at..at + n];
            at += n;
            s.to_vec()
        };
        let u8_ = |b: Vec<u8>| b[0];
        let u16_ = |b: Vec<u8>| u16::from_le_bytes([b[0], b[1]]);
        let u32_ = |b: Vec<u8>| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let kind = u8_(take(1));
        let reference = u32_(take(4));
        let ver = u16_(take(2));
        let delay = f32::from_bits(u32_(take(4)));
        let chain = u8_(take(1));
        let n = u16_(take(2));
        let mut steps = Vec::new();
        let mut prev_ext = false;
        let mut want_base = chain != 0;
        for _ in 0..n {
            let from = u32_(take(4));
            let to = u32_(take(4));
            let time = f32::from_bits(u32_(take(4)));
            let loops = u32_(take(4)) as i32;
            let easing = u8_(take(1));
            let lo = u8_(take(1));
            let mut flags = u32::from(lo);
            if lo & 0x80 != 0 {
                flags |= u32::from(u16_(take(2))) << 16;
            }
            let head = flags & (0x4000_0000 | 0x4) != 0;
            let delay = (head || prev_ext).then(|| f32::from_bits(u32_(take(4))));
            let fugue_tag = u16_(take(2));
            if head {
                want_base = true;
            }
            let time_base = want_base.then(|| u32_(take(4)));
            want_base = false;
            let mut text = String::new();
            if flags & 0x1000_0000 != 0 {
                loop {
                    let ch = u8_(take(1));
                    if ch == 0 {
                        break;
                    }
                    text.push(ch as char);
                }
            }
            let ext = (flags & 0x8 != 0).then(|| f32::from_bits(u32_(take(4))));
            prev_ext = flags & 0x8 != 0;
            steps.push(DecodedStep { from, to, time, loops, easing, flags, fugue_tag, delay, time_base, text, ext });
        }
        assert_eq!(at, body.len(), "trailing bytes");
        Decoded { kind, reference, ver, delay, chain, steps }
    }

    #[test]
    fn empty_list_stops_the_animation() {
        let body = animate_body(2, 0x0200_0001, 7, false, &[], 50.0);
        assert_eq!(body, [2, 1, 0, 0, 2, 7, 0, 0, 0, 0, 0, 1, 0, 0]);
    }

    #[test]
    fn chained_and_tagged_lists_decode_as_fugue_reads_them() {
        // A plain step, a chained step, then a tagged (parallel) sequence with a command.
        let mut tagged = step(0x4 | HAS_COMMAND);
        tagged.seq = 9;
        tagged.tag = 0x1234;
        tagged.start = 102.5;
        tagged.command = Some(".x".into());
        let mut chained = step(0);
        chained.from = 11;
        chained.to = 12;
        let first = step(0);
        let body = animate_body(3, 77, 5, false, &[first, chained, tagged], 100.0);
        let d = fugue_decode(&body);
        assert_eq!((d.kind, d.reference, d.ver, d.delay, d.chain), (3, 77, 5, 0.0, 1));
        assert_eq!(d.steps.len(), 3);
        // Fugue's u16 "tag" is the sequence id; its u32 "TimeBase" is the tag string.
        assert_eq!(d.steps[0].fugue_tag, 3);
        assert_eq!(d.steps[0].time_base, Some(0));
        assert_eq!(d.steps[0].delay, None);
        assert_eq!((d.steps[1].from, d.steps[1].to, d.steps[1].time_base), (11, 12, None));
        let t = &d.steps[2];
        // As Fugue keeps it: the low byte still has the 0x80 "high word follows" bit.
        assert_eq!(t.flags, 0x4 | 0x80 | HAS_COMMAND);
        assert_eq!((t.fugue_tag, t.time_base, t.delay), (9, Some(0x1234), Some(2.5)));
        assert_eq!(t.text, ".x");
        assert_eq!(t.ext, None);
    }

    #[test]
    fn animate_command_keeps_text_macro_bytes() {
        let mut tagged = step(0x4 | HAS_COMMAND);
        tagged.command = Some("go \u{fffd}\u{16}now".into());
        let body = animate_body(3, 77, 5, false, &[tagged], 100.0);
        assert!(body.windows(b"go \xff\x16now\0".len())
            .any(|w| w == b"go \xff\x16now\0"));
    }

    #[test]
    fn append_frame_writes_no_initial_tag_but_keeps_a_new_sequence_tag() {
        // A continued call starts with an ordinary step: DD writes no u32 TimeBase
        // until a step in the frame itself starts a sequence.
        let mut continued = step(0);
        continued.start = 100.5;
        let body = animate_body(0x0d, 23, 0, true, &[continued], 100.0);
        let d = fugue_decode(&body);
        assert_eq!((d.delay, d.chain), (0.5, 0));
        assert_eq!(d.steps[0].time_base, None);

        let mut head = step(0x4);
        head.tag = 0x1234;
        let body = animate_body(0x0d, 23, 0, true, &[head], 100.0);
        let d = fugue_decode(&body);
        assert_eq!(d.chain, 0);
        assert_eq!(d.steps[0].time_base, Some(0x1234));
    }

    #[test]
    fn slice_step_carries_its_point_and_the_next_step_a_delay() {
        let mut slice = step(SLICE);
        slice.slice = 0.75;
        let body = animate_body(2, 1, 1, false, &[slice, step(0)], 100.0);
        let d = fugue_decode(&body);
        assert_eq!(d.steps[0].ext, Some(0.75));
        assert_eq!(d.steps[1].delay, Some(0.0));
    }

    #[test]
    fn internal_flag_bits_stay_off_the_wire() {
        let body = animate_body(2, 1, 1, false, &[step(0x8000_8000 | 0x4000_0000)], 100.0);
        let d = fugue_decode(&body);
        assert_eq!(d.steps[0].flags, 0x4000_0000 | 0x80);
    }
}
