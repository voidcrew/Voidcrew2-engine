//! The game's lighting var names the interpreter knows. Every site that reads,
//! writes or watches one of these by name uses this table, and the boot report
//! (`engine::report`, row `lighting.var_names`) checks each against the loaded DMB.
//! A /tg/ lighting refactor that renames one now shows up at boot instead of as
//! turfs that silently stay dark.

/// A write to one of these on an atom changes what the lighting renderer sees.
pub(crate) const LIGHT_INPUTS: [&str; 6] =
    ["opacity", "directional_opacity", "luminosity", "invisibility", "flags_1", "dir"];

/// A DM read of one of these on a turf can observe its lighting holder, so a
/// planned (lazy) holder is created first.
pub(crate) const HOLDER_READS: [&str; 4] = ["lighting_object", "underlays", "appearance", "vars"];

/// The turf's lighting holder.
pub(crate) const HOLDER: &str = "lighting_object";
/// The holder's turf.
pub(crate) const HOLDER_TURF: &str = "affected_turf";
/// The holder's underlay appearance.
pub(crate) const HOLDER_MASK: &str = "current_underlay";

/// Names the native holder lifecycle requires to be one unique string each.
pub(crate) const HOLDER_SCHEMA_STRINGS: [&str; 5] =
    [HOLDER, HOLDER_TURF, HOLDER_MASK, "underlays", "luminosity"];

/// Where the game declares each name. Built-ins (`opacity`, `luminosity`,
/// `invisibility`, `dir`, `underlays`, `appearance`) are checked on /turf, whose
/// built-in var list the engine keeps; /atom itself has no object kind.
pub(crate) const DECLARED: [(&str, &str); 11] = [
    ("/turf", "opacity"),
    ("/turf", "luminosity"),
    ("/turf", "invisibility"),
    ("/turf", "dir"),
    ("/turf", "underlays"),
    ("/turf", "appearance"),
    ("/atom", "flags_1"),
    ("/turf", "directional_opacity"),
    ("/turf", HOLDER),
    ("/datum/lighting_object", HOLDER_TURF),
    ("/datum/lighting_object", HOLDER_MASK),
];

pub(crate) fn is_light_input(name: &str) -> bool {
    LIGHT_INPUTS.contains(&name)
}

pub(crate) fn is_holder_read(name: &str) -> bool {
    HOLDER_READS.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_name_the_interpreter_watches_is_declared_for_the_boot_check() {
        let declared: Vec<&str> = DECLARED.iter().map(|(_, n)| *n).collect();
        for name in LIGHT_INPUTS.iter().chain(&HOLDER_READS).chain(&HOLDER_SCHEMA_STRINGS) {
            // `vars` is the one universal built-in; every datum has it.
            assert!(*name == "vars" || declared.contains(name), "{name} is not in DECLARED");
        }
    }
}
