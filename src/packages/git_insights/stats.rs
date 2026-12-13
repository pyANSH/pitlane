//! Pure parts of the insights: calendar days, the numbers (frequency per day / week / profile / project / host,
//! streaks, busiest hours, top projects) and the commit graph's lanes. No git, no database: tests feed rows.

use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

/// One local commit as stored.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Row {
    pub project: String,
    pub host: String,
    pub profile: String,
    pub email: String,
    /// Unix seconds.
    pub at: i64,
    /// The author's UTC offset in minutes.
    pub tz: i32,
}

/// Commits a host counted for an account on one day.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct RemoteDay {
    pub host: String,
    pub profile: String,
    pub day: i64,
    pub count: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Filter {
    pub profile: Option<String>,
    pub host: Option<String>,
    pub project: Option<String>,
    /// Day indexes (days since 1970-01-01), inclusive.
    pub since: Option<i64>,
    pub until: Option<i64>,
}

impl Filter {
    fn keeps(&self, r: &Row) -> bool {
        let d = day_of(r.at, r.tz);
        self.profile.as_ref().is_none_or(|p| &r.profile == p)
            && self.host.as_ref().is_none_or(|h| &r.host == h)
            && self.project.as_ref().is_none_or(|p| &r.project == p)
            && self.since.is_none_or(|s| d >= s)
            && self.until.is_none_or(|u| d <= u)
    }
    fn keeps_remote(&self, r: &RemoteDay) -> bool {
        self.project.is_none()
            && self.profile.as_ref().is_none_or(|p| &r.profile == p)
            && self.host.as_ref().is_none_or(|h| &r.host == h)
            && self.since.is_none_or(|s| r.day >= s)
            && self.until.is_none_or(|u| r.day <= u)
    }
}

/// Days since 1970-01-01 of a moment in the author's own time.
pub fn day_of(at: i64, tz_minutes: i32) -> i64 {
    (at + tz_minutes as i64 * 60).div_euclid(86_400)
}

/// The author's local hour (0-23).
pub fn hour_of(at: i64, tz_minutes: i32) -> usize {
    ((at + tz_minutes as i64 * 60).rem_euclid(86_400) / 3600) as usize
}

/// 0 = Sunday.
pub fn weekday(day: i64) -> usize {
    (day + 4).rem_euclid(7) as usize
}

/// `YYYY-MM-DD` of a day index (Howard Hinnant's civil_from_days).
pub fn date(day: i64) -> String {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{:02}-{:02}", if m <= 2 { y + 1 } else { y }, m, d)
}

