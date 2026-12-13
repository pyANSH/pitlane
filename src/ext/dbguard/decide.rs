//! The rules, with no docker and no clock: limits (the `dbLimits` setting), what was measured, and what to do about
//! it. Everything here is pure so every case is a unit test.

use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub const GB: u64 = 1 << 30;

/// One database in one Forge container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Db {
    /// Container key (`postgres`, `postgres@16`, `mysql`, `mongo`).
    pub kind: String,
    pub name: String,
    pub bytes: u64,
    /// `default_transaction_read_only` is set on for the database (Forge's cap, or a person's).
    pub read_only: bool,
    /// A role-level setting turns it off again for some role (so the database isn't really read-only).
    pub overridden: bool,
    /// PostgreSQL's oid: what Forge acts on (never the name pasted into SQL). None for MySQL / MongoDB.
    pub oid: Option<u32>,
    /// The Forge project it belongs to (tenant naming), by name, for the words.
    pub project: Option<String>,
    /// No connections allowed (`ALLOW_CONNECTIONS false`): Forge closed it, or someone else did.
    pub closed: bool,
}

impl Db {
    /// `postgres/shop_dev`: the key of overrides, warnings and caps.
    pub fn id(&self) -> String {
        format!("{}/{}", self.kind, self.name)
    }
    /// Forge can make it read-only: PostgreSQL (with its oid), and not its maintenance or template databases (their
    /// growth is caught by the container's total).
    pub fn cappable(&self) -> bool {
        crate::containers::split_kind(&self.kind).0 == "postgres" && self.oid.is_some() && !matches!(self.name.as_str(), "postgres" | "template0" | "template1")
    }
    /// Really read-only: set on the database and no role turns it off.
    pub fn holds(&self) -> bool {
        self.read_only && !self.overridden
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Override {
    pub warn: Option<u64>,
    pub cap: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    pub per_db_warn: u64,
    pub per_db_cap: u64,
    pub total_warn: u64,
    pub total_cap: u64,
    pub min_free_warn: u64,
    pub min_free_critical: u64,
    pub temp_file_gb: u64,
    /// Per volume of a container kind with no read-only switch (MySQL, MongoDB, OpenSearch, S3, Valkey, Kafka…):
    /// warned at two thirds, stopped when it keeps growing past it.
    pub per_volume_cap: u64,
    /// Per database (`postgres/shop_dev`).
    pub overrides: BTreeMap<String, Override>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            per_db_warn: 5 * GB,
            per_db_cap: 20 * GB,
            total_warn: 20 * GB,
            total_cap: 50 * GB,
            min_free_warn: 30 * GB,
            min_free_critical: 10 * GB,
            temp_file_gb: 20,
            per_volume_cap: 30 * GB,
            overrides: BTreeMap::new(),
        }
    }
}

/// The plain numbers of the setting, all in GB.
const FIELDS: &[&str] = &["perDatabaseWarnGb", "perDatabaseCapGb", "totalWarnGb", "totalCapGb", "minFreeWarnGb", "minFreeCriticalGb", "tempFileGb", "perVolumeCapGb"];

fn gb_of(v: &Value) -> Option<u64> {
    v.as_f64().filter(|g| g.is_finite() && *g > 0.0).map(|g| (g * GB as f64) as u64)
}

pub fn round_gb(b: u64) -> f64 {
    (b as f64 / GB as f64 * 10.0).round() / 10.0
}

/// `tempFileGb` that PostgreSQL's `temp_file_limit` can take: a whole number from 1 to 2047.
pub fn temp_ok(g: f64) -> bool {
    g.fract() == 0.0 && (1.0..=2047.0).contains(&g)
}

impl Limits {
    /// The setting as saved (missing or bad numbers fall back to the defaults).
    pub fn from_setting(v: Option<&Value>) -> Limits {
        let mut l = Limits::default();
        let Some(v) = v.filter(|v| v.is_object()) else { return l };
        let set = |k: &str, to: &mut u64| {
            if let Some(b) = gb_of(&v[k]) {
                *to = b;
            }
        };
        set("perDatabaseWarnGb", &mut l.per_db_warn);
        set("perDatabaseCapGb", &mut l.per_db_cap);
        set("totalWarnGb", &mut l.total_warn);
        set("totalCapGb", &mut l.total_cap);
        set("minFreeWarnGb", &mut l.min_free_warn);
        set("minFreeCriticalGb", &mut l.min_free_critical);
        set("perVolumeCapGb", &mut l.per_volume_cap);
        if let Some(t) = v["tempFileGb"].as_f64().filter(|g| temp_ok(*g)) {
            l.temp_file_gb = t as u64;
        }
        if let Some(o) = v["databases"].as_object() {
            for (k, x) in o {
                let ov = Override { warn: gb_of(&x["warnGb"]), cap: gb_of(&x["capGb"]) };
                if ov.warn.is_some() || ov.cap.is_some() {
                    l.overrides.insert(k.clone(), ov);
                }
            }
        }
        l
    }

    pub fn view(&self) -> Value {
        let dbs: serde_json::Map<String, Value> =
            self.overrides.iter().map(|(k, o)| (k.clone(), json!({"warnGb": o.warn.map(round_gb), "capGb": o.cap.map(round_gb)}))).collect();
        json!({
            "perDatabaseWarnGb": round_gb(self.per_db_warn), "perDatabaseCapGb": round_gb(self.per_db_cap),
            "totalWarnGb": round_gb(self.total_warn), "totalCapGb": round_gb(self.total_cap),
            "minFreeWarnGb": round_gb(self.min_free_warn), "minFreeCriticalGb": round_gb(self.min_free_critical),
            "tempFileGb": self.temp_file_gb, "perVolumeCapGb": round_gb(self.per_volume_cap), "databases": dbs,
        })
    }

    pub fn warn_of(&self, id: &str) -> u64 {
        self.overrides.get(id).and_then(|o| o.warn).unwrap_or(self.per_db_warn)
    }
    pub fn cap_of(&self, id: &str) -> u64 {
        self.overrides.get(id).and_then(|o| o.cap).unwrap_or(self.per_db_cap)
    }
    /// A volume's warning line: two thirds of [`Limits::per_volume_cap`].
    pub fn vol_warn(&self) -> u64 {
        self.per_volume_cap / 3 * 2
    }
}

/// A change to the setting: checked, merged into the saved one (a `null` override field removes it).
pub fn patch(saved: Option<&Value>, b: &Value) -> Result<Value, String> {
    let mut s = saved.filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
    for k in FIELDS {
        match b.get(*k) {
            None => {}
            Some(Value::Null) => {
                s.as_object_mut().unwrap().remove(*k);
            }
            Some(v) if *k == "tempFileGb" => match v.as_f64().filter(|g| temp_ok(*g)) {
                Some(g) => s[*k] = json!(g),
                None => return Err("tempFileGb: a whole number of gigabytes from 1 to 2047 (PostgreSQL's temp_file_limit can't go higher)".into()),
            },
            Some(v) => match v.as_f64().filter(|g| (0.1..=100_000.0).contains(g)) {
                Some(g) => s[*k] = json!(g),
                None => return Err(format!("{k}: a number of gigabytes from 0.1 to 100000")),
            },
        }
    }
    if let Some(o) = b.get("databases").and_then(Value::as_object) {
        let mut cur = s["databases"].as_object().cloned().unwrap_or_default();
        for (id, x) in o {
            if !id.contains('/') {
                return Err(format!("databases: `{id}` should look like postgres/shop_dev"));
            }
            let mut entry = cur.get(id).cloned().filter(|v| v.is_object()).unwrap_or_else(|| json!({}));
            if x.is_null() {
                cur.remove(id);
                continue;
            }
            for f in ["warnGb", "capGb"] {
                match x.get(f) {
                    None => {}
                    Some(Value::Null) => {
                        entry.as_object_mut().unwrap().remove(f);
                    }
                    Some(v) => match v.as_f64().filter(|g| (0.1..=100_000.0).contains(g)) {
                        Some(g) => entry[f] = json!(g),
                        None => return Err(format!("databases.{id}.{f}: a number of gigabytes from 0.1 to 100000")),
                    },
                }
            }
            if entry.as_object().is_some_and(|m| m.is_empty()) {
                cur.remove(id);
            } else {
                cur.insert(id.clone(), entry);
            }
        }
        s["databases"] = Value::Object(cur);
    }
    let l = Limits::from_setting(Some(&s));
    let below = |what: &str, w: u64, line: &str, c: u64| -> Result<(), String> {
        if w >= c { Err(format!("{what} ({}) must be below {line} ({}): lower it too, or raise {line} more", gb(w), gb(c))) } else { Ok(()) }
    };
    below("perDatabaseWarnGb", l.per_db_warn, "perDatabaseCapGb", l.per_db_cap)?;
    below("totalWarnGb", l.total_warn, "totalCapGb", l.total_cap)?;
    below("minFreeCriticalGb", l.min_free_critical, "minFreeWarnGb", l.min_free_warn)?;
    for (id, o) in &l.overrides {
        if let (Some(w), Some(c)) = (o.warn, o.cap) {
            below(&format!("databases.{id}.warnGb"), w, &format!("databases.{id}.capGb"), c)?;
        }
    }
    Ok(s)
}

