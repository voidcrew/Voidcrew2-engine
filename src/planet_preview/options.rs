use std::path::PathBuf;

pub(super) const HELP: &str = "\
Draw a Voidcrew planet from an exported generator catalog and the game's DMI sprites.

  byond-dmb planet-preview PLANET [options]

  --game DIR         Game checkout containing tgstation.dme and icons (default: current checkout)
  --settings FILE    Generator catalog (default: GAME/tools/planet_preview/settings.json)
  --seed N           First seed, 1..16777215 (default: 1)
  --size N           Square footprint, 123..510 tiles (default: exported size)
  --scale N          Pixels per tile, 1..32 (default: 8)
  --band NAME        green, yellow or red (default: green)
  --out DIR          Output directory (default: planet-preview)
  --seeds N          Contact sheet per depth for N consecutive seeds, up to 64
  --compare FILE     Side-by-side sheets using a second settings catalog, same seed
  --truth FILE       Compare the generated grid to a planet_preview world capture
  --list             List planets available in this catalog
  --help             Show this help

Run from the game checkout, or supply --game. North is up. Each PNG has a JSON sidecar.
Single renders preserve tile scale. Seed and comparison sheets fit each panel to 512 px.

Examples:
  byond-dmb planet-preview lava --seed 42101 --band yellow
  byond-dmb planet-preview ice --seed 100 --seeds 6 --out ice-seeds
  byond-dmb planet-preview lava --seed 42 --compare data/planet-settings.json --out lava-change";

pub(super) struct Options {
    pub planet: Option<String>,
    pub game: Option<PathBuf>,
    pub settings: Option<PathBuf>,
    pub out: PathBuf,
    pub seed: u64,
    pub size: Option<u16>,
    pub scale: usize,
    pub band: u8,
    pub seeds: Option<usize>,
    pub compare: Option<PathBuf>,
    pub truth: Option<PathBuf>,
    pub list: bool,
}

impl Options {
    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut o = Options {
            planet: None,
            game: None,
            settings: None,
            out: "planet-preview".into(),
            seed: 1,
            size: None,
            scale: 8,
            band: 0,
            seeds: None,
            compare: None,
            truth: None,
            list: false,
        };
        while let Some(key) = args.next() {
            let mut value = || {
                args.next()
                    .filter(|v| !v.starts_with("--"))
                    .ok_or_else(|| format!("{key} needs a value"))
            };
            match key.as_str() {
                "--game" => o.game = Some(value()?.into()),
                "--settings" => o.settings = Some(value()?.into()),
                "--out" => o.out = value()?.into(),
                "--seed" => o.seed = bounded(&value()?, &key, 1, 0xffffff)?,
                "--size" => o.size = Some(bounded(&value()?, &key, 123, 510)? as u16),
                "--scale" => o.scale = bounded(&value()?, &key, 1, 32)? as usize,
                "--seeds" => o.seeds = Some(bounded(&value()?, &key, 1, 64)? as usize),
                "--band" => {
                    o.band = match value()?.as_str() {
                        "green" => 0,
                        "yellow" => 1,
                        "red" => 2,
                        v => return Err(format!("unknown band {v}; choose green, yellow or red")),
                    };
                }
                "--compare" => o.compare = Some(value()?.into()),
                "--truth" => o.truth = Some(value()?.into()),
                "--list" => o.list = true,
                _ if !key.starts_with('-')
                    && o.planet.is_none()
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') =>
                {
                    o.planet = Some(key)
                }
                _ => {
                    return Err(format!(
                        "unexpected argument {key:?}; see planet-preview --help"
                    ));
                }
            }
        }
        if !o.list && o.planet.is_none() {
            return Err("choose a planet; use --list to see the catalog".into());
        }
        if usize::from(o.seeds.is_some())
            + usize::from(o.compare.is_some())
            + usize::from(o.truth.is_some())
            > 1
        {
            return Err("choose one of --seeds, --compare and --truth".into());
        }
        if o.seed + o.seeds.unwrap_or(1) as u64 - 1 > 0xffffff {
            return Err("the last contact sheet seed exceeds 16777215".into());
        }
        Ok(o)
    }
    pub fn band_name(&self) -> &'static str {
        ["green", "yellow", "red"][self.band as usize]
    }
}

fn bounded(value: &str, name: &str, min: u64, max: u64) -> Result<u64, String> {
    value
        .parse()
        .ok()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| format!("{name} must be an integer between {min} and {max}"))
}
