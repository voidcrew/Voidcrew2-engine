use super::seam::*;
pub(crate) mod classic;
pub(crate) mod core;
mod noise;
pub(crate) mod populate;
mod rows;
pub(crate) mod solve;

pub(crate) fn decode(kind: &str, body: &Node, names: &Names) -> Result<Box<dyn Stage>, String> {
    decode_at(kind, body, names, 0)
}

pub(crate) fn decode_at(
    kind: &str,
    body: &Node,
    names: &Names,
    pos: usize,
) -> Result<Box<dyn Stage>, String> {
    if let Some(res) = classic::decode(kind, body, names, pos) {
        return res;
    }
    let decoders: &[Decode] = &[core::decode, solve::decode, populate::decode];
    decoders
        .iter()
        .find_map(|decode| decode(kind, body, names))
        .unwrap_or_else(|| Err(format!("stage: unknown stage kind '{kind}'")))
}