/// The free space that matters: the fullest of where Docker writes and, in WSL, the Windows drives under the disks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Free {
    pub label: String,
    pub bytes: u64,
}

/// A `forge-*` volume. `key`: its container's key (`opensearch`, `postgres@16`). `counts`: it belongs to a
/// database container measured this look, so it counts toward the total. `running`: its container runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vol {
    pub name: String,
    pub key: String,
    pub bytes: u64,
    pub counts: bool,
    pub running: bool,
}

/// The ladder of a database over its cap, one stage per look that it still grows.
pub const CAPPED: u8 = 0;
pub const ENDED: u8 = 1;
pub const CLOSED: u8 = 2;
pub const STOPPED: u8 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Shown while it lasts; one event + one alert per crossing. `id` names what it is about.
    Warn { id: String, text: String },
    /// Make this PostgreSQL database read-only (its sessions are ended with it; nothing is deleted) and record it at
    /// `stage` with its size now as the base. The intent is written before the change (see `mod.rs`).
    Cap { kind: String, name: String, oid: u32, bytes: u64, stage: u8, text: String },
    /// A database already read-only (set outside Forge) over its cap: Forge watches it like its own caps (no change
    /// is made to it).
    Adopt { id: String, bytes: u64 },
    /// A database Forge made read-only still grew: end its sessions (a session can turn read-only off for itself).
    EndSessions { kind: String, name: String, oid: u32, bytes: u64, text: String },
    /// It grew on: close it (no new connections, not even a superuser's; its sessions ended) at `stage`.
    Close { kind: String, name: String, oid: u32, bytes: u64, stage: u8, text: String },
    /// Stop this container (data kept) and refuse to start it until the person raises the limit or says they made
    /// room. `id`: the warning's (`db:postgres/x`, `total`, `vol:forge-mysql`). `dbs`: databases whose ladder ends
    /// here (stage [`STOPPED`] at these sizes).
    StopContainer { kind: String, id: String, text: String, dbs: Vec<(String, u64)> },
    /// The disk is nearly full: stop Forge's database containers and refuse to start them.
    StopAll { text: String },
    /// First sight of a database already over its cap: remember its size (setting `dbBaselines`).
    Baseline { id: String, bytes: u64 },
    /// Forge's own change is now seen in place: the intent is no longer pending.
    Confirm { id: String },
    /// Writes allowed again from the window and seen in place: no longer Forge's cap.
    Lifted { id: String },
    /// The total's base (None: back under the total cap).
    TotalBase(Option<TotalState>),
    /// A volume's base over its cap (None: back under it).
    VolBase { name: String, bytes: Option<u64> },
}

/// A database Forge made read-only: its size at the last step of the ladder, the stage, and whether Forge's own
/// change is still to be seen (`pending`: read-only asked, `lifting`: writes asked back).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capped {
    pub base: u64,
    pub stage: u8,
    pub pending: bool,
    pub lifting: bool,
}

/// A database Forge has seen (setting `dbSeen`): its oid (a database made again under the same name is another
/// one) and its size when first seen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SeenDb {
    pub oid: Option<u32>,
    pub bytes: u64,
}

/// The total when it crossed (or last moved past) the total cap, measured as `sig` says (which containers, which
/// way), with each container's total and each database's size then.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TotalState {
    pub base: u64,
    pub sig: String,
    pub per: BTreeMap<String, u64>,
    pub dbs: BTreeMap<String, u64>,
}

/// What the guard knows from before this look (all of it kept in settings, so an engine restart changes nothing).
#[derive(Clone, Debug, Default)]
pub struct Past {
    /// Every database seen (`dbSeen`). Only a database never seen before, in a container never measured before,
    /// gets the first-sight grace: grace is given once per database, ever.
    pub seen: BTreeMap<String, SeenDb>,
    /// Containers measured before.
    pub seen_containers: BTreeSet<String>,
    /// Size at first sight of databases that were already over their cap (an upgrade, one made by hand).
    pub baselines: BTreeMap<String, u64>,
    /// Forge's caps (settings `dbCapped` + `dbCapState`).
    pub capped: BTreeMap<String, Capped>,
    /// Databases Forge closed (`dbClosed`).
    pub closed: BTreeSet<String>,
    /// The total's base while over the total cap (`dbTotalState`).
    pub total: Option<TotalState>,
    /// Volume bases while over the per-volume cap (`dbVolumes`).
    pub vols: BTreeMap<String, u64>,
}

impl Past {
    /// Seen before (same name, same oid).
    pub fn known(&self, d: &Db) -> bool {
        self.seen.get(&d.id()).is_some_and(|s| s.oid == d.oid)
    }
    /// Its size when first seen (0 for one appearing now: all of it is growth).
    pub fn first_bytes(&self, d: &Db) -> u64 {
        self.seen.get(&d.id()).filter(|s| s.oid == d.oid).map(|s| s.bytes).unwrap_or(0)
    }
}

/// A database first seen over its cap becomes read-only once it grows past this: its size then + 10%, at least 1 GB.
pub fn grace_line(base: u64) -> u64 {
    base + (base / 10).max(GB)
}

/// What counts as grown since `base`: more than 1 GB or 5%, whichever is more (autovacuum and the like move a little).
pub fn grow_line(base: u64) -> u64 {
    base + (base / 20).max(GB)
}

pub fn grew(base: u64, now: u64) -> bool {
    now > grow_line(base)
}

/// After its sessions were ended (or it was closed), any growth past this is the next step.
pub const STILL: u64 = 128 << 20;

pub fn gb(b: u64) -> String {
    crate::disk::gb(b)
}

/// One decimal always ("29.7 GB"): for the line a database must not pass.
fn gb1(b: u64) -> String {
    format!("{:.1} GB", b as f64 / GB as f64)
}

pub fn label(kind: &str) -> String {
    let (b, tag) = crate::containers::split_kind(kind);
    let n = match b {
        "postgres" => "PostgreSQL",
        "mysql" => "MySQL",
        "mongo" => "MongoDB",
        "valkey" => "Redis (Valkey)",
        "opensearch" => "OpenSearch",
        "s3" => "S3 (LocalStack)",
        "kafka" => "Kafka",
        x => x,
    };
    match tag {
        Some(t) => format!("{n} {t}"),
        None => n.to_string(),
    }
}

fn who(d: &Db) -> String {
    let l = label(&d.kind);
    match &d.project {
        Some(p) => format!("Database {} ({l}, {p})", d.name),
        None => format!("Database {} ({l}, not made by Forge)", d.name),
    }
}

/// The container keys measured this look with their totals: each one's is the larger of its databases' sum and its
/// volume (temp files and WAL are in the volume, not in `pg_database_size`), when the volume was measured.
pub fn container_totals(dbs: &[Db], vols: &[Vol], measured: &[String]) -> BTreeMap<String, u64> {
    measured
        .iter()
        .map(|k| {
            let sum: u64 = dbs.iter().filter(|d| d.kind == *k).map(|d| d.bytes).sum();
            let vol = vols.iter().find(|v| v.key == *k && v.counts).map(|v| v.bytes).unwrap_or(0);
            (k.clone(), sum.max(vol))
        })
        .collect()
}

