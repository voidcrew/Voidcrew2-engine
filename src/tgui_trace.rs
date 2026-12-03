//! Optional post-dispatch observations for a game's pooled tgui browser windows.
use crate::runtime::{Val, Vm};
use std::sync::OnceLock;

fn pool_index(id: &str) -> Option<u32> {
    let suffix = id.strip_prefix("tgui-window-")?;
    let index = suffix.parse::<u32>().ok()?;
    (index > 0 && suffix.bytes().all(|b| b.is_ascii_digit())).then_some(index)
}

fn window_event(href: &str) -> Option<(u32, &'static str)> {
    let fields = href.trim_start_matches('?').split(['&', ';']);
    if !fields.clone().any(|f| f == "tgui=1") {
        return None;
    }
    let index = fields.clone().find_map(|f| pool_index(f.strip_prefix("window_id=")?))?;
    let kind = fields.filter_map(|f| f.strip_prefix("type=")).find_map(|ty| match ty {
        "ready" => Some("ready"),
        "visible" => Some("visible"),
        "ping" => Some("ping"),
        "close" => Some("close"),
        _ => None,
    })?;
    Some((index, kind))
}

pub(crate) fn after_topic(vm: &Vm<'_>, link: u64, client: Val, href: &str) {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var("RUSTYOND_TGUI_WINDOWS").as_deref() == Ok("1")) {
        return;
    }
    let Some((origin, event)) = window_event(href) else { return };
    let Some(pool) = vm.field_by_name(client, "tgui_windows").filter(|v| v.tag == 0x28) else { return };
    let controller = vm.world.global_vars.entries.iter().find_map(|&(id, slot, _)| {
        (vm.strings.get(id as usize)?.as_str() == "SStgui")
            .then(|| vm.world.globals.borrow()[slot])
    });
    let registered = controller.and_then(|ss| vm.field_by_name(ss, "all_uis")).filter(|v| v.tag == 0x28);
    let lists = vm.lists();
    for key in lists.items(pool.data) {
        if key.tag != 0x06 { continue; }
        let Some(slot) = pool_index(&vm.string_of(key.data)) else { continue };
        let Some(window) = lists.get(pool.data, key) else { continue };
        let ui = vm.field_by_name(window, "locked_by").unwrap_or_else(Val::null);
        let open = registered.map(|all| lists.contains(all.data, ui));
        let status = vm.field_by_name(window, "status").filter(|v| v.tag == 0x2a).map(|v| v.as_f32());
        let locked = vm.field_by_name(window, "locked").is_some_and(|v| v.truthy());
        let initialized = vm.field_by_name(ui, "initialized").is_some_and(|v| v.truthy());
        eprintln!("[tgui] link={link} from={origin} event={event} slot={slot} status={status:?} locked={locked} registered={open:?} initialized={initialized}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_trace_reports_only_numeric_windows_and_known_events() {
        assert_eq!(window_event("?type=ping&tgui=1;window_id=tgui-window-2"), Some((2, "ping")));
        assert_eq!(window_event("?tgui=1&type=ready&window_id=tgui-window-private"), None);
        assert_eq!(window_event("?tgui=1&type=private&window_id=tgui-window-3"), None);
        assert_eq!(window_event("?type=ready&window_id=tgui-window-1"), None);
    }
}
