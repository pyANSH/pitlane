//! Parent projects (docs/PARENT-PROJECTS.md): a group's parent project, the family's places and one switch for where
//! the whole family runs. Built on the per-project functions (`layers` environments, `profiles` safety,
//! `Engine::switch_env` / `select_env`); nothing here reads or returns a value.
//!
//! The family of a group: its parent (when it has one) first, then its members. The parent is not a member: it keeps
//! its own apps and keys, and also gets the group's keys (`key_group`).

use super::layers;
use super::profiles::{self, Safety};
use crate::engine::{Engine, StartOpts};
use crate::store::{Group, Project};
use serde_json::{Value, json};
use std::path::{Component, PathBuf};

pub type R<T> = Result<T, String>;

// the parent ---------------------------------------------------------------------------------------------------------

/// A folder as its parts, for comparing (`/a/b/`, `/a/./b` and `C:\a\b` alike). Lexical only: no disk access.
fn parts(path: &str) -> Vec<String> {
    let p = PathBuf::from(path.replace('\\', "/"));
    let mut out: Vec<String> = vec![];
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str().to_string_lossy().into_owned()),
        }
    }
    out
}

/// `outer` holds `inner` at any depth (never the same folder).
pub fn contains(outer: &str, inner: &str) -> bool {
    let (o, i) = (parts(outer), parts(inner));
    !o.is_empty() && i.len() > o.len() && i.starts_with(&o)
}

/// The automatic rule: exactly one project outside every group (so never a member, never another group's project,
/// never another group's parent) whose folder holds every member's folder.
pub fn auto_parent(members: &[Project], all: &[Project], taken: &[String]) -> Option<String> {
    if members.is_empty() {
        return None;
    }
    let found: Vec<&Project> = all.iter().filter(|q| q.group_id.is_none() && !taken.contains(&q.id) && members.iter().all(|m| contains(&q.path, &m.path))).collect();
    (found.len() == 1).then(|| found[0].id.clone())
}

/// Sets the parent of each group that has none and that the person left alone, when the rule finds exactly one.
pub fn detect_parents(e: &Engine) {
    let want = e.store.groups_wanting_parent();
    if want.is_empty() {
        return;
    }
    let copies: Vec<String> = crate::instances::all(e).into_iter().map(|i| i.id).collect();
    let all: Vec<Project> = e.store.projects().into_iter().filter(|p| !copies.contains(&p.id)).collect();
    let mut taken: Vec<String> = e.store.groups().into_iter().filter_map(|g| g.parent).collect();
    let mut changed = false;
    for gid in want {
        let members: Vec<Project> = all.iter().filter(|p| p.group_id.as_deref() == Some(gid.as_str())).cloned().collect();
        if let Some(pid) = auto_parent(&members, &all, &taken)
            && e.store.set_group_parent(&gid, Some(&pid), false).is_ok()
        {
            let name = all.iter().find(|p| p.id == pid).map(|p| p.name.clone()).unwrap_or_default();
            e.store.add_event("group.parent", Some(&pid), Some(&format!("group:{gid}")), &format!("{name} is the parent of the group {gid} (its folder holds every member's)"));
            taken.push(pid);
            changed = true;
        }
    }
    if changed {
        e.bump();
    }
}

/// The group a project is the parent of.
pub fn parent_of(e: &Engine, pid: &str) -> Option<Group> {
    e.store.groups().into_iter().find(|g| g.parent.as_deref() == Some(pid))
}

/// The group whose shared keys a project gets: its own group, else the group it is the parent of.
pub fn key_group(e: &Engine, p: &Project) -> Option<String> {
    p.group_id.clone().or_else(|| parent_of(e, &p.id).map(|g| g.id))
}

pub fn group(e: &Engine, gid: &str) -> R<Group> {
    e.store.groups().into_iter().find(|g| g.id == gid).ok_or_else(|| format!("no group `{gid}`"))
}

/// The family: the parent first (when there is one), then the members.
pub fn members(e: &Engine, g: &Group) -> Vec<Project> {
    let mut v: Vec<Project> = g.parent.as_deref().and_then(|p| e.store.project(p)).into_iter().collect();
    v.extend(e.group_projects(&g.id));
    v
}

/// `members` by group id (empty for an unknown group).
pub fn members_of(e: &Engine, gid: &str) -> Vec<Project> {
    group(e, gid).map(|g| members(e, &g)).unwrap_or_default()
}