/// How the total was measured: which containers, and for each whether its volume was known. Growth is only ever
/// read between two looks with the same signature.
pub fn signature(vols: &[Vol], measured: &[String]) -> String {
    let mut m: Vec<String> = measured.iter().map(|k| format!("{k}:{}", if vols.iter().any(|v| v.key == *k && v.counts) { "db+vol" } else { "db" })).collect();
    m.sort();
    m.join(",")
}

/// Where each database's ladder is (see [`decide`]). Pushes the actions for a database Forge capped.
fn ladder(d: &Db, c: &Capped, forge_closed: bool, cap: u64, out: &mut Vec<Action>, stop: &mut dyn FnMut(&mut Vec<Action>, &Db, String)) {
    let id = d.id();
    let wid = format!("db:{id}");
    let (kind, name) = (d.kind.clone(), d.name.clone());
    let Some(oid) = d.oid else {
        out.push(Action::Warn { id: wid, text: format!("{} has reached its limit of {}.", who(d), gb(cap)) });
        return;
    };
    let mut c = *c;
    if c.lifting {
        if !d.read_only {
            out.push(Action::Lifted { id });
            return;
        }
        // Writes were asked back but it is still read-only (the change didn't land): it stays Forge's cap.
        out.push(Action::Confirm { id: id.clone() });
        c.pending = false;
    }
    if c.pending {
        if !d.read_only {
            // Forge's own change didn't land (it timed out, or the engine stopped in between): again, same stage.
            let text = format!("{} has reached its limit of {} ({} now): Forge made it read-only. Nothing was deleted; open Databases to allow writes again.", who(d), gb(cap), gb(d.bytes));
            out.push(Action::Cap { kind, name, oid, bytes: d.bytes, stage: c.stage, text: text.clone() });
            out.push(Action::Warn { id: wid, text });
            return;
        }
        out.push(Action::Confirm { id: id.clone() });
    }
    let l = label(&d.kind);
    if !d.read_only {
        // Read-only was reset by someone else (the database's owner can): applied again, one stage up.
        let next = c.stage.saturating_add(1).min(STOPPED);
        let did = match next {
            ENDED => "Forge made it read-only again and ended its sessions".to_string(),
            CLOSED => "Forge made it read-only again and closed it (no new connections, not even an administrator's)".to_string(),
            _ => format!("Forge made it read-only again, closed it and stopped {l} (your data is kept)"),
        };
        let text = format!("{} was made writable again after it reached its limit of {}: the limit was removed outside Forge; raise it in Forge's Databases page. {did}.", who(d), gb(cap));
        out.push(Action::Cap { kind: kind.clone(), name: name.clone(), oid, bytes: d.bytes, stage: next.min(ENDED), text: text.clone() });
        if next >= CLOSED {
            out.push(Action::Close { kind, name, oid, bytes: d.bytes, stage: CLOSED, text: text.clone() });
        }
        if next >= STOPPED {
            stop(out, d, text.clone());
        }
        out.push(Action::Warn { id: wid, text });
        return;
    }
    if forge_closed && !d.closed {
        if c.stage >= CLOSED {
            // Opened again by someone else after Forge closed it.
            let text = format!("{} was opened again after Forge closed it at its limit of {}: the limit was removed outside Forge; raise it in Forge's Databases page. Forge closed it again and stopped {l} (your data is kept).", who(d), gb(cap));
            out.push(Action::Close { kind, name, oid, bytes: d.bytes, stage: CLOSED, text: text.clone() });
            stop(out, d, text.clone());
            out.push(Action::Warn { id: wid, text });
        } else {
            // Forge's own close didn't land: again.
            let text = format!("{} kept growing after it was made read-only and its sessions were ended ({} now): Forge closed it (no new connections, not even an administrator's). Nothing was deleted; open it again from Databases.", who(d), gb(d.bytes));
            out.push(Action::Close { kind, name, oid, bytes: d.bytes, stage: CLOSED, text: text.clone() });
            out.push(Action::Warn { id: wid, text });
        }
        return;
    }
    match c.stage {
        CAPPED if grew(c.base, d.bytes) => {
            let why = if d.overridden { "a role-level setting turns read-only off" } else { "a session turned read-only off for itself" };
            let text = format!("{} is read-only but still grew from {} to {} ({why}). Forge ended its sessions; if it keeps growing, Forge closes it.", who(d), gb(c.base), gb(d.bytes));
            out.push(Action::EndSessions { kind, name, oid, bytes: d.bytes, text: text.clone() });
            out.push(Action::Warn { id: wid, text });
        }
        ENDED if d.bytes > c.base + STILL => {
            let text = format!("{} kept growing after it was made read-only and its sessions were ended ({} now): Forge closed it (no new connections, not even an administrator's). Nothing was deleted; open it again from Databases.", who(d), gb(d.bytes));
            out.push(Action::Close { kind, name, oid, bytes: d.bytes, stage: CLOSED, text: text.clone() });
            out.push(Action::Warn { id: wid, text });
        }
        s if s >= CLOSED && d.bytes > c.base + STILL => {
            let text = format!("{} kept growing after Forge closed it ({} now): Forge stopped {l}. Your data is kept. Raise its limit or make room, then start it again from Databases.", who(d), gb(d.bytes));
            stop(out, d, text.clone());
            out.push(Action::Warn { id: wid, text });
        }
        s => {
            let more = if d.overridden { " A role-level setting lets some sessions write anyway: Forge keeps watching its size." } else { "" };
            let text = if d.closed || s >= CLOSED {
                format!("{} reached its limit of {} and kept growing, so Forge closed it. Nothing was deleted; open it again from Databases.", who(d), gb(cap))
            } else {
                format!("{} has reached its limit of {} and is read-only. Nothing was deleted.{more}", who(d), gb(cap))
            };
            out.push(Action::Warn { id: wid, text });
        }
    }
}

/// The containers an action touches.
fn kind_of(a: &Action) -> Option<String> {
    match a {
        Action::Cap { kind, .. } | Action::EndSessions { kind, .. } | Action::Close { kind, .. } | Action::StopContainer { kind, .. } => Some(kind.clone()),
        Action::Adopt { id, .. } => id.split_once('/').map(|x| x.0.to_string()),
        _ => None,
    }
}

