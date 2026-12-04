//! Stable codes for engine errors the game acts on.
//!
//! The game used to decide what to do by matching the wording of these messages. A message
//! now starts with its code in square brackets (`[RD_E_RECT_MOVABLE] rectangle contains a
//! movable`), the human text stays after it, and both the game and the engine test the code
//! with [`code_of`]. Reword the text freely; never rename or remove a code without changing
//! the game (`voidcrew/_DEFINES/rustdream.dm`, `RD_ERR_*`) in the same release.

/// A checked rectangle release or install found a movable inside the rectangle.
/// The game retries the admission once the movable has left.
pub(crate) const RECT_MOVABLE: &str = "RD_E_RECT_MOVABLE";
/// Ruin reservations cut an open pocket off from every level link. The layout, not the
/// planet, is at fault: the game and the preview retry with the next seed.
pub(crate) const RUINS_ISOLATE: &str = "RD_E_RUINS_ISOLATE";

/// Every code the game tests. The unit test below pins these values.
#[cfg(test)]
pub(crate) const ALL: &[&str] = &[RECT_MOVABLE, RUINS_ISOLATE];

/// `[CODE] text`, the form every coded message takes.
pub(crate) fn tagged(code: &str, text: impl std::fmt::Display) -> String {
    format!("[{code}] {text}")
}

/// The first `[RD_E_...]` code in a message, wherever a caller prefixed it
/// (`rustdream: rd_fn: [RD_E_...] ...`, `stage 2: [RD_E_...] ...`).
pub(crate) fn code_of(message: &str) -> Option<&str> {
    let start = message.find("[RD_E_")? + 1;
    let len = message[start..].find(']')?;
    let code = &message[start..start + len];
    code.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_').then_some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The game tests these exact strings. Removing or renaming one breaks the game's retry
    /// and recovery branches without any compile error on either side, so this test fails.
    #[test]
    fn game_codes_are_stable() {
        assert_eq!(RECT_MOVABLE, "RD_E_RECT_MOVABLE");
        assert_eq!(RUINS_ISOLATE, "RD_E_RUINS_ISOLATE");
        assert_eq!(ALL, &["RD_E_RECT_MOVABLE", "RD_E_RUINS_ISOLATE"]);
    }

    /// Each code is still produced where the game expects it.
    #[test]
    fn producers_still_emit_codes() {
        let producers = [
            (RECT_MOVABLE, "RECT_MOVABLE", include_str!("level.rs")),
            (RUINS_ISOLATE, "RUINS_ISOLATE", include_str!("planet/levels.rs")),
            (RUINS_ISOLATE, "RUINS_ISOLATE", include_str!("planet/ruins/topology.rs")),
        ];
        for (code, name, source) in producers {
            assert!(
                source.contains(&format!("error_codes::{name}")),
                "{code} is no longer produced by its source file"
            );
        }
    }

    #[test]
    fn codes_are_found_behind_prefixes() {
        let text = tagged(RECT_MOVABLE, "rectangle contains a movable");
        assert_eq!(text, "[RD_E_RECT_MOVABLE] rectangle contains a movable");
        assert_eq!(code_of(&text), Some(RECT_MOVABLE));
        assert_eq!(code_of(&format!("rustdream: rd_level_release: {text}")), Some(RECT_MOVABLE));
        let worker = tagged(RUINS_ISOLATE, "reserved ruins isolate open space from level links: seed=4");
        assert_eq!(code_of(&format!("stage 2: {worker}")), Some(RUINS_ISOLATE));
        assert_eq!(code_of("reserved ruins isolate open space from level links"), None);
        assert_eq!(code_of("[RD_E_ broken"), None);
        assert_eq!(code_of("[RD_E_lower]"), None);
    }
}
