//! Opt-in capture of complete queued frames, independent of socket write size.
//! Each connection owns its writers. A checkpoint is an offset in its stream.
use super::*;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::BufWriter;
use std::path::{Path, PathBuf};

pub(super) struct Capture {
    bytes: BufWriter<File>,
    index: BufWriter<File>,
    offset: u64,
}

impl Capture {
    pub(super) fn directory() -> io::Result<Option<PathBuf>> {
        let Some(dir) = std::env::var_os("RUSTYOND_MAP_CAPTURE") else {
            return Ok(None);
        };
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir)?;
        Ok(Some(dir))
    }

    pub(super) fn open(dir: &Path, id: u64) -> io::Result<Self> {
        let open = |ext| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(format!("link-{id}.{ext}")))
                .map(BufWriter::new)
        };
        Ok(Self {
            bytes: open("s2c")?,
            index: open("jsonl")?,
            offset: 0,
        })
    }

    fn frame(&mut self, frame: &[u8]) -> io::Result<()> {
        self.bytes.write_all(frame)?;
        self.offset += frame.len() as u64;
        Ok(())
    }

    fn record(&mut self, label: &str, value: serde_json::Value) -> io::Result<()> {
        serde_json::to_writer(
            &mut self.index,
            &json!({"event":label,"offset":self.offset,"data":value}),
        )?;
        self.index.write_all(b"\n")?;
        self.bytes.flush()?;
        self.index.flush()
    }
}

impl MapLink {
    pub(super) fn queue_frame(&mut self, frame: &[u8]) {
        self.out.extend_from_slice(frame);
        if let Some(capture) = &mut self.capture
            && let Err(error) = capture.frame(frame)
        {
            eprintln!("[map-capture] link {} stopped: {error}", self.conn_id);
            self.capture = None;
        }
    }

    pub(super) fn record(&mut self, label: &str, value: serde_json::Value) {
        if let Some(capture) = &mut self.capture
            && let Err(error) = capture.record(label, value)
        {
            eprintln!("[map-capture] link {} stopped: {error}", self.conn_id);
            self.capture = None;
        }
    }

    pub(super) fn cache_state(&self) -> String {
        let c = self;
        format!(
            "{:?}",
            (
                (
                    &c.view,
                    &c.view_sent,
                    c.cache,
                    c.cache_centre,
                    c.vision_sent,
                    c.view_origin_sent
                ),
                (
                    c.player_x,
                    c.player_y,
                    c.player_z,
                    c.player_dir,
                    c.self_mob,
                    c.self_rec,
                    c.self_record_sent,
                    c.self_bare_pending,
                    c.perspective_sent,
                    c.vm_bound
                ),
                (
                    c.held.iter().collect::<BTreeMap<_, _>>(),
                    c.held_by_object.iter().collect::<BTreeMap<_, _>>(),
                    c.image_children.iter().collect::<BTreeMap<_, _>>(),
                    c.vis_sent.iter().collect::<BTreeMap<_, _>>()
                ),
                (
                    c.vis_required.iter().collect::<BTreeSet<_>>(),
                    c.vis_touched.iter().collect::<BTreeSet<_>>(),
                    c.areas_bound.iter().collect::<BTreeSet<_>>(),
                    c.sent_appids.iter().collect::<BTreeSet<_>>()
                ),
                (
                    &c.anim_pending,
                    c.vis_full,
                    c.vis_cache_seen,
                    &c.hud,
                    c.hud_sent,
                    c.hud_fingerprint
                ),
                (
                    c.identity_mob,
                    c.identity_appid,
                    &c.identity_body,
                    c.sent_refresh,
                    c.res_sent,
                    c.res_listed
                ),
                (
                    c.skin_sent,
                    &c.pending_ui,
                    c.pending_ui_bytes,
                    c.pending_ui_dropped
                ),
            )
        )
    }
}

impl Server {
    pub(super) fn scene_event(&mut self, label: &'static str, value: serde_json::Value) {
        for c in &mut self.clients {
            let value = value.clone();
            c.publish(move |link| link.record(label, value));
        }
    }

    /// A marker within the same action list as the frames on either side.
    pub(crate) fn map_checkpoint(&mut self, label: &'static str, vm: &Vm<'_>) {
        if self.capture_dir.is_none() {
            return;
        }
        let (tick, time) = (vm.now.get(), vm.world.time.get());
        for c in &mut self.clients {
            c.publish(move |link| {
                let cache = link.cache_state();
                link.record(label, json!({"tick":tick,"time":time,"cache":cache}));
            });
        }
    }
}