/// The day index of `YYYY-MM-DD`.
pub fn day_index(s: &str) -> Option<i64> {
    let mut p = s.trim().splitn(3, '-');
    let (y, m, d): (i64, i64, i64) = (p.next()?.parse().ok()?, p.next()?.parse().ok()?, p.next()?.get(..2)?.parse().ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Streaks {
    pub current: u32,
    pub longest: u32,
    /// The day the longest streak ended.
    pub longest_end: Option<String>,
}

/// Streaks over days with commits; `today` counts as not yet broken when it has none (yesterday's streak holds).
pub fn streaks(days: &[i64], today: i64) -> Streaks {
    let mut v: Vec<i64> = days.to_vec();
    v.sort_unstable();
    v.dedup();
    let (mut longest, mut end, mut run) = (0u32, None, 0u32);
    for (i, d) in v.iter().enumerate() {
        run = if i > 0 && v[i - 1] == d - 1 { run + 1 } else { 1 };
        if run >= longest {
            longest = run;
            end = Some(*d);
        }
    }
    let mut current = 0u32;
    let mut d = if v.binary_search(&today).is_ok() { today } else { today - 1 };
    while v.binary_search(&d).is_ok() {
        current += 1;
        d -= 1;
    }
    Streaks { current, longest, longest_end: end.map(date) }
}

fn ranked(m: HashMap<String, u32>) -> Vec<Value> {
    let mut v: Vec<(String, u32)> = m.into_iter().filter(|(k, _)| !k.is_empty()).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v.into_iter().map(|(name, count)| json!({"name": name, "count": count})).collect()
}

/// Everything the Insights page and `commit_stats` show. `today`: the day index of now; the calendar covers `weeks`
/// weeks ending this week (Sunday first). Remote days count where they are more than the local commits of that day
/// on that host (commits pushed from this computer are in both).
pub fn stats(rows: &[Row], remote: &[RemoteDay], f: &Filter, today: i64, weeks: u32, names: &HashMap<String, String>) -> Value {
    let rows: Vec<&Row> = rows.iter().filter(|r| f.keeps(r)).collect();
    let mut per_day: BTreeMap<i64, u32> = BTreeMap::new();
    let mut per_day_host: HashMap<(i64, String), u32> = HashMap::new();
    let (mut by_profile, mut by_project, mut by_host): (HashMap<String, u32>, HashMap<String, u32>, HashMap<String, u32>) = Default::default();
    let mut hours = [0u32; 24];
    let mut wdays = [0u32; 7];
    for r in &rows {
        let d = day_of(r.at, r.tz);
        *per_day.entry(d).or_default() += 1;
        *per_day_host.entry((d, r.host.clone())).or_default() += 1;
        *by_profile.entry(if r.profile.is_empty() { "other".into() } else { r.profile.clone() }).or_default() += 1;
        *by_project.entry(names.get(&r.project).cloned().unwrap_or_else(|| r.project.clone())).or_default() += 1;
        *by_host.entry(if r.host.is_empty() { "local only".into() } else { r.host.clone() }).or_default() += 1;
        hours[hour_of(r.at, r.tz)] += 1;
        wdays[weekday(d)] += 1;
    }
    // Remote: (day, host) -> the most the host saw that day.
    let mut remote_dh: HashMap<(i64, String), (u32, String)> = HashMap::new();
    for r in remote.iter().filter(|r| f.keeps_remote(r)) {
        let e = remote_dh.entry((r.day, r.host.clone())).or_insert((0, r.profile.clone()));
        e.0 += r.count;
    }
    let mut extra = 0u32;
    for ((d, h), (n, prof)) in remote_dh {
        let local = per_day_host.get(&(d, h.clone())).copied().unwrap_or(0);
        if n > local {
            let x = n - local;
            extra += x;
            *per_day.entry(d).or_default() += x;
            *by_host.entry(h).or_default() += x;
            *by_profile.entry(if prof.is_empty() { "other".into() } else { prof }).or_default() += x;
            wdays[weekday(d)] += x;
        }
    }
    let total: u32 = per_day.values().sum();
    // Calendar: `weeks` columns ending with the week of `today`.
    let start = today - weekday(today) as i64 - (weeks.max(1) as i64 - 1) * 7;
    let calendar: Vec<Value> = (start..=today).map(|d| json!({"day": date(d), "count": per_day.get(&d).copied().unwrap_or(0)})).collect();
    let max_day = per_day.range(start..=today).map(|(_, n)| *n).max().unwrap_or(0);
    let mut weekly: BTreeMap<i64, u32> = BTreeMap::new();
    for (d, n) in per_day.range(start..=today) {
        *weekly.entry(d - weekday(*d) as i64).or_default() += n;
    }
    let weeks_v: Vec<Value> = (0..weeks.max(1) as i64).map(|i| start + i * 7).map(|w| json!({"week": date(w), "count": weekly.get(&w).copied().unwrap_or(0)})).collect();
    let days: Vec<i64> = per_day.iter().filter(|(_, n)| **n > 0).map(|(d, _)| *d).collect();
    let busiest_hour = (0..24).max_by_key(|h| (hours[*h], 24 - h)).filter(|h| hours[*h] > 0);
    let busiest_day = (0..7).max_by_key(|d| (wdays[*d], 7 - d)).filter(|d| wdays[*d] > 0);
    let top = ranked(by_project.clone()).into_iter().take(5).collect::<Vec<_>>();
    json!({
        "total": total,
        "remoteExtra": extra,
        "activeDays": days.len(),
        "today": date(today),
        "calendar": calendar,
        "calendarMax": max_day,
        "weeks": weeks_v,
        "byProfile": ranked(by_profile),
        "byProject": ranked(by_project),
        "byHost": ranked(by_host),
        "byHour": hours,
        "byWeekday": wdays,
        "busiestHour": busiest_hour,
        "busiestWeekday": busiest_day.map(|d| ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"][d]),
        "streak": streaks(&days, today),
        "topProjects": top,
    })
}

// the graph -----------------------------------------------------------------------------------------------------------

/// One row of the commit graph: the commit's lane, lanes passing by, lanes merging into it from above and lanes it
/// continues into below (its parents).
#[derive(Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Lane {
    pub col: usize,
    /// Lanes drawn straight through this row.
    pub pass: Vec<usize>,
    /// Lanes ending at this commit from the row above (its children's lines).
    pub into: Vec<usize>,
    /// Lanes leaving it downwards (one per parent).
    pub out: Vec<usize>,
}

/// Lanes for commits in topological order, newest first: `(sha, parents)`.
pub fn lanes(commits: &[(String, Vec<String>)]) -> Vec<Lane> {
    let mut active: Vec<Option<String>> = vec![];
    let mut out = vec![];
    for (sha, parents) in commits {
        let into: Vec<usize> = active.iter().enumerate().filter(|(_, s)| s.as_deref() == Some(sha.as_str())).map(|(i, _)| i).collect();
        let col = match into.first() {
            Some(c) => *c,
            None => match active.iter().position(|s| s.is_none()) {
                Some(i) => i,
                None => {
                    active.push(None);
                    active.len() - 1
                }
            },
        };
        for i in &into {
            active[*i] = None;
        }
        let pass: Vec<usize> = active.iter().enumerate().filter(|(i, s)| s.is_some() && *i != col).map(|(i, _)| i).collect();
        let mut outs = vec![];
        for (k, p) in parents.iter().enumerate() {
            if let Some(i) = active.iter().position(|s| s.as_deref() == Some(p.as_str())) {
                // Another lane already waits for this parent: join it.
                outs.push(i);
                continue;
            }
            let i = if k == 0 {
                col
            } else {
                match active.iter().enumerate().position(|(i, s)| s.is_none() && i != col) {
                    Some(i) => i,
                    None => {
                        active.push(None);
                        active.len() - 1
                    }
                }
            };
            active[i] = Some(p.clone());
            outs.push(i);
        }
        while active.last().is_some_and(|s| s.is_none()) {
            active.pop();
        }
        out.push(Lane { col, pass, into, out: outs });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(20_000), "2024-10-04");
        for d in [-1, 0, 59, 11_016, 20_000, 20_800] {
            assert_eq!(day_index(&date(d)), Some(d));
        }
        assert_eq!(weekday(0), 4);
        assert_eq!(day_of(86_399, 0), 0);
        assert_eq!(day_of(86_399, 60), 1);
        assert_eq!(hour_of(3600 * 23 + 10, 120), 1);
    }

    #[test]
    fn streak_rules() {
        let s = streaks(&[10, 11, 12, 20, 21], 21);
        assert_eq!((s.current, s.longest), (2, 3));
        // Nothing yet today: yesterday's streak still counts.
        assert_eq!(streaks(&[19, 20], 21).current, 2);
        assert_eq!(streaks(&[18], 21).current, 0);
        assert_eq!(streaks(&[], 21), Streaks::default());
    }

    #[test]
    fn numbers() {
        let today = day_index("2026-12-13").unwrap();
        let at = |d: i64, h: i64| d * 86_400 + h * 3600;
        let row = |p: &str, h: &str, prof: &str, d: i64, hr: i64| Row { project: p.into(), host: h.into(), profile: prof.into(), email: "a@b".into(), at: at(d, hr), tz: 0 };
        let rows = vec![row("api", "github.com", "work", today, 10), row("api", "github.com", "work", today, 10), row("web", "gitlab.com", "home", today - 1, 22), row("web", "", "home", today - 400, 3)];
        let remote = vec![RemoteDay { host: "github.com".into(), profile: "work".into(), day: today, count: 5 }, RemoteDay { host: "github.com".into(), profile: "work".into(), day: today - 2, count: 1 }];
        let names: HashMap<String, String> = [("api".to_string(), "API".to_string())].into();
        let s = stats(&rows, &remote, &Filter::default(), today, 52, &names);
        // 4 local + (5 - 2) + 1 remote extra.
        assert_eq!((s["total"].as_u64(), s["remoteExtra"].as_u64()), (Some(8), Some(4)));
        assert_eq!(s["streak"]["current"], 3);
        assert_eq!(s["busiestHour"], 10);
        assert_eq!(s["byProject"][0], json!({"name": "API", "count": 2}));
        assert_eq!(s["byHost"][0]["name"], "github.com");
        assert_eq!(s["calendar"].as_array().unwrap().last().unwrap(), &json!({"day": "2026-12-13", "count": 5}));
        assert_eq!(s["calendar"].as_array().unwrap().len() as i64, 51 * 7 + weekday(today) as i64 + 1);
        // Filters: a project drops remote counts; a profile keeps only its own.
        let f = Filter { project: Some("web".into()), ..Default::default() };
        assert_eq!(stats(&rows, &remote, &f, today, 52, &names)["total"], 2);
        let f = Filter { profile: Some("home".into()), since: Some(today - 30), ..Default::default() };
        assert_eq!(stats(&rows, &remote, &f, today, 52, &names)["total"], 1);
    }

    #[test]
    fn graph_lanes() {
        // d (merge of c and b) -> c -> a ; b -> a
        let c = |s: &str, p: &[&str]| (s.to_string(), p.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        let l = lanes(&[c("d", &["c", "b"]), c("c", &["a"]), c("b", &["a"]), c("a", &[])]);
        assert_eq!(l[0], Lane { col: 0, pass: vec![], into: vec![], out: vec![0, 1] });
        assert_eq!(l[1], Lane { col: 0, pass: vec![1], into: vec![0], out: vec![0] });
        // b: its lane; its parent a already waits in lane 0, so it joins it.
        assert_eq!(l[2], Lane { col: 1, pass: vec![0], into: vec![1], out: vec![0] });
        assert_eq!(l[3], Lane { col: 0, pass: vec![], into: vec![0], out: vec![] });
        // Two branch tips with no child: two lanes.
        let l = lanes(&[c("x", &["a"]), c("y", &["a"]), c("a", &[])]);
        assert_eq!((l[0].col, l[1].col, l[1].out.clone(), l[2].into.clone()), (0, 1, vec![0], vec![0]));
    }
}
