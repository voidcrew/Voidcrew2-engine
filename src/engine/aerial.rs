//! Build a single-frame landing-view resource from the game's frozen scanlines.
//! Only the completed cache entry is published on the world thread.
use super::bridge::{self, BridgeCx, BridgeEntry, BridgeOut, BridgeResult};
use super::jobs::{self, JobSpec};
use crate::runtime::{IconStore, Val};

pub(super) fn entries() -> &'static [BridgeEntry] {
    &[
        BridgeEntry {
            name: "rd_aerial_submit",
            system: "aerial_image",
            min_args: 3,
            max_args: 3,
            call: submit,
        },
        BridgeEntry {
            name: "rd_aerial_resource",
            system: "aerial_image",
            min_args: 1,
            max_args: 1,
            call: resource,
        },
    ]
}

struct EncodedFrame {
    bytes: Vec<u8>,
    reference: Vec<u8>,
}

fn submit(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let width = bridge::arg_int(cx, args, 0)?;
    let height = bridge::arg_int(cx, args, 1)?;
    if !(1..=2048).contains(&width) || !(1..=2048).contains(&height) {
        return Err("expected dimensions in 1..=2048".into());
    }
    let (width, height) = (width as usize, height as usize);
    let list = args[2];
    if list.tag != 0x28 || cx.frame.lists().len(list.data) != height {
        return Err("expected one string per image row".into());
    }
    let mut rows = Vec::with_capacity(height);
    for row in bridge::list_items(cx, list)? {
        if row.tag != 0x06 {
            return Err("expected a text scanline".into());
        }
        let text = cx.vm.string_of(row.data);
        if !(width * 7..=width * 9).contains(&text.len()) {
            return Err("invalid scanline length".into());
        }
        rows.push(text);
    }
    let spec = JobSpec {
        system: "aerial_image",
        seed: 0,
        deadline_tick: None,
        latency_ticks: None,
        bytes_hint: width * height * 32,
        run: Box::new(move |worker| {
            let mut pixels = Vec::with_capacity(width * height);
            for row in rows {
                if worker.cancelled() {
                    return Err("image job cancelled".into());
                }
                decode_row(&row, width, &mut pixels)?;
            }
            let (bytes, reference) = IconStore::encode_frame(width, height, pixels);
            Ok(Box::new(EncodedFrame { bytes, reference }))
        }),
    };
    let handle = cx.vm.engine.jobs.submit(cx.vm.now.get(), spec);
    Ok(BridgeOut::Value(
        handle.map_or_else(Val::null, |h| Val::num(h.0 as f32)),
    ))
}

fn decode_row(text: &str, width: usize, pixels: &mut Vec<[u8; 4]>) -> Result<(), String> {
    let before = pixels.len();
    for color in text
        .strip_prefix('#')
        .ok_or("missing pixel prefix")?
        .split('#')
    {
        if !matches!(color.len(), 6 | 8) || !color.is_ascii() || pixels.len() - before == width {
            return Err("invalid pixel or row width".into());
        }
        let mut pixel = [255; 4];
        for (i, byte) in pixel.iter_mut().take(color.len() / 2).enumerate() {
            let digits = &color[2 * i..2 * i + 2];
            if !digits.as_bytes().iter().all(u8::is_ascii_hexdigit) {
                return Err("invalid pixel channel".into());
            }
            *byte = u8::from_str_radix(digits, 16).map_err(|e| e.to_string())?;
        }
        pixels.push(pixel);
    }
    if pixels.len() - before != width {
        return Err("incomplete scanline".into());
    }
    Ok(())
}

fn resource(cx: &BridgeCx, args: &[Val]) -> BridgeResult {
    let id = jobs::handle(cx, args)?;
    let done = cx.vm.engine.jobs.take_output::<EncodedFrame>(id)?;
    Ok(BridgeOut::Value(
        cx.vm
            .icon_store
            .appearance_resource(done.bytes, done.reference),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanlines_preserve_image_order_and_optional_alpha() {
        let mut pixels = Vec::new();
        decode_row("#FF0000#00ff0080", 2, &mut pixels).unwrap();
        decode_row("#0000ff00#ffffff", 2, &mut pixels).unwrap();
        assert_eq!(
            pixels,
            [[255, 0, 0, 255], [0, 255, 0, 128], [0, 0, 255, 0], [255; 4]]
        );
        for invalid in ["ffffff", "#00", "#00xx00", "#+f0000", "#ffffff#ffffff"] {
            assert!(decode_row(invalid, 1, &mut Vec::new()).is_err());
        }
    }
}
