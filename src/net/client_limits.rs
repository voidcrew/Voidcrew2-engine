//! Per-client memory and CPU limits for admitted network links (WP-111).
//!
//! Every limit has a named constant default, lives on [`ClientLimits`] inside
//! [`super::server::ServerConfig`], and can be overridden from the command line.
//! Limit hits are counted per link and logged at most once per link per minute
//! ([`LIMIT_LOG_INTERVAL`]).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::messages::*;

/// Maximum bytes waiting for one link across its send queue (`out`), pre-skin
/// UI buffer (`pending_ui`), and unpulled pushed files (`send_file`).
pub const DEFAULT_MAX_OUT_QUEUE_BYTES: usize = 8 * 1024 * 1024;
/// Unpulled resource or pushed-file transfers older than this are dropped.
pub const DEFAULT_TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum simultaneous open transfers per link.
pub const DEFAULT_MAX_ACTIVE_TRANSFERS: usize = 64;
/// Maximum IDs processed from one area-query, atom-poll, verb-request or
/// appearance-request frame.
pub const DEFAULT_MAX_IDS_PER_MESSAGE: usize = 4096;
/// Sustained appearance resend rate per link (`0x000c` / `0x0023`).
pub const DEFAULT_APPEARANCE_RESENDS_PER_SEC: u32 = 512;
/// Burst allowance for appearance resends per link (`0x000c` / `0x0023`).
pub const DEFAULT_APPEARANCE_RESEND_BURST: u32 = 1024;
/// Default maximum plaintext body size for an admitted c2s frame.
pub const DEFAULT_MAX_C2S_FRAME_BYTES: usize = 64 * 1024;
/// Upper ceiling for `C2S_RESDECLARE` (`0x003c`) when a world manifest has
/// more than 16,384 resources (up to 131,072 ordinals at 4 bytes each).
pub const DEFAULT_MAX_RESDECLARE_FRAME_BYTES: usize = 512 * 1024;
/// Maximum byte length of a `C2S_TOPIC` (`0x0081`) href string.
pub const DEFAULT_MAX_TOPIC_BYTES: usize = 64 * 1024;
/// Maximum byte length of a mouse control string.
pub const DEFAULT_MAX_CONTROL_BYTES: usize = 64 * 1024;
/// Maximum byte length of a mouse params / location string.
pub const DEFAULT_MAX_PARAMS_BYTES: usize = 64 * 1024;
/// Maximum byte length of parsed text arguments, prompt replies and list text.
pub const DEFAULT_MAX_TEXT_ARG_BYTES: usize = 64 * 1024;
/// Per-link per-tick budget for `C2S_TOPIC` (`0x0081`).
pub const DEFAULT_TOPICS_PER_TICK: u32 = 32;
/// Per-link per-tick budget for `C2S_INPUT` mouse and extended-mouse commands.
pub const DEFAULT_MOUSE_PER_TICK: u32 = 64;
/// Per-link per-tick budget for verb-list (`0x003f`/`0x0039`), prompt-list
/// (`0x0064`/`0x0063`) and `.0x` atom-resolve (`0x002d`) requests.
pub const DEFAULT_LIST_REQUESTS_PER_TICK: u32 = 16;
/// Per-link per-tick budget for `in world` expand/resolve (`0x007c`/plain `0x002d`).
pub const DEFAULT_WORLD_ARGS_PER_TICK: u32 = 1;
/// Per-link per-tick budget for stat tab selects (`0x006b`).
pub const DEFAULT_STAT_TABS_PER_TICK: u32 = 4;
/// Per-link per-tick intake budget for `C2S_INPUT` move and verb commands
/// before the VM command queue (mirrors `commands::MAX_BACKLOG`).
pub const DEFAULT_COMMANDS_PER_TICK: u32 = 64;
/// Minimum interval between repeated log lines for the same limit on one link.
pub const LIMIT_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Tunable per-link resource limits carried on [`super::server::ServerConfig`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientLimits {
    pub max_out_queue_bytes: usize,
    pub transfer_timeout: Duration,
    pub max_active_transfers: usize,
    pub max_ids_per_message: usize,
    pub appearance_resends_per_sec: u32,
    pub appearance_resend_burst: u32,
    pub max_c2s_frame_bytes: usize,
    pub max_resdeclare_frame_bytes: usize,
    pub max_topic_bytes: usize,
    pub max_control_bytes: usize,
    pub max_params_bytes: usize,
    pub max_text_arg_bytes: usize,
    pub topics_per_tick: u32,
    pub mouse_per_tick: u32,
    pub list_requests_per_tick: u32,
    pub world_args_per_tick: u32,
    pub stat_tabs_per_tick: u32,
    pub commands_per_tick: u32,
}

impl Default for ClientLimits {
    fn default() -> Self {
        Self {
            max_out_queue_bytes: DEFAULT_MAX_OUT_QUEUE_BYTES,
            transfer_timeout: DEFAULT_TRANSFER_TIMEOUT,
            max_active_transfers: DEFAULT_MAX_ACTIVE_TRANSFERS,
            max_ids_per_message: DEFAULT_MAX_IDS_PER_MESSAGE,
            appearance_resends_per_sec: DEFAULT_APPEARANCE_RESENDS_PER_SEC,
            appearance_resend_burst: DEFAULT_APPEARANCE_RESEND_BURST,
            max_c2s_frame_bytes: DEFAULT_MAX_C2S_FRAME_BYTES,
            max_resdeclare_frame_bytes: DEFAULT_MAX_RESDECLARE_FRAME_BYTES,
            max_topic_bytes: DEFAULT_MAX_TOPIC_BYTES,
            max_control_bytes: DEFAULT_MAX_CONTROL_BYTES,
            max_params_bytes: DEFAULT_MAX_PARAMS_BYTES,
            max_text_arg_bytes: DEFAULT_MAX_TEXT_ARG_BYTES,
            topics_per_tick: DEFAULT_TOPICS_PER_TICK,
            mouse_per_tick: DEFAULT_MOUSE_PER_TICK,
            list_requests_per_tick: DEFAULT_LIST_REQUESTS_PER_TICK,
            world_args_per_tick: DEFAULT_WORLD_ARGS_PER_TICK,
            stat_tabs_per_tick: DEFAULT_STAT_TABS_PER_TICK,
            commands_per_tick: DEFAULT_COMMANDS_PER_TICK,
        }
    }
}

impl ClientLimits {
    /// Maximum admitted plaintext frame size for c2s message `typ`.
    ///
    /// WP-103 owns pre-admission frame caps in `frame.rs`; when WP-103 merges,
    /// its per-phase/per-type hook can call this method directly.
    pub fn max_frame_bytes(&self, typ: u16, total_resources: usize) -> usize {
        match typ {
            C2S_RESDECLARE => {
                let manifest_bytes = total_resources.saturating_mul(4);
                manifest_bytes
                    .max(self.max_c2s_frame_bytes)
                    .min(self.max_resdeclare_frame_bytes)
            }
            C2S_RESOURCE
            | C2S_KEEPALIVE
            | C2S_PRODUCED
            | C2S_GROUP_REQUEST
            | C2S_CLIENT_RATE
            | C2S_RESYNC_MOB
            | C2S_RESYNC_OBJ
            | C2S_APPEARANCE_REQUEST_ONE
            | C2S_MEASURE_TEXT
            | C2S_INPUT_EXPAND => 64.min(self.max_c2s_frame_bytes),
            C2S_SYNC_MARKER => 256.min(self.max_c2s_frame_bytes),
            _ => self.max_c2s_frame_bytes,
        }
    }

    /// Override any configured limits from command-line arguments (`--flag N`
    /// or `--flag=N`).
    pub fn apply_args(&mut self, args: &[String]) -> Result<(), String> {
        fn find_arg<'a>(args: &'a [String], flag: &str) -> Result<Option<&'a str>, String> {
            let prefix = format!("{flag}=");
            for (i, a) in args.iter().enumerate() {
                if a == flag {
                    let v = args
                        .get(i + 1)
                        .ok_or_else(|| format!("{flag} requires a value"))?;
                    return Ok(Some(v.as_str()));
                }
                if let Some(rest) = a.strip_prefix(&prefix) {
                    return Ok(Some(rest));
                }
            }
            Ok(None)
        }
        fn parse_usize(args: &[String], flag: &str, out: &mut usize) -> Result<(), String> {
            if let Some(raw) = find_arg(args, flag)? {
                *out = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid value {raw:?} for {flag}"))?;
            }
            Ok(())
        }
        fn parse_u32(args: &[String], flag: &str, out: &mut u32) -> Result<(), String> {
            if let Some(raw) = find_arg(args, flag)? {
                *out = raw
                    .parse::<u32>()
                    .map_err(|_| format!("invalid value {raw:?} for {flag}"))?;
            }
            Ok(())
        }
        fn parse_u64(args: &[String], flag: &str) -> Result<Option<u64>, String> {
            match find_arg(args, flag)? {
                Some(raw) => raw
                    .parse::<u64>()
                    .map(Some)
                    .map_err(|_| format!("invalid value {raw:?} for {flag}")),
                None => Ok(None),
            }
        }

        parse_usize(args, "--max-out-queue-bytes", &mut self.max_out_queue_bytes)?;
        if let Some(secs) = parse_u64(args, "--transfer-timeout-secs")? {
            self.transfer_timeout = Duration::from_secs(secs);
        }
        parse_usize(args, "--max-active-transfers", &mut self.max_active_transfers)?;
        parse_usize(args, "--max-ids-per-message", &mut self.max_ids_per_message)?;
        parse_u32(
            args,
            "--appearance-resends-per-sec",
            &mut self.appearance_resends_per_sec,
        )?;
        parse_u32(
            args,
            "--appearance-resend-burst",
            &mut self.appearance_resend_burst,
        )?;
        parse_usize(args, "--max-c2s-frame-bytes", &mut self.max_c2s_frame_bytes)?;
        parse_usize(
            args,
            "--max-resdeclare-frame-bytes",
            &mut self.max_resdeclare_frame_bytes,
        )?;
        parse_usize(args, "--max-topic-bytes", &mut self.max_topic_bytes)?;
        parse_usize(args, "--max-control-bytes", &mut self.max_control_bytes)?;
        parse_usize(args, "--max-params-bytes", &mut self.max_params_bytes)?;
        parse_usize(args, "--max-text-arg-bytes", &mut self.max_text_arg_bytes)?;
        parse_u32(args, "--topics-per-tick", &mut self.topics_per_tick)?;
        parse_u32(args, "--mouse-per-tick", &mut self.mouse_per_tick)?;
        parse_u32(
            args,
            "--list-requests-per-tick",
            &mut self.list_requests_per_tick,
        )?;
        parse_u32(args, "--world-args-per-tick", &mut self.world_args_per_tick)?;
        parse_u32(args, "--stat-tabs-per-tick", &mut self.stat_tabs_per_tick)?;
        parse_u32(args, "--commands-per-tick", &mut self.commands_per_tick)?;
        Ok(())
    }
}

