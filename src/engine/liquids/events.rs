//! Bounded, tile-coalesced event queue and movable watch-class matcher.

use super::{BandNotice, MixNotice};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingBand {
    pub old_kind: u8,
    pub old_band: u8,
    pub new_kind: u8,
    pub new_band: u8,
    pub amount: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingMix {
    pub winner: u8,
    pub other: u8,
    pub total: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum QueuedEvent {
    Band(BandNotice),
    Mix(MixNotice),
}

#[derive(Default)]
pub(crate) struct EventQueue {
    /// Keyed by `(z, y, x)` for canonical drain ordering and per-tile coalescing.
    bands: BTreeMap<(u16, u16, u16), PendingBand>,
    mixes: BTreeMap<(u16, u16, u16), PendingMix>,
    pub dropped: u64,
    pub total_emitted: u64,
}

impl EventQueue {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.bands.len() + self.mixes.len()
    }

    pub(crate) fn push_band(&mut self, n: BandNotice, max_events: usize) -> bool {
        let key = (n.z, n.y, n.x);
        if let Some(existing) = self.bands.get_mut(&key) {
            existing.new_kind = n.new_kind;
            existing.new_band = n.new_band;
            existing.amount = n.amount;
            if (existing.old_kind, existing.old_band) == (existing.new_kind, existing.new_band) {
                self.bands.remove(&key);
            }
            return true;
        }
        if self.len() >= max_events {
            self.dropped += 1;
            return false;
        }
        self.bands.insert(
            key,
            PendingBand {
                old_kind: n.old_kind,
                old_band: n.old_band,
                new_kind: n.new_kind,
                new_band: n.new_band,
                amount: n.amount,
            },
        );
        self.total_emitted += 1;
        true
    }

    pub(crate) fn push_mix(&mut self, n: MixNotice, max_events: usize) -> bool {
        let key = (n.z, n.y, n.x);
        if let Some(existing) = self.mixes.get_mut(&key) {
            existing.winner = n.winner;
            existing.other = n.other;
            existing.total = n.total;
            return true;
        }
        if self.len() >= max_events {
            self.dropped += 1;
            return false;
        }
        self.mixes.insert(
            key,
            PendingMix {
                winner: n.winner,
                other: n.other,
                total: n.total,
            },
        );
        self.total_emitted += 1;
        true
    }

    /// Admit a batch from one step respecting `max_events_per_tick` and `max_events`.
    pub(crate) fn push_step_batch(
        &mut self,
        bands: Vec<BandNotice>,
        mixes: Vec<MixNotice>,
        max_events: usize,
        max_per_tick: usize,
    ) {
        let mut admitted = 0usize;
        for n in bands {
            if admitted >= max_per_tick {
                self.dropped += 1;
                continue;
            }
            if self.push_band(n, max_events) {
                admitted += 1;
            }
        }
        for n in mixes {
            if admitted >= max_per_tick {
                self.dropped += 1;
                continue;
            }
            if self.push_mix(n, max_events) {
                admitted += 1;
            }
        }
    }

    pub(crate) fn drain(&mut self, limit: usize) -> Vec<QueuedEvent> {
        let mut out = Vec::with_capacity(limit.min(self.len()));
        while out.len() < limit {
            let next_band = self.bands.first_key_value().map(|(&k, _)| k);
            let next_mix = self.mixes.first_key_value().map(|(&k, _)| k);
            match (next_band, next_mix) {
                (None, None) => break,
                (Some(bk), None) => {
                    let ((z, y, x), v) = self.bands.pop_first().unwrap();
                    debug_assert_eq!((z, y, x), bk);
                    out.push(QueuedEvent::Band(BandNotice {
                        x,
                        y,
                        z,
                        old_kind: v.old_kind,
                        old_band: v.old_band,
                        new_kind: v.new_kind,
                        new_band: v.new_band,
                        amount: v.amount,
                    }));
                }
                (None, Some(mk)) => {
                    let ((z, y, x), v) = self.mixes.pop_first().unwrap();
                    debug_assert_eq!((z, y, x), mk);
                    out.push(QueuedEvent::Mix(MixNotice {
                        x,
                        y,
                        z,
                        winner: v.winner,
                        other: v.other,
                        total: v.total,
                    }));
                }
                (Some(bk), Some(mk)) => {
                    if bk <= mk {
                        let ((z, y, x), v) = self.bands.pop_first().unwrap();
                        out.push(QueuedEvent::Band(BandNotice {
                            x,
                            y,
                            z,
                            old_kind: v.old_kind,
                            old_band: v.old_band,
                            new_kind: v.new_kind,
                            new_band: v.new_band,
                            amount: v.amount,
                        }));
                    } else {
                        let ((z, y, x), v) = self.mixes.pop_first().unwrap();
                        out.push(QueuedEvent::Mix(MixNotice {
                            x,
                            y,
                            z,
                            winner: v.winner,
                            other: v.other,
                            total: v.total,
                        }));
                    }
                }
            }
        }
        out
    }

    pub(crate) fn clear_level(&mut self, z: u16) {
        self.bands.retain(|&(ez, _, _), _| ez != z);
        self.mixes.retain(|&(ez, _, _), _| ez != z);
    }

    pub(crate) fn clear_rect(&mut self, z: u16, x: u16, y: u16, w: u16, h: u16) {
        if w == 0 || h == 0 {
            return;
        }
        let x1 = x.saturating_add(w - 1);
        let y1 = y.saturating_add(h - 1);
        let outside = |&(ez, ey, ex): &(u16, u16, u16)| {
            !(ez == z && ex >= x && ex <= x1 && ey >= y && ey <= y1)
        };
        self.bands.retain(|k, _| outside(k));
        self.mixes.retain(|k, _| outside(k));
    }

    pub(crate) fn retain_in_bounds(&mut self, w: u16, h: u16, d: u16) {
        let inside = |&(z, y, x): &(u16, u16, u16)| z >= 1 && z <= d && x >= 1 && x <= w && y >= 1 && y <= h;
        self.bands.retain(|k, _| inside(k));
        self.mixes.retain(|k, _| inside(k));
    }
}

/// Precomputed class-id membership table for occupied-tile automatic watching.
#[derive(Default, Clone)]
pub(crate) struct WatchClasses {
    roots: Vec<u32>,
    matched: Vec<bool>,
    active: bool,
}

impl WatchClasses {
    pub(crate) fn set(&mut self, roots: Vec<u32>, parents: &[u32]) {
        self.roots = roots;
        self.active = !self.roots.is_empty();
        self.matched.clear();
        if !self.active {
            return;
        }
        let n = parents.len();
        self.matched.resize(n, false);
        for id in 0..n {
            let mut cur = id as u32;
            let mut hops = 0usize;
            while hops <= n {
                if self.roots.contains(&cur) {
                    self.matched[id] = true;
                    break;
                }
                let parent = parents.get(cur as usize).copied().unwrap_or(u32::MAX);
                if parent == u32::MAX || parent == cur || (parent as usize) >= n {
                    break;
                }
                cur = parent;
                hops += 1;
            }
        }
    }

    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    #[inline]
    pub(crate) fn matches(&self, class_id: u32) -> bool {
        self.matched.get(class_id as usize).copied().unwrap_or(false)
    }
}
