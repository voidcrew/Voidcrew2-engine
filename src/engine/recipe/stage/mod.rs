use super::seam::*;
pub(crate) mod classic;
pub(crate) mod core;
mod noise;
pub(crate) mod populate;
mod rows;
pub(crate) mod solve;

pub(crate) fn decode(kind: &str, body: &Node, names: &Names) -> Result<Box<dyn Stage>, String> {
    let decoders: &[Decode] = &[classic::decode, core::decode, solve::decode, populate::decode];
    decoders
        .iter()
        .find_map(|decode| decode(kind, body, names))
        .unwrap_or_else(|| Err(format!("stage: unknown stage kind '{kind}'")))
}