/// Counts of messages or requests refused/dropped for one link.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientDropCounters {
    pub res_declare_refused: u64,
    pub res_pull_repeat: u64,
    pub transfer_expired: u64,
    pub verb_req_repeat: u64,
    pub appearance_rate_limited: u64,
    pub ids_truncated: u64,
    pub topic_dropped: u64,
    pub topic_oversize: u64,
    pub mouse_dropped: u64,
    pub list_dropped: u64,
    pub world_arg_dropped: u64,
    pub stat_tab_dropped: u64,
    pub command_dropped: u64,
    pub frame_oversize: u64,
}

/// Per-link rate limiter for limit-hit log lines (at most once per minute per
/// limit kind on a given link).
#[derive(Clone, Debug, Default)]
pub struct LimitLog {
    entries: HashMap<&'static str, (Instant, u64)>,
}

impl LimitLog {
    /// Record one hit of `kind` at `now`. Returns `Some(suppressed)` when a
    /// log line may be emitted (first hit or >= 60 s since the last line), or
    /// `None` when the hit was only counted.
    pub fn hit(&mut self, kind: &'static str, now: Instant) -> Option<u64> {
        match self.entries.get_mut(kind) {
            Some((last, suppressed)) => {
                if now.duration_since(*last) >= LIMIT_LOG_INTERVAL {
                    let prev = *suppressed;
                    *last = now;
                    *suppressed = 0;
                    Some(prev)
                } else {
                    *suppressed = suppressed.saturating_add(1);
                    None
                }
            }
            None => {
                self.entries.insert(kind, (now, 0));
                Some(0)
            }
        }
    }
}

