use super::{
    doc::{Action, Recipe},
    expr::Cell,
    input::Inputs,
    seam::{Env, Layers},
    stage::core::{Check, OnFail},
};
use crate::engine::{jobs::GenCx, random};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Instant;

#[derive(Debug)]
pub(crate) struct StageTime {
    pub attempt: u32,
    pub position: usize,
    pub kind: String,
    pub ms: f64,
    pub skipped: bool,
}
#[derive(Debug)]
pub(crate) struct CheckResult {
    pub attempt: u32,
    pub name: String,
    pub value: u32,
    pub ok: bool,
}
#[derive(Debug, Default)]
pub(crate) struct Report {
    pub attempt: u32,
    pub gen_ms: f64,
    pub stages: Vec<StageTime>,
    pub checks: Vec<CheckResult>,
    pub counters: BTreeMap<String, u32>,
    pub sites: BTreeMap<String, usize>,
}
impl Report {
    pub fn json(&self) -> Value {
        json!({"attempt":self.attempt,"gen_ms":self.gen_ms,
        "stages":self.stages.iter().map(|t|json!({"attempt":t.attempt,"position":t.position,"kind":t.kind,"ms":t.ms,"skipped":t.skipped})).collect::<Vec<_>>(),
        "checks":self.checks.iter().map(|c|json!({"attempt":c.attempt,"name":c.name,"value":c.value,"ok":c.ok})).collect::<Vec<_>>(),
        "counters":self.counters,"sites":self.sites})
    }
    fn counts(&mut self, r: &Recipe, l: &Layers) {
        self.counters = r
            .names
            .counters
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), l.counter(i)))
            .collect();
        self.sites = r
            .names
            .sites
            .iter()
            .enumerate()
            .map(|(i, n)| (n.clone(), l.sites(i).len()))
            .collect();
    }
}
#[derive(Debug)]
pub(crate) struct Output {
    pub layers: Layers,
    pub report: Report,
    pub hash: u64,
}
#[derive(Debug)]
pub(crate) struct Failure {
    pub message: String,
    pub report: Report,
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Failure {}
struct Stop {
    message: String,
    retry: bool,
}
impl From<String> for Stop {
    fn from(message: String) -> Self {
        Self {
            message,
            retry: false,
        }
    }
}
fn check(c: &Check, l: &Layers, e: &Env, cx: &dyn GenCx, r: &mut Report) -> Result<(), Stop> {
    let (value, ok) = c.evaluate(l, e, cx)?;
    r.checks.push(CheckResult {
        attempt: r.attempt,
        name: c.name.clone(),
        value,
        ok,
    });
    if ok || c.action == OnFail::Report {
        Ok(())
    } else {
        Err(Stop {
            message: format!("check '{}' failed (value {value})", c.name),
            retry: c.action == OnFail::Retry,
        })
    }
}
fn attempt(
    r: &Recipe,
    l: &mut Layers,
    base: &Env,
    inputs: &Inputs,
    cx: &dyn GenCx,
    report: &mut Report,
) -> Result<(), Stop> {
    let total = (r.stages.len() + r.checks.len()).max(1);
    for (i, step) in r.stages.iter().enumerate() {
        if cx.cancelled() {
            return Err("recipe generation cancelled".to_string().into());
        }
        let e = Env {
            stream: random::stream(base.seed, 1000 + i as u64),
            ..*base
        };
        let start = Instant::now();
        let skipped = step
            .when
            .as_ref()
            .is_some_and(|v| v.eval(&Cell::new(l, &e, 0, 1, 1)) == 0.);
        let result = if skipped {
            Ok(())
        } else {
            match &step.action {
                Action::Stage(s) => s.run(l, &e, cx).map_err(Stop::from),
                Action::Input(input) => input.bind(l, &r.names, inputs).map_err(Stop::from),
                Action::Check(c) => check(c, l, &e, cx, report),
            }
        };
        report.stages.push(StageTime {
            position: i + 1,
            attempt: report.attempt,
            kind: step.kind.clone(),
            ms: start.elapsed().as_secs_f64() * 1000.,
            skipped,
        });
        result.map_err(|s| Stop {
            message: format!("stage {} ({}): {}", i + 1, step.kind, s.message),
            ..s
        })?;
        cx.set_progress(((i + 1) * 99 / total) as u8);
    }
    for (i, c) in r.checks.iter().enumerate() {
        let pos = r.stages.len() + i;
        let e = Env {
            stream: random::stream(base.seed, 1000 + pos as u64),
            ..*base
        };
        check(c, l, &e, cx, report).map_err(|s| Stop {
            message: format!("end check {}: {}", i + 1, s.message),
            ..s
        })?;
        cx.set_progress(((pos + 1) * 99 / total) as u8);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn generate(
    r: &Recipe,
    w: u16,
    h: u16,
    band: u8,
    cx: &dyn GenCx,
) -> Result<Output, Failure> {
    generate_with_inputs(r, w, h, band, &Inputs::default(), cx)
}

pub(crate) fn generate_with_inputs(
    r: &Recipe,
    w: u16,
    h: u16,
    band: u8,
    inputs: &Inputs,
    cx: &dyn GenCx,
) -> Result<Output, Failure> {
    let start = Instant::now();
    let mut report = Report::default();
    if !(r.sizes.0..=r.sizes.1).contains(&w) || !(r.sizes.0..=r.sizes.1).contains(&h) || band > 2 {
        return Err(Failure {
            message: format!(
                "unsupported {w}x{h} band {band} (sides {}..{}, bands 0..2)",
                r.sizes.0, r.sizes.1
            ),
            report,
        });
    }
    if let Err(message) = inputs.check_keys(r) {
        return Err(Failure { message, report });
    }
    let bytes_per_cell = r.names.levels.len() * 2
        + r.names.field_count * 4
        + r.names.mask_count
        + r.names.tag_values.len();
    if bytes_per_cell
        .saturating_mul(usize::from(w) * usize::from(h))
        .saturating_add(inputs.bytes())
        > 512 << 20
    {
        return Err(Failure {
            message: "recipe layer allocation exceeds job memory limit".into(),
            report,
        });
    }
    let params = r
        .names
        .defaults
        .iter()
        .map(|p| p[band as usize])
        .collect::<Vec<_>>();
    for i in 0..=r.retries {
        report.attempt = i;
        let seed = if i == 0 {
            cx.seed()
        } else {
            random::stream(cx.seed(), u64::from(i))
        };
        let e = Env {
            names: &r.names,
            w,
            h,
            band,
            seed,
            stream: 0,
            params: &params,
        };
        if cx.cancelled() {
            return Err(Failure {
                message: "recipe generation cancelled".into(),
                report,
            });
        }
        let mut l = Layers::new(&r.names, w, h);
        if let Some(ctx) = &r.classic {
            l.set_classic_ctx(ctx.clone());
        }
        let result = attempt(r, &mut l, &e, inputs, cx, &mut report);
        report.counts(r, &l);
        match result {
            Ok(()) => {
                let hash = if l.classic().is_some() { 0 } else { l.hash() };
                report.gen_ms = start.elapsed().as_secs_f64() * 1000.;
                cx.set_progress(100);
                return Ok(Output {
                    layers: l,
                    hash,
                    report,
                });
            }
            Err(s) if s.retry && i < r.retries => continue,
            Err(s) => {
                report.gen_ms = start.elapsed().as_secs_f64() * 1000.;
                return Err(Failure {
                    message: format!("attempt {i}: {}", s.message),
                    report,
                });
            }
        }
    }
    unreachable!()
}
