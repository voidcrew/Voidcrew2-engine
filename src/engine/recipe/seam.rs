pub(crate) use super::{
    doc::{Names, Node},
    layers::Layers,
};
use crate::engine::jobs::GenCx;

pub(crate) type Kind = u16;
pub(crate) type Level = u8;
pub(crate) type LayerId = usize;
pub(crate) type ListId = usize;
pub(crate) type CounterId = usize;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Site {
    pub level: Level,
    pub x: u16,
    pub y: u16,
    pub attrs: [f32; 4],
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Placed {
    pub level: Level,
    pub x: u16,
    pub y: u16,
    pub name: u32,
    pub vars: Vec<(u32, Value)>,
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Num(f32),
    Text(String),
    Light {
        range: f32,
        power: f32,
        color: String,
    },
}

pub(crate) struct Env<'a> {
    pub names: &'a Names,
    pub w: u16,
    pub h: u16,
    pub band: u8,
    pub seed: u64,
    pub stream: u64,
    pub params: &'a [f32],
}

pub(crate) trait Stage: Send + Sync {
    fn run(&self, layers: &mut Layers, env: &Env<'_>, cx: &dyn GenCx) -> Result<(), String>;
}
pub(crate) type Decode =
    fn(kind: &str, body: &Node, names: &Names) -> Option<Result<Box<dyn Stage>, String>>;