/// Token bucket for rate-limiting appearance resend requests (`0x000c`/`0x0023`).
#[derive(Clone, Debug)]
pub struct TokenBucket {
    tokens: f64,
    burst: f64,
    rate_per_sec: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(rate_per_sec: u32, burst: u32) -> Self {
        Self::new_at(rate_per_sec, burst, Instant::now())
    }

    pub fn new_at(rate_per_sec: u32, burst: u32, now: Instant) -> Self {
        Self {
            tokens: f64::from(burst),
            burst: f64::from(burst),
            rate_per_sec: f64::from(rate_per_sec),
            last: now,
        }
    }

    pub fn take(&mut self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        if dt > 0.0 {
            self.tokens = (self.tokens + dt * self.rate_per_sec).min(self.burst);
            self.last = now;
        }
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_log_emits_at_most_once_per_minute() {
        let mut log = LimitLog::default();
        let t0 = Instant::now();
        assert_eq!(log.hit("topic", t0), Some(0));
        for s in 1..60 {
            assert_eq!(log.hit("topic", t0 + Duration::from_secs(s)), None);
        }
        // A different limit kind on the same link gets its own 60 s slot.
        assert_eq!(log.hit("mouse", t0 + Duration::from_secs(5)), Some(0));
        assert_eq!(log.hit("topic", t0 + Duration::from_secs(60)), Some(59));
        assert_eq!(log.hit("topic", t0 + Duration::from_secs(61)), None);
    }

    #[test]
    fn token_bucket_enforces_burst_and_refill() {
        let t0 = Instant::now();
        let mut bucket = TokenBucket::new_at(10, 3, t0);
        assert!(bucket.take(t0));
        assert!(bucket.take(t0));
        assert!(bucket.take(t0));
        assert!(!bucket.take(t0));
        assert!(bucket.take(t0 + Duration::from_millis(100)));
        assert!(!bucket.take(t0 + Duration::from_millis(100)));
    }

    #[test]
    fn max_frame_bytes_scales_resdeclare_and_caps_small_controls() {
        let limits = ClientLimits::default();
        assert_eq!(limits.max_frame_bytes(C2S_TOPIC, 100), 64 * 1024);
        assert_eq!(limits.max_frame_bytes(C2S_RESOURCE, 100), 64);
        assert_eq!(limits.max_frame_bytes(C2S_RESDECLARE, 5303), 64 * 1024);
        assert_eq!(limits.max_frame_bytes(C2S_RESDECLARE, 20_000), 80_000);
        assert_eq!(limits.max_frame_bytes(C2S_RESDECLARE, 500_000), 512 * 1024);
    }

    #[test]
    fn apply_args_overrides_every_limit_and_rejects_bad_values() {
        let mut limits = ClientLimits::default();
        let args: Vec<String> = [
            "--max-out-queue-bytes", "1048576",
            "--transfer-timeout-secs=15",
            "--max-active-transfers", "12",
            "--max-ids-per-message", "512",
            "--appearance-resends-per-sec", "100",
            "--appearance-resend-burst", "200",
            "--max-c2s-frame-bytes", "32768",
            "--max-resdeclare-frame-bytes", "131072",
            "--max-topic-bytes", "4096",
            "--max-control-bytes", "2048",
            "--max-params-bytes", "8192",
            "--max-text-arg-bytes", "16384",
            "--topics-per-tick", "8",
            "--mouse-per-tick", "16",
            "--list-requests-per-tick", "4",
            "--world-args-per-tick", "2",
            "--stat-tabs-per-tick", "3",
            "--commands-per-tick", "24",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        limits.apply_args(&args).unwrap();
        assert_eq!(limits.max_out_queue_bytes, 1_048_576);
        assert_eq!(limits.transfer_timeout, Duration::from_secs(15));
        assert_eq!(limits.max_active_transfers, 12);
        assert_eq!(limits.max_ids_per_message, 512);
        assert_eq!(limits.appearance_resends_per_sec, 100);
        assert_eq!(limits.appearance_resend_burst, 200);
        assert_eq!(limits.max_c2s_frame_bytes, 32_768);
        assert_eq!(limits.max_resdeclare_frame_bytes, 131_072);
        assert_eq!(limits.max_topic_bytes, 4096);
        assert_eq!(limits.max_control_bytes, 2048);
        assert_eq!(limits.max_params_bytes, 8192);
        assert_eq!(limits.max_text_arg_bytes, 16_384);
        assert_eq!(limits.topics_per_tick, 8);
        assert_eq!(limits.mouse_per_tick, 16);
        assert_eq!(limits.list_requests_per_tick, 4);
        assert_eq!(limits.world_args_per_tick, 2);
        assert_eq!(limits.stat_tabs_per_tick, 3);
        assert_eq!(limits.commands_per_tick, 24);

        let bad = vec!["--max-out-queue-bytes".to_string(), "not-a-number".to_string()];
        assert!(limits.apply_args(&bad).is_err());
    }
}
