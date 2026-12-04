use super::seam::*;

#[derive(Clone, Debug)]
pub(crate) struct Layers {
    w: u16,
    h: u16,
    kinds: Vec<Vec<Kind>>,
    fields: Vec<Vec<f32>>,
    masks: Vec<Vec<u8>>,
    tags: Vec<Vec<u8>>,
    sites: Vec<Vec<Site>>,
    counters: Vec<u32>,
    objects: Vec<Placed>,
    connectors: Vec<Placed>,
    mobs: Vec<Placed>,
    pads: Vec<(u32, Site)>,
    classic_ctx: Option<std::sync::Arc<super::stage::classic::ClassicContext>>,
    classic: Option<super::stage::classic::ClassicState>,
}

impl Layers {
    pub fn new(names: &Names, w: u16, h: u16) -> Self {
        let n = usize::from(w) * usize::from(h);
        Self {
            w,
            h,
            kinds: vec![vec![0; n]; names.levels.len()],
            fields: vec![vec![0.; n]; names.field_count],
            masks: vec![vec![0; n]; names.mask_count],
            tags: vec![vec![0; n]; names.tag_values.len()],
            sites: vec![vec![]; names.sites.len()],
            counters: vec![0; names.counters.len()],
            objects: vec![],
            connectors: vec![],
            mobs: vec![],
            pads: vec![],
            classic_ctx: None,
            classic: None,
        }
    }
    pub fn set_classic_ctx(&mut self, ctx: std::sync::Arc<super::stage::classic::ClassicContext>) {
        self.classic_ctx = Some(ctx);
    }
    pub fn classic_ctx(
        &self,
    ) -> Result<std::sync::Arc<super::stage::classic::ClassicContext>, String> {
        self.classic_ctx
            .clone()
            .ok_or_else(|| "classic stage requires classic recipe context".into())
    }
    pub fn classic(&self) -> Option<&super::stage::classic::ClassicState> {
        self.classic.as_ref()
    }
    pub fn take_classic(&mut self) -> Option<super::stage::classic::ClassicState> {
        self.classic.take()
    }
    pub fn classic_mut(&mut self) -> &mut super::stage::classic::ClassicState {
        let levels = self.kinds.len();
        self.classic
            .get_or_insert_with(|| super::stage::classic::ClassicState::new(levels))
    }
    pub fn size(&self) -> (u16, u16) {
        (self.w, self.h)
    }
    pub fn levels(&self) -> usize {
        self.kinds.len()
    }
    pub fn kinds(&self, level: Level) -> &[Kind] {
        &self.kinds[level as usize]
    }
    pub fn kinds_mut(&mut self, level: Level) -> &mut [Kind] {
        &mut self.kinds[level as usize]
    }
    pub fn snapshot_kinds(&self, level: Level) -> Vec<Kind> {
        self.kinds(level).to_vec()
    }
    pub fn field(&self, id: LayerId) -> &[f32] {
        &self.fields[id]
    }
    pub fn field_mut(&mut self, id: LayerId) -> &mut [f32] {
        &mut self.fields[id]
    }
    pub fn mask(&self, id: LayerId) -> &[u8] {
        &self.masks[id]
    }
    pub fn mask_mut(&mut self, id: LayerId) -> &mut [u8] {
        &mut self.masks[id]
    }
    pub fn tag(&self, id: LayerId) -> &[u8] {
        &self.tags[id]
    }
    pub fn tag_mut(&mut self, id: LayerId) -> &mut [u8] {
        &mut self.tags[id]
    }
    pub fn sites(&self, id: ListId) -> &[Site] {
        &self.sites[id]
    }
    pub fn sites_mut(&mut self, id: ListId) -> &mut Vec<Site> {
        &mut self.sites[id]
    }
    pub fn counter(&self, id: CounterId) -> u32 {
        self.counters[id]
    }
    pub fn bump(&mut self, id: CounterId, by: u32) {
        self.counters[id] = self.counters[id].saturating_add(by);
    }
    pub fn objects(&self) -> &[Placed] {
        &self.objects
    }
    pub fn objects_mut(&mut self) -> &mut Vec<Placed> {
        &mut self.objects
    }
    pub fn connectors(&self) -> &[Placed] {
        &self.connectors
    }
    pub fn connectors_mut(&mut self) -> &mut Vec<Placed> {
        &mut self.connectors
    }
    pub fn mobs(&self) -> &[Placed] {
        &self.mobs
    }
    pub fn mobs_mut(&mut self) -> &mut Vec<Placed> {
        &mut self.mobs
    }
    pub fn pads(&self) -> &[(u32, Site)] {
        &self.pads
    }
    pub fn pads_mut(&mut self) -> &mut Vec<(u32, Site)> {
        &mut self.pads
    }

    /// FNV-1a over framed, little-endian records in declaration/row order.
    pub fn hash(&self) -> u64 {
        struct Digest(u64);
        impl Digest {
            fn bytes(&mut self, bytes: &[u8]) {
                for &b in bytes {
                    self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x100000001b3);
                }
            }
            fn len(&mut self, n: usize) {
                self.bytes(&(n as u64).to_le_bytes())
            }
            fn text(&mut self, s: &str) {
                self.len(s.len());
                self.bytes(s.as_bytes());
            }
            fn pos(&mut self, level: Level, x: u16, y: u16) {
                self.bytes(&[level]);
                self.bytes(&x.to_le_bytes());
                self.bytes(&y.to_le_bytes());
            }
            fn site(&mut self, site: &Site) {
                self.pos(site.level, site.x, site.y);
                for a in site.attrs {
                    self.bytes(&a.to_le_bytes());
                }
            }
        }
        let mut d = Digest(0xcbf29ce484222325);
        d.bytes(&self.w.to_le_bytes());
        d.bytes(&self.h.to_le_bytes());
        d.len(self.kinds.len());
        for grid in &self.kinds {
            for k in grid {
                d.bytes(&k.to_le_bytes());
            }
        }
        d.len(self.fields.len());
        for grid in &self.fields {
            for v in grid {
                d.bytes(&v.to_le_bytes());
            }
        }
        for group in [&self.masks, &self.tags] {
            d.len(group.len());
            for grid in group {
                d.bytes(grid);
            }
        }
        d.len(self.sites.len());
        for list in &self.sites {
            d.len(list.len());
            for site in list {
                d.site(site);
            }
        }
        d.len(self.counters.len());
        for c in &self.counters {
            d.bytes(&c.to_le_bytes());
        }
        for plan in [&self.objects, &self.connectors, &self.mobs] {
            d.len(plan.len());
            for p in plan {
                d.pos(p.level, p.x, p.y);
                d.bytes(&p.name.to_le_bytes());
                d.len(p.vars.len());
                for (key, v) in &p.vars {
                    d.bytes(&key.to_le_bytes());
                    match v {
                        Value::Num(n) => {
                            d.bytes(&[0]);
                            d.bytes(&n.to_le_bytes());
                        }
                        Value::Text(s) => {
                            d.bytes(&[1]);
                            d.text(s);
                        }
                        Value::Light {
                            range,
                            power,
                            color,
                        } => {
                            d.bytes(&[2]);
                            d.bytes(&range.to_le_bytes());
                            d.bytes(&power.to_le_bytes());
                            d.text(color);
                        }
                    }
                }
            }
        }
        d.len(self.pads.len());
        for (name, site) in &self.pads {
            d.bytes(&name.to_le_bytes());
            d.site(site);
        }
        d.0
    }
}