/// Where the family runs: the place every member runs in, `"mixed"` when they differ, null without members.
pub fn place_of(ms: &[Project]) -> Value {
    match ms.first() {
        None => Value::Null,
        Some(f) if ms.iter().all(|p| p.run_env == f.run_env) => json!(f.run_env),
        Some(_) => json!("mixed"),
    }
}

/// Every group with its parent, where the family runs and its members (parent first). The state's `groups[]`.
pub fn groups_view(e: &Engine) -> Vec<Value> {
    detect_parents(e);
    e.store
        .groups()
        .into_iter()
        .map(|g| {
            let ms = members(e, &g);
            let children: Vec<&str> = ms.iter().filter(|p| p.group_id.as_deref() == Some(g.id.as_str())).map(|p| p.id.as_str()).collect();
            json!({"id": g.id, "name": g.name, "parent": g.parent, "place": place_of(&ms), "members": ms.iter().map(|p| &p.id).collect::<Vec<_>>(), "children": children})
        })
        .collect()
}

/// `PUT /api/groups/:id {name?, parent?}`. `parent` (a project id, or null for none) is the person's choice: the
/// caller checks that it comes from the window. The parent is a project outside every group and no other's parent.
pub fn update_group(e: &Engine, gid: &str, b: &Value) -> R<Value> {
    let mut g = group(e, gid)?;
    if let Some(n) = b.get("name").and_then(|v| v.as_str()).map(str::trim).filter(|x| !x.is_empty()) {
        if n.chars().count() > 60 || n.chars().any(char::is_control) {
            return Err("give the group a name (up to 60 characters)".into());
        }
        g.name = n.to_string();
        e.store.insert_group(&g)?;
    }
    if let Some(v) = b.get("parent") {
        match v {
            Value::Null => e.store.set_group_parent(&g.id, None, true)?,
            Value::String(pid) => {
                let p = e.project(pid)?;
                if p.group_id.is_some() {
                    return Err(format!("{} is in a group: a parent is a project outside the group", p.name));
                }
                if crate::instances::get(e, &p.id).is_some() {
                    return Err(format!("{} is a copy on another branch: pick the project itself", p.name));
                }
                if let Some(o) = parent_of(e, &p.id).filter(|o| o.id != g.id) {
                    return Err(format!("{} is already the parent of {}", p.name, o.name));
                }
                e.store.set_group_parent(&g.id, Some(&p.id), true)?;
            }
            _ => return Err("parent: a project id, or null for none".into()),
        }
        e.store.add_event("group.parent", None, Some(&format!("group:{}", g.id)), &format!("the person set the parent of {}", g.name));
    }
    e.bump();
    let g = group(e, gid)?;
    Ok(json!({"ok": true, "id": g.id, "name": g.name, "parent": g.parent}))
}

// family places ------------------------------------------------------------------------------------------------------

fn has_place(e: &Engine, p: &Project, slug: &str) -> bool {
    layers::env_slugs(e, p).iter().any(|x| x == slug)
}

/// The family's name for a place: the first member's (parent first) that has it.
fn place_name(e: &Engine, ms: &[Project], slug: &str) -> String {
    ms.iter().find(|p| has_place(e, p, slug)).map(|p| layers::env_name(e, p, slug)).unwrap_or_else(|| layers::title_of(slug))
}

/// The slug of what someone said (slug or name) in the family: the first member that knows it.
fn find_place(e: &Engine, ms: &[Project], said: &str) -> Option<String> {
    ms.iter().find_map(|p| layers::find_env(e, p, said))
}

