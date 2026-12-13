//! The window's clock: which zone times are shown in (Settings > General > Times). Local: the zone of the computer
//! the window runs on (daylight saving right for each moment). Server: the engine's zone, from `/api/state`'s
//! `clock` (the engine may run in WSL or on another computer); until the engine said it, local.

use crate::tz::{self, Zone};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

static SERVER: AtomicBool = AtomicBool::new(false);
static ENGINE: Mutex<Option<Zone>> = Mutex::new(None);

/// Once a frame: the person's choice and the engine's zone as it last said.
pub fn sync(server: bool, engine: Option<&Zone>) {
    SERVER.store(server, Ordering::Relaxed);
    let mut g = ENGINE.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref() != engine {
        *g = engine.cloned();
    }
}

/// Which zone a time shows in: the engine's when chosen and known, else this computer's.
pub fn choose(server: bool, engine: Option<&Zone>, local: impl FnOnce() -> Zone) -> Zone {
    match engine.filter(|_| server) {
        Some(z) => z.clone(),
        None => local(),
    }
}

/// The zone for a moment (ms since epoch).
pub fn zone_at(at_ms: i64) -> Zone {
    let engine = ENGINE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    choose(SERVER.load(Ordering::Relaxed), engine.as_ref(), || tz::local_at(at_ms))
}

pub fn zone_now() -> Zone {
    zone_at(crate::logs::now_ms() as i64)
}

/// Server time is chosen and the engine said its zone.
pub fn is_server() -> bool {
    SERVER.load(Ordering::Relaxed) && ENGINE.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// "just now", "12 min ago", "today 14:05", "Dec 3 14:05" in the chosen zone.
pub fn when(at_ms: i64) -> String {
    tz::when(at_ms, crate::logs::now_ms() as i64, zone_at(at_ms).offset)
}

/// `14:05:09` in the chosen zone (a log line's time).
pub fn hms(at_ms: i64) -> String {
    tz::hms(at_ms, zone_at(at_ms).offset)
}

/// `Dec 13, 2026 14:05` in the chosen zone (a tooltip).
pub fn date_time(at_ms: i64) -> String {
    tz::date_time(at_ms, zone_at(at_ms).offset)
}

/// The start of today in the chosen zone (ms since epoch).
pub fn today_start(now_ms: u64) -> u64 {
    tz::midnight(now_ms as i64, zone_at(now_ms as i64).offset).max(0) as u64
}

/// "Times in IST (UTC+05:30) · this computer" — what the logs say about their clock.
pub fn caption() -> String {
    format!("Times in {} · {}", zone_now().label(), if is_server() { "the engine's computer" } else { "this computer" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_picks_the_engines_zone_only_when_it_is_known() {
        let ist = Zone { offset: 19_800, name: "IST".into() };
        let utc = || Zone::utc();
        assert_eq!(choose(false, Some(&ist), utc), Zone::utc(), "local is the default");
        assert_eq!(choose(true, Some(&ist), utc), ist);
        assert_eq!(choose(true, None, utc), Zone::utc(), "the engine hasn't said yet: local");
    }
}