/// What to do about one measurement. `measured`: the database containers whose databases were measured this look.
///
/// - Per database: one that crosses its cap becomes read-only. Only a database never seen before, in a container
///   never measured before, gets a first-sight grace (a warning and a baseline; read-only once it grows past
///   [`grace_line`], or at once while the total is over its cap or the disk under its warning line). One already
///   read-only (set outside Forge) is watched like Forge's own caps.
/// - The cap is advisory inside PostgreSQL, so a capped database climbs a ladder, one stage per look that it still
///   grows: read-only -> its sessions ended (grew more than 1 GB or 5%) -> closed, no connections at all (grew more
///   than 128 MB) -> its container stopped (grew again). A cap removed outside Forge is applied again one stage up.
/// - The total of the measured containers (each the larger of its databases and its volume): over its cap, the
///   writable PostgreSQL databases that grew most since first seen become read-only, until the writable rest hold no
///   more than a tenth of the cap. The total when it crossed is its base: once it grows past base + 1 GB or 5%
///   (however slowly), whatever grew since is capped, and if nothing that can be capped grew, the container that grew
///   stops. Growth is only read between looks that measured the same containers the same way ([`signature`]).
/// - Volumes of kinds with no read-only switch: warned at two thirds of `perVolumeCapGb`; over it, its size is the
///   base, and growing past base + 1 GB or 5% stops that container.
/// - Under the critical free space: stop everything.
pub fn decide(dbs: &[Db], vols: &[Vol], measured: &[String], lim: &Limits, free: Option<&Free>, past: &Past) -> Vec<Action> {
    let mut out = vec![];
    // Databases this look already handled (capped now, or Forge's caps): not again in the total pass.
    let mut handled: BTreeSet<String> = BTreeSet::new();
    let totals = container_totals(dbs, vols, measured);
    let total: u64 = totals.values().sum();
    let sig = signature(vols, measured);
    let low_disk = free.is_some_and(|f| f.bytes < lim.min_free_warn);
    let urgent = total >= lim.total_cap || low_disk;
    let mut stop = |out: &mut Vec<Action>, d: &Db, text: String| {
        let at = (d.id(), d.bytes);
        if let Some(Action::StopContainer { dbs, .. }) = out.iter_mut().find(|a| matches!(a, Action::StopContainer { kind, .. } if *kind == d.kind)) {
            dbs.push(at);
        } else {
            out.push(Action::StopContainer { kind: d.kind.clone(), id: format!("db:{}", d.id()), text, dbs: vec![at] });
        }
    };
    for d in dbs {
        let id = d.id();
        let (warn, cap) = (lim.warn_of(&id), lim.cap_of(&id));
        if let Some(c) = past.capped.get(&id) {
            handled.insert(id.clone());
            ladder(d, c, past.closed.contains(&id), cap, &mut out, &mut stop);
            continue;
        }
        if d.bytes >= cap {
            let grace = !urgent
                && match past.baselines.get(&id) {
                    Some(b) => d.bytes <= grace_line(*b),
                    None => !past.known(d) && !past.seen_containers.contains(&d.kind),
                };
            if !d.cappable() {
                let then = if crate::containers::split_kind(&d.kind).0 == "postgres" {
                    "if Forge's databases keep growing over their total limit, Forge stops PostgreSQL"
                } else {
                    "if its volume keeps growing over its limit, Forge stops the container"
                };
                out.push(Action::Warn { id: format!("db:{id}"), text: format!("{} has grown to {}, over its limit of {}. Forge can't make this one read-only: clean it up soon ({then}).", who(d), gb(d.bytes), gb(cap)) });
            } else if d.holds() {
                handled.insert(id.clone());
                out.push(Action::Adopt { id: id.clone(), bytes: d.bytes });
                out.push(Action::Warn {
                    id: format!("db:{id}"),
                    text: format!("{} has reached its limit of {} and is read-only (set outside Forge). Nothing was deleted. Forge watches its size: if it keeps growing, Forge ends its sessions, then closes it.", who(d), gb(cap)),
                });
            } else if grace {
                let base = past.baselines.get(&id).copied().unwrap_or(d.bytes);
                if !past.baselines.contains_key(&id) {
                    out.push(Action::Baseline { id: id.clone(), bytes: d.bytes });
                }
                handled.insert(id.clone());
                out.push(Action::Warn {
                    id: format!("db:{id}"),
                    text: format!("{} is already {}, over its {} limit; it becomes read-only if it grows past {} or when you choose.", who(d), gb(d.bytes), gb(cap), gb1(grace_line(base))),
                });
            } else if let Some(oid) = d.oid {
                handled.insert(id.clone());
                out.push(Action::Cap {
                    kind: d.kind.clone(),
                    name: d.name.clone(),
                    oid,
                    bytes: d.bytes,
                    stage: CAPPED,
                    text: format!("{} has reached its limit of {} ({} now): Forge made it read-only. Nothing was deleted; open Databases to allow writes again.", who(d), gb(cap), gb(d.bytes)),
                });
                out.push(Action::Warn { id: format!("db:{id}"), text: format!("{} has reached its limit of {} and is read-only. Nothing was deleted.", who(d), gb(cap)) });
            }
        } else if d.bytes >= warn {
            out.push(Action::Warn { id: format!("db:{id}"), text: format!("{} has grown to {}, over its warning line of {} (read-only at {}).", who(d), gb(d.bytes), gb(warn), gb(cap)) });
        }
    }
    let state = || TotalState { base: total, sig: sig.clone(), per: totals.clone(), dbs: dbs.iter().map(|d| (d.id(), d.bytes)).collect() };
    if total >= lim.total_cap {
        let room = (lim.total_cap / 10).max(GB);
        let growth = |d: &Db| d.bytes.saturating_sub(past.first_bytes(d));
        let mut writable: Vec<&Db> = dbs.iter().filter(|d| d.cappable() && !d.holds() && !handled.contains(&d.id())).collect();
        // The ones that grew most since Forge first saw them first (a new benchmark database before an old app's).
        writable.sort_by(|a, b| growth(b).cmp(&growth(a)).then(b.bytes.cmp(&a.bytes)).then(a.name.cmp(&b.name)));
        // Only what gets capped here comes off; databases Forge can't cap never counted as room.
        let mut left: u64 = writable.iter().map(|d| d.bytes).sum();
        for d in writable {
            if left <= room {
                break;
            }
            let Some(oid) = d.oid else { continue };
            left -= d.bytes;
            handled.insert(d.id());
            out.push(Action::Cap {
                kind: d.kind.clone(),
                name: d.name.clone(),
                oid,
                bytes: d.bytes,
                stage: CAPPED,
                text: format!("Forge's databases hold {} together, over the limit of {}: {} ({}, {} more than when Forge first saw it) was made read-only. Nothing was deleted.", gb(total), gb(lim.total_cap), who(d), gb(d.bytes), gb(growth(d))),
            });
        }
        match &past.total {
            Some(ts) if ts.sig == sig && grew(ts.base, total) => {
                // Grew on past the line it crossed, however slowly: whatever grew since is capped; if nothing that
                // can be capped grew, the container that grew stops.
                let acted: BTreeSet<String> = out.iter().filter_map(kind_of).collect();
                let mut capped_now = false;
                for d in dbs.iter().filter(|d| d.cappable() && !handled.contains(&d.id()) && d.bytes > ts.dbs.get(&d.id()).copied().unwrap_or(0) + STILL) {
                    let Some(oid) = d.oid else { continue };
                    capped_now = true;
                    let text = format!("Forge's databases kept growing over their limit of {} together ({} now): {} grew to {} and was made read-only. Nothing was deleted.", gb(lim.total_cap), gb(total), who(d), gb(d.bytes));
                    if d.holds() {
                        out.push(Action::Adopt { id: d.id(), bytes: d.bytes });
                        out.push(Action::EndSessions { kind: d.kind.clone(), name: d.name.clone(), oid, bytes: d.bytes, text });
                    } else {
                        out.push(Action::Cap { kind: d.kind.clone(), name: d.name.clone(), oid, bytes: d.bytes, stage: CAPPED, text });
                    }
                }
                if !capped_now {
                    let grown: Vec<(&String, u64)> = totals.iter().filter(|(k, _)| !acted.contains(*k)).map(|(k, t)| (k, t.saturating_sub(ts.per.get(k).copied().unwrap_or(0)))).filter(|x| x.1 > 0).collect();
                    let mut pick: Vec<&String> = grown.iter().filter(|x| x.1 > STILL).map(|x| x.0).collect();
                    if pick.is_empty()
                        && let Some(m) = grown.iter().max_by_key(|x| x.1)
                    {
                        pick.push(m.0);
                    }
                    for k in pick {
                        if out.iter().any(|a| matches!(a, Action::StopContainer { kind, .. } if kind == k)) {
                            continue;
                        }
                        let text = format!("Forge's databases kept growing over their limit of {} together ({} now, {} more since they crossed it) and nothing left there could be made read-only (the growth is in temp files, the write-ahead log, a maintenance database or a kind without a read-only switch): Forge stopped {}. Your data is kept. Raise the limit or make room, then start it again from Databases.", gb(lim.total_cap), gb(total), gb(total.saturating_sub(ts.base)), label(k));
                        out.push(Action::StopContainer { kind: k.clone(), id: "total".into(), text, dbs: vec![] });
                    }
                }
                out.push(Action::TotalBase(Some(state())));
            }
            Some(ts) if ts.sig == sig => {}
            // The first crossing, or measured another way than at the base: a new base, acted on from the next look.
            _ => out.push(Action::TotalBase(Some(state()))),
        }
        out.push(Action::Warn { id: "total".into(), text: format!("Forge's databases have reached {} together, over the limit of {}: the ones that grew most are read-only, and Forge stops a container that keeps growing.", gb(total), gb(lim.total_cap)) });
    } else {
        if past.total.is_some() {
            out.push(Action::TotalBase(None));
        }
        if total >= lim.total_warn {
            out.push(Action::Warn { id: "total".into(), text: format!("Forge's databases have grown to {} together, over the warning line of {} (read-only from {}).", gb(total), gb(lim.total_warn), gb(lim.total_cap)) });
        }
    }
    let vw = lim.vol_warn();
    for v in vols {
        let l = label(&v.key);
        if crate::containers::split_kind(&v.key).0 == "postgres" {
            // PostgreSQL's ladder is per database and the total; a volume not counted (a stopped pinned version, or
            // one Forge couldn't measure) only warns.
            if !v.counts && v.bytes >= vw {
                out.push(Action::Warn { id: format!("vol:{}", v.name), text: format!("Volume {} ({l}) holds {}, over the warning line of {}. Clean it up if it isn't needed.", v.name, gb(v.bytes), gb(vw)) });
            }
            continue;
        }
        if v.bytes >= lim.per_volume_cap {
            let base = past.vols.get(&v.name).copied();
            if base.is_none() {
                out.push(Action::VolBase { name: v.name.clone(), bytes: Some(v.bytes) });
            }
            let b = base.unwrap_or(v.bytes);
            if base.is_some() && v.running && grew(b, v.bytes) {
                let text = format!("Volume {} ({l}) kept growing over its limit of {} ({} now): Forge stopped {l}. Your data is kept. Raise the limit (perVolumeCapGb) or make room, then start it again from Databases.", v.name, gb(lim.per_volume_cap), gb(v.bytes));
                if !out.iter().any(|a| matches!(a, Action::StopContainer { kind, .. } if *kind == v.key)) {
                    out.push(Action::StopContainer { kind: v.key.clone(), id: format!("vol:{}", v.name), text: text.clone(), dbs: vec![] });
                }
                out.push(Action::Warn { id: format!("vol:{}", v.name), text });
            } else {
                out.push(Action::Warn {
                    id: format!("vol:{}", v.name),
                    text: format!("Volume {} ({l}) holds {}, over its limit of {}. {l} has no read-only switch: if it grows past {}, Forge stops it (your data is kept). Clean it up soon.", v.name, gb(v.bytes), gb(lim.per_volume_cap), gb1(grow_line(b))),
                });
            }
        } else {
            if past.vols.contains_key(&v.name) {
                out.push(Action::VolBase { name: v.name.clone(), bytes: None });
            }
            if v.bytes >= vw {
                out.push(Action::Warn { id: format!("vol:{}", v.name), text: format!("Volume {} ({l}) holds {}, over the warning line of {} (Forge stops {l} if it keeps growing past {}).", v.name, gb(v.bytes), gb(vw), gb(lim.per_volume_cap)) });
            }
        }
    }
    if let Some(f) = free {
        if f.bytes < lim.min_free_critical {
            let text = critical_text(f, lim);
            out.push(Action::StopAll { text: text.clone() });
            out.push(Action::Warn { id: "disk-critical".into(), text });
        } else if low_disk {
            out.push(Action::Warn { id: "disk-low".into(), text: format!("{} has only {} free; under {} Forge stops its databases to protect the disk.", f.label, gb(f.bytes), gb(lim.min_free_critical)) });
        }
    }
    out
}