/// `GET /api/groups/:id/places`: every member's places by slug, each with its name, safety (the strictest a member
/// has), and which members have it and lack it; `place`: where the family runs.
pub fn places(e: &Engine, g: &Group) -> Value {
    let ms = members(e, g);
    let mut slugs: Vec<String> = vec![];
    for p in &ms {
        for s in layers::env_slugs(e, p) {
            if !slugs.contains(&s) {
                slugs.push(s);
            }
        }
    }
    let rank = |s: &str| ["dev", "staging", "prod"].iter().position(|x| *x == s).unwrap_or(3);
    slugs.sort_by_key(|s| rank(s));
    let list: Vec<Value> = slugs
        .iter()
        .map(|slug| {
            let (has, missing): (Vec<&Project>, Vec<&Project>) = ms.iter().partition(|p| has_place(e, p, slug));
            let safety = has.iter().map(|p| profiles::safety(e, &p.id, slug)).max().unwrap_or(profiles::default_safety(slug));
            json!({
                "slug": slug, "name": place_name(e, &ms, slug), "safety": safety,
                "safetyUnset": !has.is_empty() && has.iter().all(|p| profiles::safety_unset(e, &p.id, slug)),
                "has": has.iter().map(|p| &p.id).collect::<Vec<_>>(), "missing": missing.iter().map(|p| &p.id).collect::<Vec<_>>(),
                "runsHere": ms.iter().filter(|p| p.run_env == *slug).map(|p| &p.id).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({"group": g.id, "parent": g.parent, "members": ms.iter().map(|p| &p.id).collect::<Vec<_>>(), "places": list, "place": place_of(&ms)})
}

fn from_window() -> bool {
    crate::api::is_window_request() || crate::authority::is_person()
}

/// An agent can only make a place stricter: a safety below the new place's default is the person's (checked before
/// anything is added, so nothing is half done).
fn safety_allowed(slug: &str, safety: Option<&str>) -> R<()> {
    match safety.and_then(Safety::parse) {
        Some(s) if !from_window() && s < profiles::default_safety(slug) => Err(format!("{slug} would be {}: only the person can make a place less protected, in the Forge window", s.as_str())),
        _ => Ok(()),
    }
}

/// Adds `slug` to one member with the family's name, `base` (when the member has it) and `safety` (when given).
fn add_to(e: &Engine, p: &Project, name: &str, slug: &str, base: Option<&str>, safety: Option<&str>) -> R<()> {
    let base = base.filter(|b| has_place(e, p, b));
    layers::add_environment(e, p, name, Some(slug), base.map(|_| "combined"), base)?;
    if let Some(s) = safety {
        profiles::set(e, p, slug, &json!({"safety": s}), from_window())?;
    }
    Ok(())
}

/// `POST /api/groups/:id/places {name, safety?, base?}`: the place in every member that lacks it (same slug, name
/// and safety). Checked for every member first: nothing is added when one would refuse.
pub fn add_place(e: &Engine, g: &Group, name: &str, safety: Option<&str>, base: Option<&str>) -> R<Value> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
        return Err("give the place a name (up to 60 characters)".into());
    }
    let slug = layers::slug_of_name(name);
    if !layers::valid_slug(&slug) {
        return Err("start the name with a letter (letters, digits and spaces, up to 32)".into());
    }
    if let Some(s) = safety.filter(|s| Safety::parse(s).is_none()) {
        return Err(format!("safety `{s}`: local, shared or production"));
    }
    let ms = members(e, g);
    if ms.is_empty() {
        return Err(format!("{} has no projects", g.name));
    }
    let base = match base.filter(|b| !b.is_empty()) {
        Some(b) => Some(find_place(e, &ms, b).ok_or_else(|| format!("no member of {} has a place called {b}", g.name))?),
        None => None,
    };
    safety_allowed(&slug, safety)?;
    let (already, todo): (Vec<&Project>, Vec<&Project>) = ms.iter().partition(|p| has_place(e, p, &slug));
    for p in &todo {
        if let Some(other) = layers::name_clash(e, p, &slug, name) {
            return Err(format!("{name} is too close to {other} in {}: pick another name", p.name));
        }
    }
    let mut added: Vec<String> = vec![];
    for p in &todo {
        if let Err(m) = add_to(e, p, name, &slug, base.as_deref(), safety) {
            return Err(if added.is_empty() { m } else { format!("{m} (added to {} before this)", added.join(", ")) });
        }
        added.push(p.id.clone());
    }
    e.store.add_event("group.place-added", None, Some(&format!("group:{}", g.id)), &format!("{}: place {name} ({slug}) added to {} projects", g.name, added.len()));
    e.bump();
    Ok(json!({"ok": true, "slug": slug, "name": name, "added": added, "already": already.iter().map(|p| &p.id).collect::<Vec<_>>()}))
}

/// `POST /api/groups/:id/places/:slug/fill`: the place in the members that lack it, with the family's name, the
/// strictest safety a member chose for it, and its base where the member has that base too.
pub fn fill_place(e: &Engine, g: &Group, said: &str) -> R<Value> {
    let ms = members(e, g);
    let slug = find_place(e, &ms, said).ok_or_else(|| format!("no member of {} has a place called {said}", g.name))?;
    let name = place_name(e, &ms, &slug);
    let (has, todo): (Vec<&Project>, Vec<&Project>) = ms.iter().partition(|p| has_place(e, p, &slug));
    let chosen = has.iter().filter(|p| profiles::profile(e, &p.id, &slug).safety_set).map(|p| profiles::safety(e, &p.id, &slug)).max();
    let base = has.iter().find_map(|p| layers::bases_of(e, &p.id).get(&slug).cloned());
    safety_allowed(&slug, chosen.map(Safety::as_str))?;
    for p in &todo {
        if let Some(other) = layers::name_clash(e, p, &slug, &name) {
            return Err(format!("{name} is too close to {other} in {}: rename one first", p.name));
        }
    }
    let mut added: Vec<String> = vec![];
    for p in &todo {
        if let Err(m) = add_to(e, p, &name, &slug, base.as_deref(), chosen.map(Safety::as_str)) {
            return Err(if added.is_empty() { m } else { format!("{m} (added to {} before this)", added.join(", ")) });
        }
        added.push(p.id.clone());
    }
    if !added.is_empty() {
        e.store.add_event("group.place-filled", None, Some(&format!("group:{}", g.id)), &format!("{}: place {name} added to the rest ({})", g.name, added.join(", ")));
        e.bump();
    }
    Ok(json!({"ok": true, "slug": slug, "added": added}))
}

/// `PUT /api/groups/:id/places/:slug {name}`: the new name in every member that has the place.
pub fn rename_place(e: &Engine, g: &Group, said: &str, name: &str) -> R<Value> {
    let ms = members(e, g);
    let slug = find_place(e, &ms, said).ok_or_else(|| format!("no member of {} has a place called {said}", g.name))?;
    let name = name.trim();
    let todo: Vec<&Project> = ms.iter().filter(|p| has_place(e, p, &slug)).collect();
    for p in &todo {
        if let Some(other) = layers::name_clash(e, p, &slug, name) {
            return Err(format!("{name} is too close to {other} in {}: pick another name", p.name));
        }
    }
    let mut renamed = vec![];
    for p in todo {
        layers::rename_environment(e, p, &slug, name)?;
        renamed.push(p.id.clone());
    }
    Ok(json!({"ok": true, "slug": slug, "name": name, "renamed": renamed}))
}

/// `DELETE /api/groups/:id/places/:slug?confirm=<name>` (the window only: the route checks): every member's place
/// and its values. Refused for dev, for a place any member runs in, and when `confirm` isn't the place's name.
pub fn delete_place(e: &Engine, g: &Group, said: &str, confirm: &str) -> R<Value> {
    let ms = members(e, g);
    let slug = find_place(e, &ms, said).ok_or_else(|| format!("no member of {} has a place called {said}", g.name))?;
    let name = place_name(e, &ms, &slug);
    if slug == "dev" {
        return Err("dev stays: dev mode needs it".into());
    }
    if let Some(p) = ms.iter().find(|p| p.run_env == slug || e.running_env_of(&p.id).as_deref() == Some(slug.as_str())) {
        return Err(format!("{} runs in {name}: switch the family to another place first", p.name));
    }
    if !confirm.trim().eq_ignore_ascii_case(&name) && confirm.trim() != slug {
        return Err(format!("type the place's name ({name}) to delete it"));
    }
    let todo: Vec<&Project> = ms.iter().filter(|p| has_place(e, p, &slug)).collect();
    for p in &todo {
        let users: Vec<String> = layers::bases_of(e, &p.id).into_iter().filter(|(_, b)| *b == slug).map(|(x, _)| x).collect();
        if !users.is_empty() {
            return Err(format!("{} builds {} on {name}: change them first", p.name, users.join(", ")));
        }
    }
    let mut removed = 0;
    let mut from = vec![];
    for p in todo {
        removed += layers::delete_environment(e, p, &slug)?["removed"].as_u64().unwrap_or(0);
        from.push(p.id.clone());
    }
    e.store.add_event("group.place-removed", None, Some(&format!("group:{}", g.id)), &format!("{}: place {name} removed from {} projects", g.name, from.len()));
    Ok(json!({"ok": true, "slug": slug, "removedFrom": from, "removed": removed}))
}

// the switch ---------------------------------------------------------------------------------------------------------

fn blocker(p: &Project, kind: &str, message: &str, fix: &str) -> Value {
    json!({"project": p.id, "projectName": p.name, "kind": kind, "message": message, "fix": fix})
}

/// `POST /api/groups/:id/switch {env, force?, confirm?}`: where the whole family runs. Every member is checked first
/// (it has the place; the production guard; readiness unless `force`): when one blocks, nothing moves. Then each
/// member moves: a running one restarts there (`switch_env`, with all its checks), a stopped one only changes where it
/// will run (`select_env`). A production place needs the window's confirm, as for one project.
pub fn switch(e: &Engine, g: &Group, said: &str, opts: StartOpts) -> R<Value> {
    let ms = members(e, g);
    if ms.is_empty() {
        return Err(format!("{} has no projects", g.name));
    }
    let slug = find_place(e, &ms, said).ok_or_else(|| format!("no member of {} has a place called {said}", g.name))?;
    let name = place_name(e, &ms, &slug);
    let window = opts.window || crate::api::is_window_request();
    let opts = StartOpts { window, ..opts };
    // Where a member runs now (None: nothing of it runs).
    let running = |p: &Project| e.any_running(&p.id).then(|| e.running_env_of(&p.id).unwrap_or_else(|| p.run_env.clone()));
    let mut blocked: Vec<Value> = ms.iter().filter(|p| !has_place(e, p, &slug)).map(|p| blocker(p, "missing", &format!("{} has no place called {name}", p.name), "Add it to the rest")).collect();
    if !blocked.is_empty() {
        return Ok(json!({"switched": [], "blocked": blocked, "environment": slug, "place": place_of(&ms), "note": format!("Nothing moved: not every project of the family has {name}. Add it to the rest first.")}));
    }
    for p in &ms {
        e.production_guard(p, &slug, opts)?;
        let here = p.run_env == slug && running(p).is_none_or(|r| r == slug);
        if !opts.force && !here {
            let (bs, _) = e.readiness_for(p, &slug, window);
            for b in bs {
                let mut v = serde_json::to_value(&b).unwrap_or(Value::Null);
                v["project"] = json!(p.id);
                v["projectName"] = json!(p.name);
                blocked.push(v);
            }
        }
    }
    if !blocked.is_empty() {
        return Ok(json!({"switched": [], "blocked": blocked, "environment": slug, "place": place_of(&ms), "note": format!("Nothing moved: the family stays where it runs. Fix what blocks, then switch to {name} again.")}));
    }
    let (mut switched, mut restarted, mut selected, mut already) = (vec![], vec![], vec![], vec![]);
    let mut results = serde_json::Map::new();
    for p in &ms {
        let now_running = running(p);
        if p.run_env == slug && now_running.as_deref().is_none_or(|r| r == slug) {
            already.push(p.id.clone());
            continue;
        }
        let r = match e.select_env(&p.id, &slug, opts) {
            Ok(Some(v)) => Ok(v),
            Ok(None) => e.switch_env(&p.id, &slug, opts),
            Err(m) => Err(m),
        };
        match r {
            Ok(v) if v["switched"] == true || v["selected"] == true => {
                if v["selected"] == true { &mut selected } else { &mut restarted }.push(p.id.clone());
                switched.push(p.id.clone());
                results.insert(p.id.clone(), v);
            }
            Ok(v) => {
                for b in v["blockers"].as_array().cloned().unwrap_or_default() {
                    let mut b = b;
                    b["project"] = json!(p.id);
                    b["projectName"] = json!(p.name);
                    blocked.push(b);
                }
                if let Some(m) = v["error"].as_str() {
                    blocked.push(blocker(p, "start", m, "Open the project to see why it didn't start"));
                }
                results.insert(p.id.clone(), v);
            }
            Err(m) => {
                blocked.push(blocker(p, "error", &m, "Open the project"));
                results.insert(p.id.clone(), json!({"error": m}));
            }
        }
    }
    e.store.add_event("group.switch", None, Some(&format!("group:{}", g.id)), &format!("{}: the family switched to {name} ({} moved)", g.name, switched.len()));
    e.bump();
    let ms = members(e, g);
    Ok(json!({"switched": switched, "restarted": restarted, "selected": selected, "already": already, "blocked": blocked, "environment": slug, "place": place_of(&ms), "results": results}))
}

#[cfg(test)]
mod tests;
