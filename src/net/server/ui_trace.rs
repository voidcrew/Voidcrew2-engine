//! Browser delivery diagnostics. Names come from an operator-supplied public
//! dictionary (one name per line). A private or unexpected name is redacted.
use super::*;
use std::sync::OnceLock;

fn public_name(name: &[u8]) -> &str {
    static NAMES: OnceLock<HashSet<String>> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        std::env::var_os("RUSTYOND_UI_PUBLIC_NAMES")
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default()
            .lines()
            .filter(|s| !s.is_empty() && s.len() <= 180 && s.bytes().all(|b|
                b.is_ascii_alphanumeric() || b"._-/".contains(&b)))
            .map(str::to_owned)
            .collect()
    });
    std::str::from_utf8(name).ok().and_then(|s| names.get(s)).map_or("other", String::as_str)
}

fn browser_message(typ: u16, body: &[u8]) -> Option<(&[u8], usize, Option<u32>)> {
    if typ == S2C_BROWSE_RSC {
        let ordinal = u32::from_le_bytes(body.get(..4)?.try_into().ok()?);
        let name = body[4..].split(|&b| b == 0).next()?;
        return Some((name, name.len(), Some(ordinal)));
    }
    let mut fields = body.split(|&b| b == 0);
    let value = fields.next()?;
    let control = fields.next()?;
    match typ {
        S2C_OUTPUT => Some((control.split(|&b| b == b':').next()?, value.len(), None)),
        S2C_BROWSE => {
            let mut options = control.split(|&b| b == b';' || b == b'&');
            let name = options.clone().find_map(|s| s.strip_prefix(b"window="))
                .or_else(|| options.find_map(|s| s.strip_prefix(b"file="))).unwrap_or_default();
            Some((name, value.len(), None))
        }
        _ => None,
    }
}

impl MapLink {
    pub(super) fn browser_event(&self, stage: &str, typ: u16, body: &[u8]) {
        if !ui_events() || !matches!(typ, S2C_BROWSE | S2C_BROWSE_RSC | S2C_OUTPUT) { return; }
        if let Some((name, size, ordinal)) = browser_message(typ, body) {
            eprintln!("[ui-browser] link={} stage={stage} kind={typ} name={} size={size} ordinal={} end={}",
                self.conn_id, public_name(name), ordinal.map_or(-1, i64::from), self.queued_write_end());
        }
    }
}

pub(super) fn resource(link: u64, group: u32, ordinal: u32, file: &ResourceFile) {
    eprintln!("[ui-resource] link={link} group={group} ordinal={ordinal} name={} size={}",
        public_name(file.name.as_bytes()), file.data.len());
}

/// Classify only public application markers. Never print the href or its values.
pub fn topic_result(link: u64, href: &str, returned: bool) {
    if !ui_events() { return; }
    let fields = href.trim_start_matches('?').split([';', '&']);
    let has = |field: &str| fields.clone().any(|s| s == field);
    let event = if has("tgui=1") && has("window_id=browseroutput") && has("type=ready") {
        "chat_ready"
    } else if has("tgui=1") && has("window_id=lobby_browser") {
        if has("type=visible") { "lobby_visible" } else if has("type=ready") { "lobby_ready" } else { "lobby_topic" }
    } else { "other" };
    eprintln!("[ui-topic] link={link} event={event} bytes={} returned={returned}", href.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_metadata_extracts_only_the_control_or_resource_name() {
        let page = browse("private page", "file=chat.html;window=chat&title=private", false);
        assert_eq!(browser_message(S2C_BROWSE, &page), Some((&b"chat"[..], 12, None)));
        let frame = output("private", "chat:update");
        assert_eq!(browser_message(S2C_OUTPUT, &frame), Some((&b"chat"[..], 8, None)));
        let frame = browse_rsc(&[(42, "one.css")]);
        assert_eq!(browser_message(S2C_BROWSE_RSC, &frame), Some((&b"one.css"[..], 7, Some(42))));
    }
}