/// The sentence for a nearly full disk (also what a refused start says).
pub fn critical_text(f: &Free, lim: &Limits) -> String {
    format!(
        "{} has only {} free (Forge keeps at least {}), so Forge stopped its databases and won't start them. Your data is kept. Free up space (delete big files, empty the Recycle Bin, `docker system prune` for old images), then start again.",
        f.label,
        gb(f.bytes),
        gb(lim.min_free_critical)
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    fn db(kind: &str, name: &str, gbs: f64, ro: bool) -> Db {
        let oid = 16000 + name.bytes().map(u32::from).sum::<u32>();
        Db { kind: kind.into(), name: name.into(), bytes: (gbs * GB as f64) as u64, read_only: ro, overridden: false, oid: kind.starts_with("postgres").then_some(oid), project: None, closed: false }
    }
    fn g(x: f64) -> u64 {
        (x * GB as f64) as u64
    }
    fn kinds(dbs: &[Db]) -> Vec<String> {
        let s: BTreeSet<String> = dbs.iter().map(|d| d.kind.clone()).collect();
        s.into_iter().collect()
    }
    fn caps(a: &[Action]) -> Vec<String> {
        a.iter().filter_map(|x| if let Action::Cap { kind, name, .. } = x { Some(format!("{kind}/{name}")) } else { None }).collect()
    }
    fn warns(a: &[Action]) -> Vec<String> {
        a.iter().filter_map(|x| if let Action::Warn { id, .. } = x { Some(id.clone()) } else { None }).collect()
    }
    fn stops(a: &[Action]) -> usize {
        a.iter().filter(|x| matches!(x, Action::StopAll { .. })).count()
    }
    fn stopped(a: &[Action]) -> Vec<String> {
        a.iter().filter_map(|x| if let Action::StopContainer { kind, .. } = x { Some(kind.clone()) } else { None }).collect()
    }
    fn closes(a: &[Action]) -> Vec<String> {
        a.iter().filter_map(|x| if let Action::Close { name, .. } = x { Some(name.clone()) } else { None }).collect()
    }
    fn baselines(a: &[Action]) -> Vec<(String, u64)> {
        a.iter().filter_map(|x| if let Action::Baseline { id, bytes } = x { Some((id.clone(), *bytes)) } else { None }).collect()
    }
    fn text_of(a: &[Action], want: &str) -> String {
        a.iter().find_map(|x| if let Action::Warn { id, text } = x { (id == want).then(|| text.clone()) } else { None }).unwrap_or_default()
    }
    fn total_base(a: &[Action]) -> Option<Option<TotalState>> {
        a.iter().find_map(|x| if let Action::TotalBase(t) = x { Some(t.clone()) } else { None })
    }
    /// Every database seen before (so crossings are capped at once), every container measured before.
    fn known(dbs: &[Db]) -> Past {
        Past { seen: dbs.iter().map(|d| (d.id(), SeenDb { oid: d.oid, bytes: d.bytes })).collect(), seen_containers: kinds(dbs).into_iter().collect(), ..Default::default() }
    }
    fn dw(dbs: &[Db], vol: u64, l: &Limits, free: Option<&Free>) -> Vec<Action> {
        let v = if vol > 0 { vec![Vol { name: "forge-postgres".into(), key: "postgres".into(), bytes: vol, counts: true, running: true }] } else { vec![] };
        let mut m = kinds(dbs);
        if vol > 0 && !m.contains(&"postgres".to_string()) {
            m.push("postgres".into());
        }
        decide(dbs, &v, &m, l, free, &known(dbs))
    }

    #[test]
    fn nothing_to_do_when_small() {
        let l = Limits::default();
        assert!(dw(&[], 0, &l, None).is_empty());
        assert!(dw(&[db("postgres", "a_dev", 4.9, false)], 0, &l, Some(&Free { label: "x".into(), bytes: 500 * GB })).is_empty());
    }

    #[test]
    fn per_database_lines() {
        let l = Limits { total_warn: 10_000 * GB, total_cap: 10_000 * GB, ..Limits::default() };
        let a = dw(&[db("postgres", "a_dev", 5.0, false)], 0, &l, None);
        assert_eq!((warns(&a), caps(&a)), (vec!["db:postgres/a_dev".to_string()], vec![]));
        let a = dw(&[db("postgres", "a_dev", 21.0, false)], 0, &l, None);
        assert_eq!(caps(&a), vec!["postgres/a_dev"]);
        assert_eq!(warns(&a), vec!["db:postgres/a_dev"]);
        // Read-only set outside Forge and over its cap: no change made, but watched like Forge's own (item 2b).
        let a = dw(&[db("postgres", "a_dev", 21.0, true)], 0, &l, None);
        assert!(caps(&a).is_empty());
        assert!(a.contains(&Action::Adopt { id: "postgres/a_dev".into(), bytes: 21 * GB }));
        assert!(text_of(&a, "db:postgres/a_dev").contains("set outside Forge") && text_of(&a, "db:postgres/a_dev").contains("Forge watches its size"));
        // Read-only on the database but a role turns it off: not really read-only, so Forge caps it.
        let mut leaky = db("postgres", "b_dev", 21.0, true);
        leaky.overridden = true;
        assert_eq!(caps(&dw(&[leaky], 0, &l, None)), vec!["postgres/b_dev"]);
        // Pinned postgres versions can be capped too; mysql, mongo and the maintenance database can't.
        let a = dw(&[db("postgres@16", "b_dev", 30.0, false), db("mysql", "c", 30.0, false), db("mongo", "d", 30.0, false), db("postgres", "postgres", 30.0, false)], 0, &l, None);
        assert_eq!(caps(&a), vec!["postgres@16/b_dev"]);
        assert_eq!(warns(&a).len(), 4);
        let mysql = text_of(&a, "db:mysql/c");
        assert!(mysql.contains("can't make this one read-only") && mysql.contains("not made by Forge") && mysql.contains("its volume"), "{mysql}");
        assert!(text_of(&a, "db:postgres/postgres").contains("total limit"));
    }

    #[test]
    fn overrides_win() {
        let mut l = Limits { total_warn: 1000 * GB, total_cap: 1000 * GB, ..Limits::default() };
        l.overrides.insert("postgres/big_dev".into(), Override { warn: Some(40 * GB), cap: Some(60 * GB) });
        l.overrides.insert("postgres/tiny_dev".into(), Override { warn: None, cap: Some(GB) });
        let a = dw(&[db("postgres", "big_dev", 30.0, false), db("postgres", "tiny_dev", 1.5, false)], 0, &l, None);
        assert_eq!(caps(&a), vec!["postgres/tiny_dev"]);
        assert_eq!(warns(&a), vec!["db:postgres/tiny_dev"]);
    }

    /// Over the total cap, the ones that grew most since first seen go first, not the largest (item 3).
    #[test]
    fn total_caps_what_grew_most_first() {
        let l = Limits::default();
        let dbs = [db("postgres", "a", 18.0, false), db("postgres", "b", 15.0, false), db("postgres", "c", 12.0, false), db("postgres", "d", 3.0, false), db("postgres", "e", 2.0, false)];
        // Seen at these sizes, but `c` was 1 GB and `d` was 0.1 GB when first seen: they grew most.
        let mut p = known(&dbs);
        p.seen.get_mut("postgres/c").unwrap().bytes = GB;
        p.seen.get_mut("postgres/d").unwrap().bytes = GB / 10;
        let a = decide(&dbs, &[], &["postgres".into()], &l, None, &p);
        assert_eq!(caps(&a), vec!["postgres/c", "postgres/d", "postgres/a", "postgres/b"]);
        assert!(text_of(&a, "total").contains("grew most"));
        // A database that appeared since the last look counts all of its size as growth: first.
        let mut dbs2 = dbs.to_vec();
        dbs2.push(db("postgres", "bench", 9.0, false));
        let a = decide(&dbs2, &[], &["postgres".into()], &l, None, &known(&dbs));
        assert_eq!(caps(&a)[0], "postgres/bench");
        // Nothing grew: the largest first, as before.
        assert_eq!(caps(&dw(&dbs, 0, &l, None)), vec!["postgres/a", "postgres/b", "postgres/c"]);
        let a = dw(&[db("postgres", "a", 1.0, false)], 22 * GB, &l, None);
        assert_eq!(warns(&a), vec!["total"]);
        // A MySQL database the pass can't cap is never subtracted as if it had been: the PostgreSQL ones go.
        let mixed = [db("mysql", "m", 30.0, false), db("postgres", "p", 15.0, false), db("postgres", "q", 8.0, false)];
        let a = dw(&mixed, 0, &Limits { per_db_cap: 100 * GB, ..l.clone() }, None);
        assert_eq!(caps(&a), vec!["postgres/p", "postgres/q"]);
    }

    /// A container's total is the larger of its databases and its volume (temp files and WAL are only in the
    /// volume); only measured containers count; a big OpenSearch volume never caps PostgreSQL (item 12).
    #[test]
    fn totals_count_the_volume_and_only_measured_containers() {
        let dbs = [db("postgres", "a", 15.0, false)];
        let v = [
            Vol { name: "forge-opensearch".into(), key: "opensearch".into(), bytes: 10 * GB, counts: false, running: true },
            Vol { name: "forge-postgres".into(), key: "postgres".into(), bytes: 40 * GB, counts: true, running: true },
        ];
        let t = container_totals(&dbs, &v, &["postgres".into()]);
        assert_eq!(t, [("postgres".to_string(), 40 * GB)].into());
        assert_eq!(signature(&v, &["postgres".into()]), "postgres:db+vol");
        assert_eq!(signature(&[], &["postgres".into(), "mysql".into()]), "mysql:db,postgres:db");
        let a = decide(&dbs, &v, &["postgres".into()], &Limits::default(), None, &known(&dbs));
        assert!(caps(&a).is_empty() && stopped(&a).is_empty(), "{a:?}");
        assert!(warns(&a).contains(&"total".to_string()), "40 GB counted, over the 20 GB line");
    }

    #[test]
    fn free_space() {
        let l = Limits::default();
        let f = |g: u64| Free { label: "C: drive (Windows)".into(), bytes: g * GB };
        assert!(dw(&[], 0, &l, Some(&f(31))).is_empty());
        let a = dw(&[], 0, &l, Some(&f(29)));
        assert_eq!((warns(&a), stops(&a)), (vec!["disk-low".to_string()], 0));
        let a = dw(&[], 0, &l, Some(&f(9)));
        assert_eq!((warns(&a), stops(&a)), (vec!["disk-critical".to_string()], 1));
        let Action::StopAll { text } = &a[0] else { panic!() };
        assert!(text.starts_with("C: drive (Windows) has only 9.0 GB free") && text.contains("Your data is kept"), "{text}");
        assert!(dw(&[], 0, &l, None).is_empty());
    }

    #[test]
    fn first_sight_over_the_cap_is_a_warning_with_a_baseline() {
        let l = Limits::default();
        let big = [db("postgres", "storefront_dedup_keys", 27.0, false)];
        let m = ["postgres".to_string()];
        let a = decide(&big, &[], &m, &l, None, &Past::default());
        assert!(caps(&a).is_empty());
        assert_eq!(baselines(&a), vec![("postgres/storefront_dedup_keys".to_string(), 27 * GB)]);
        assert_eq!(
            text_of(&a, "db:postgres/storefront_dedup_keys"),
            "Database storefront_dedup_keys (PostgreSQL, not made by Forge) is already 27 GB, over its 20 GB limit; it becomes read-only if it grows past 29.7 GB or when you choose."
        );
        let mut past = known(&big);
        past.baselines.insert("postgres/storefront_dedup_keys".into(), 27 * GB);
        let a = decide(&[db("postgres", "storefront_dedup_keys", 29.5, false)], &[], &m, &l, None, &past);
        assert!(caps(&a).is_empty() && baselines(&a).is_empty(), "{a:?}");
        let a = decide(&[db("postgres", "storefront_dedup_keys", 29.8, false)], &[], &m, &l, None, &past);
        assert_eq!(caps(&a), vec!["postgres/storefront_dedup_keys"]);
        assert_eq!(grace_line(2 * GB), 3 * GB);
        assert_eq!(grace_line(40 * GB), 44 * GB);
        // Seen before (under its cap), crossing now: capped at once.
        let a = decide(&[db("postgres", "a", 21.0, false)], &[], &m, &l, None, &known(&[db("postgres", "a", 3.0, false)]));
        assert_eq!((caps(&a), baselines(&a)), (vec!["postgres/a".to_string()], vec![]));
        // Same name, another oid (dropped and made again): a new database, in a container seen before: no grace.
        let mut again = db("postgres", "storefront_dedup_keys", 27.0, false);
        again.oid = Some(99);
        let a = decide(&[again], &[], &m, &l, None, &known(&big));
        assert_eq!(caps(&a), vec!["postgres/storefront_dedup_keys"]);
    }

    /// Created by hand between two looks (the container was measured before): capped at once.
    #[test]
    fn a_late_database_gets_no_grace() {
        let l = Limits::default();
        let past = known(&[db("postgres", "storefront_dev", 0.1, false)]);
        let a = decide(&[db("postgres", "storefront_dev", 0.1, false), db("postgres", "bench", 25.0, false)], &[], &["postgres".into()], &l, None, &past);
        assert_eq!(caps(&a), vec!["postgres/bench"]);
        assert!(baselines(&a).is_empty());
    }

    #[test]
    fn the_total_cap_or_a_low_disk_ends_the_grace() {
        let l = Limits::default();
        let m = ["postgres".to_string()];
        let a = decide(&[db("postgres", "big", 51.0, false)], &[], &m, &l, None, &Past::default());
        assert_eq!(caps(&a), vec!["postgres/big"]);
        assert!(baselines(&a).is_empty());
        let v = [Vol { name: "forge-postgres".into(), key: "postgres".into(), bytes: 55 * GB, counts: true, running: true }];
        assert_eq!(caps(&decide(&[db("postgres", "big", 25.0, false)], &v, &m, &l, None, &Past::default())), vec!["postgres/big"]);
        let low = Free { label: "C: drive (Windows)".into(), bytes: 25 * GB };
        let a = decide(&[db("postgres", "big", 25.0, false)], &[], &m, &l, Some(&low), &Past::default());
        assert_eq!(caps(&a), vec!["postgres/big"]);
        assert!(warns(&a).contains(&"disk-low".to_string()));
        let ok = Free { label: "C: drive (Windows)".into(), bytes: 300 * GB };
        assert!(caps(&decide(&[db("postgres", "big", 25.0, false)], &[], &m, &l, Some(&ok), &Past::default())).is_empty());
    }

    fn at(id: &str, stage: u8, base: f64) -> Past {
        Past { capped: [(id.to_string(), Capped { base: g(base), stage, ..Default::default() })].into(), seen_containers: ["postgres".to_string()].into(), ..Default::default() }
    }

    /// read-only -> sessions ended -> closed -> container stopped, one stage per look that it still grows (item 3).
    #[test]
    fn the_escalation_ladder() {
        let l = Limits { total_warn: 1000 * GB, total_cap: 1000 * GB, ..Limits::default() };
        let m = ["postgres".to_string()];
        let d = |x: f64| db("postgres", "bench", x, true);
        let id = "postgres/bench";
        // Capped at 21 GB, now 21.5: under 1 GB more, just the warning.
        let a = decide(&[d(21.5)], &[], &m, &l, None, &at(id, CAPPED, 21.0));
        assert!(stopped(&a).is_empty() && !a.iter().any(|x| matches!(x, Action::EndSessions { .. })));
        // 22.5: grew past 1 GB -> sessions ended.
        let a = decide(&[d(22.5)], &[], &m, &l, None, &at(id, CAPPED, 21.0));
        assert!(a.iter().any(|x| matches!(x, Action::EndSessions { name, .. } if name == "bench")));
        assert!(text_of(&a, "db:postgres/bench").contains("Forge ended its sessions"));
        // Next look, still growing (more than 128 MB): closed, not the whole container.
        let a = decide(&[d(22.8)], &[], &m, &l, None, &at(id, ENDED, 22.5));
        assert_eq!((closes(&a), stopped(&a)), (vec!["bench".to_string()], vec![]));
        assert!(a.iter().any(|x| matches!(x, Action::Close { stage: CLOSED, .. })));
        assert!(text_of(&a, "db:postgres/bench").contains("not even an administrator's"));
        // Closed and still growing: now the container stops.
        let mut closed = d(23.0);
        closed.closed = true;
        let mut p = at(id, CLOSED, 22.8);
        p.closed.insert(id.into());
        let a = decide(&[closed.clone()], &[], &m, &l, None, &p);
        assert_eq!(stopped(&a), vec!["postgres"]);
        assert!(a.iter().any(|x| matches!(x, Action::StopContainer { dbs, .. } if dbs == &vec![(id.to_string(), g(23.0))])));
        assert!(text_of(&a, "db:postgres/bench").contains("Forge stopped PostgreSQL. Your data is kept"));
        // Closed and not growing: nothing more.
        closed.bytes = g(22.85);
        assert!(stopped(&decide(&[closed], &[], &m, &l, None, &p)).is_empty());
        // Not growing any more after its sessions were ended: no close.
        assert!(closes(&decide(&[d(22.55)], &[], &m, &l, None, &at(id, ENDED, 22.5))).is_empty());
        // A role-level override is named.
        let mut leaky = d(23.0);
        leaky.overridden = true;
        assert!(text_of(&decide(&[leaky], &[], &m, &l, None, &at(id, CAPPED, 21.0)), "db:postgres/bench").contains("role-level setting"));
    }

    /// A cap removed outside Forge (`ALTER DATABASE … RESET` by the database's owner) is applied again, one stage
    /// up; one only Forge's window can lift (item 2a).
    #[test]
    fn a_cap_removed_outside_forge_comes_back_a_stage_up() {
        let l = Limits { total_warn: 1000 * GB, total_cap: 1000 * GB, ..Limits::default() };
        let m = ["postgres".to_string()];
        let id = "postgres/bench";
        let open = db("postgres", "bench", 21.0, false);
        let a = decide(std::slice::from_ref(&open), &[], &m, &l, None, &at(id, CAPPED, 21.0));
        assert!(a.iter().any(|x| matches!(x, Action::Cap { stage: ENDED, .. })), "{a:?}");
        assert!(closes(&a).is_empty() && stopped(&a).is_empty());
        let t = text_of(&a, "db:postgres/bench");
        assert!(t.contains("the limit was removed outside Forge; raise it in Forge's Databases page") && t.contains("ended its sessions"), "{t}");
        assert!(!a.iter().any(|x| matches!(x, Action::Lifted { .. })), "never read as released");
        // From stage 1: capped again and closed; from stage 2: and the container stops.
        let a = decide(std::slice::from_ref(&open), &[], &m, &l, None, &at(id, ENDED, 21.0));
        assert_eq!((caps(&a).len(), closes(&a).len(), stopped(&a).len()), (1, 1, 0));
        let a = decide(std::slice::from_ref(&open), &[], &m, &l, None, &at(id, CLOSED, 21.0));
        assert_eq!((caps(&a).len(), closes(&a).len(), stopped(&a).len()), (1, 1, 1));
        // Opened again outside Forge after Forge closed it: closed again and stopped.
        let mut p = at(id, CLOSED, 21.0);
        p.closed.insert(id.into());
        let a = decide(&[db("postgres", "bench", 21.0, true)], &[], &m, &l, None, &p);
        assert_eq!((closes(&a).len(), stopped(&a).len()), (1, 1));
        // Forge's own close that never landed (closed recorded, stage still 1): closed again, no stop.
        let mut p = at(id, ENDED, 21.0);
        p.closed.insert(id.into());
        let a = decide(&[db("postgres", "bench", 21.0, true)], &[], &m, &l, None, &p);
        assert_eq!((closes(&a).len(), stopped(&a).len()), (1, 0));
    }

    /// Forge's own change that didn't land (pending) is made again; a lift asked from the window that landed is
    /// dropped; the intent read back as read-only is Forge's cap (item 10).
    #[test]
    fn intents_are_reconciled() {
        let l = Limits { total_warn: 1000 * GB, total_cap: 1000 * GB, ..Limits::default() };
        let m = ["postgres".to_string()];
        let id = "postgres/bench";
        let with = |pending: bool, lifting: bool| Past { capped: [(id.to_string(), Capped { base: g(21.0), stage: CAPPED, pending, lifting })].into(), ..Default::default() };
        let a = decide(&[db("postgres", "bench", 21.0, false)], &[], &m, &l, None, &with(true, false));
        assert!(a.iter().any(|x| matches!(x, Action::Cap { stage: CAPPED, .. })) && !text_of(&a, "db:postgres/bench").contains("outside Forge"), "{a:?}");
        let a = decide(&[db("postgres", "bench", 21.0, true)], &[], &m, &l, None, &with(true, false));
        assert!(a.contains(&Action::Confirm { id: id.into() }) && caps(&a).is_empty());
        let a = decide(&[db("postgres", "bench", 21.0, false)], &[], &m, &l, None, &with(false, true));
        assert_eq!(a, vec![Action::Lifted { id: id.into() }]);
        let a = decide(&[db("postgres", "bench", 21.0, true)], &[], &m, &l, None, &with(false, true));
        assert!(a.contains(&Action::Confirm { id: id.into() }) && caps(&a).is_empty());
    }

    /// Slow growth: the total compared with its base (when it crossed), not with the last look (item 1).
    #[test]
    fn slow_growth_past_the_total_base_is_acted_on() {
        let l = Limits::default();
        let m = ["postgres".to_string()];
        // The growth is in `postgres` (temp tables of a superuser session): it can't be capped.
        let dbs = |maint: f64| vec![db("postgres", "postgres", maint, false), db("postgres", "app_dev", 2.0, false)];
        let first = dbs(48.0);
        let p0 = known(&first);
        let a = decide(&first, &[], &m, &l, None, &p0);
        let Some(Some(base)) = total_base(&a) else { panic!("{a:?}") };
        assert_eq!(base.base, 50 * GB);
        assert!(caps(&a).is_empty() && stopped(&a).is_empty(), "app_dev is within the room left");
        let p1 = Past { total: Some(base.clone()), ..p0.clone() };
        // +2 GB: under base + 2.5 GB: nothing, base kept.
        let a = decide(&dbs(50.0), &[], &m, &l, None, &p1);
        assert!(stopped(&a).is_empty() && total_base(&a).is_none(), "{a:?}");
        // +4 GB since the base, though only 2 GB since the last look: nothing that can be capped grew -> stop.
        let a = decide(&dbs(52.0), &[], &m, &l, None, &p1);
        assert_eq!(stopped(&a), vec!["postgres"]);
        assert_eq!(total_base(&a).unwrap().unwrap().base, 54 * GB);
        // A database that can be capped grew instead: it is capped, the container keeps running.
        let grown = vec![db("postgres", "postgres", 48.0, false), db("postgres", "app_dev", 6.0, false)];
        let a = decide(&grown, &[], &m, &l, None, &p1);
        assert_eq!((caps(&a), stopped(&a)), (vec!["postgres/app_dev".to_string()], vec![]));
        // Measured another way (the volume is known now): a new base, nothing done this look (item 7).
        let v = [Vol { name: "forge-postgres".into(), key: "postgres".into(), bytes: 60 * GB, counts: true, running: true }];
        let a = decide(&dbs(48.0), &v, &m, &l, None, &p1);
        assert!(stopped(&a).is_empty() && caps(&a).is_empty(), "{a:?}");
        assert_eq!(total_base(&a).unwrap().unwrap().sig, "postgres:db+vol");
        // Back under the cap: the base is dropped.
        assert_eq!(total_base(&decide(&dbs(10.0), &[], &m, &l, None, &p1)), Some(None));
    }

    /// Kinds with no read-only switch: warned at two thirds of the per-volume cap, then a base, then a stop.
    #[test]
    fn volumes_of_other_kinds_have_their_own_ladder() {
        let l = Limits::default();
        let v = |gbs: u64, running: bool| vec![Vol { name: "forge-mysql".into(), key: "mysql".into(), bytes: gbs * GB, counts: false, running }];
        let a = decide(&[], &v(21, true), &[], &l, None, &Past::default());
        assert!(text_of(&a, "vol:forge-mysql").contains("over the warning line of 20 GB"), "{a:?}");
        let a = decide(&[], &v(31, true), &[], &l, None, &Past::default());
        assert!(a.contains(&Action::VolBase { name: "forge-mysql".into(), bytes: Some(31 * GB) }) && stopped(&a).is_empty());
        assert!(text_of(&a, "vol:forge-mysql").contains("no read-only switch"));
        let p = Past { vols: [("forge-mysql".to_string(), 31 * GB)].into(), ..Default::default() };
        assert!(stopped(&decide(&[], &v(32, true), &[], &l, None, &p)).is_empty());
        let a = decide(&[], &v(33, true), &[], &l, None, &p);
        assert_eq!(stopped(&a), vec!["mysql"]);
        assert!(a.iter().any(|x| matches!(x, Action::StopContainer { id, .. } if id == "vol:forge-mysql")));
        assert!(stopped(&decide(&[], &v(40, false), &[], &l, None, &p)).is_empty(), "not running: nothing to stop");
        assert!(decide(&[], &v(25, true), &[], &l, None, &p).contains(&Action::VolBase { name: "forge-mysql".into(), bytes: None }));
        // A PostgreSQL volume never gets this ladder (its databases and the total do).
        let pg = [Vol { name: "forge-postgres-16".into(), key: "postgres@16".into(), bytes: 40 * GB, counts: false, running: false }];
        let a = decide(&[], &pg, &[], &l, None, &Past::default());
        assert!(stopped(&a).is_empty() && warns(&a) == vec!["vol:forge-postgres-16".to_string()]);
    }

    #[test]
    fn setting_round_trip_and_checks() {
        assert_eq!(Limits::from_setting(None), Limits::default());
        let s = patch(None, &json!({"perDatabaseCapGb": 30, "databases": {"postgres/a_dev": {"capGb": 80}}})).unwrap();
        let l = Limits::from_setting(Some(&s));
        assert_eq!((l.per_db_cap, l.cap_of("postgres/a_dev"), l.warn_of("postgres/a_dev")), (30 * GB, 80 * GB, 5 * GB));
        assert_eq!(l.view()["databases"]["postgres/a_dev"]["capGb"], 80.0);
        assert_eq!(l.view()["perVolumeCapGb"], 30.0);
        let s = patch(Some(&s), &json!({"databases": {"postgres/a_dev": {"capGb": null}}})).unwrap();
        assert!(Limits::from_setting(Some(&s)).overrides.is_empty());
        let s = patch(Some(&s), &json!({"perDatabaseCapGb": null})).unwrap();
        assert_eq!(Limits::from_setting(Some(&s)).per_db_cap, 20 * GB);
        assert!(patch(None, &json!({"totalCapGb": -1})).is_err());
        assert!(patch(None, &json!({"totalCapGb": 0})).is_err());
        assert!(patch(None, &json!({"totalCapGb": "x"})).is_err());
        assert!(patch(None, &json!({"databases": {"nodash": {"capGb": 1}}})).is_err());
        assert!(patch(None, &json!({"minFreeCriticalGb": 50, "minFreeWarnGb": 40})).is_err());
        assert!(patch(None, &json!({"minFreeCriticalGb": 30})).unwrap_err().contains("must be below minFreeWarnGb"), "equal is refused too");
        assert!(patch(None, &json!({"perDatabaseCapGb": 4})).unwrap_err().contains("perDatabaseWarnGb (5.0 GB) must be below perDatabaseCapGb (4.0 GB)"));
        assert!(patch(None, &json!({"totalWarnGb": 60})).is_err());
        assert!(patch(None, &json!({"databases": {"postgres/a": {"warnGb": 9, "capGb": 8}}})).is_err());
        assert!(patch(None, &json!({"databases": {"postgres/a": {"capGb": 1}}})).is_ok(), "a small cap alone is fine");
        // tempFileGb: a whole number 1..=2047, never silently 20 (item 13).
        for bad in [json!(0.5), json!(0.1), json!(1.5), json!(0), json!(2048), json!(-1)] {
            assert!(patch(None, &json!({"tempFileGb": bad})).unwrap_err().contains("from 1 to 2047"), "{bad}");
        }
        assert_eq!(Limits::from_setting(Some(&patch(None, &json!({"tempFileGb": 1})).unwrap())).temp_file_gb, 1);
        assert!(patch(None, &json!({"tempFileGb": 2047})).is_ok());
        assert!(patch(None, &json!({"perVolumeCapGb": 50})).is_ok());
        assert_eq!(Limits::from_setting(Some(&json!({"totalCapGb": -3, "tempFileGb": 0}))).total_cap, 50 * GB);
    }
}
