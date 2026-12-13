//! Joining this computer's index with one another computer saved to the channel.
//! A line-by-line port of the Windows app's `mesclarIndices` / `mesclarMeta` (src/sync.js), so
//! both apps decide the same way: 3-way merge against the last index both had seen ("base"),
//! deletions carried by tombstones (kept 30 days).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{Map, Value, json};

use crate::index::{key_of, now_ms};

const TOMBSTONE_TTL_MS: f64 = 30.0 * 24.0 * 3600.0 * 1000.0;

fn f(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// What makes two versions of a node "the same": folder, or file with the same size/parts/mtime.
fn signature(n: Option<&Value>) -> Option<String> {
    let n = n?;
    if n.get("type").and_then(|t| t.as_str()) == Some("dir") {
        return Some("d".into());
    }
    let g = |k: &str| n.get(k).cloned().unwrap_or(Value::Null);
    Some(json!([g("size"), g("parts"), g("mtime")]).to_string())
}

fn node_map(j: Option<&Value>) -> HashMap<String, Value> {
    let mut m = HashMap::new();
    for n in j.and_then(|j| j.get("nodes")).and_then(|n| n.as_array()).into_iter().flatten() {
        if let Some(p) = n.get("path").and_then(|p| p.as_str())
            && p != "/" {
                m.insert(key_of(p), n.clone());
            }
    }
    m
}

fn obj<'a>(v: Option<&'a Value>, path: &[&str]) -> Option<&'a Map<String, Value>> {
    let mut cur = v?;
    for k in path {
        cur = cur.get(*k)?;
    }
    cur.as_object()
}

fn merge_meta(base: Option<&Value>, local: Option<&Value>, remote: Option<&Value>) -> Map<String, Value> {
    // { ...remote, ...local }
    let mut out = obj(remote, &[]).cloned().unwrap_or_default();
    for (k, v) in obj(local, &[]).cloned().unwrap_or_default() {
        out.insert(k, v);
    }

    // sync.chats: newest wins, lastId = highest seen
    let empty = Map::new();
    let (cb, cl, cr) = (obj(base, &["sync", "chats"]).unwrap_or(&empty), obj(local, &["sync", "chats"]).unwrap_or(&empty), obj(remote, &["sync", "chats"]).unwrap_or(&empty));
    let mut chats = Map::new();
    let keys: BTreeSet<&String> = cl.keys().chain(cr.keys()).collect();
    for k in keys {
        let (l, r) = (cl.get(k), cr.get(k));
        let chosen = match (l, r) {
            (None, Some(r)) => r,
            (Some(l), None) => l,
            (Some(l), Some(r)) => {
                if f(l.get("at")) >= f(r.get("at")) {
                    l
                } else {
                    r
                }
            }
            (None, None) => continue,
        };
        let mut c = chosen.as_object().cloned().unwrap_or_default();
        let last = [l, r, cb.get(k)].iter().map(|x| f(x.and_then(|x| x.get("lastId")))).fold(0.0, f64::max);
        c.insert("lastId".into(), json!(last as i64));
        chats.insert(k.clone(), Value::Object(c));
    }
    let mut sync = obj(remote, &["sync"]).cloned().unwrap_or_default();
    for (k, v) in obj(local, &["sync"]).cloned().unwrap_or_default() {
        sync.insert(k, v);
    }
    sync.insert("chats".into(), Value::Object(chats));
    out.insert("sync".into(), Value::Object(sync));

    // encryption key: the newest one wins (password changed on another computer)
    let (lc, rc) = (local.and_then(|m| m.get("cifra")), remote.and_then(|m| m.get("cifra")));
    if lc.is_some() || rc.is_some() {
        let pick = match (lc, rc) {
            (Some(l), Some(r)) => {
                if f(l.get("at")) >= f(r.get("at")) {
                    l
                } else {
                    r
                }
            }
            (Some(l), None) => l,
            (None, Some(r)) => r,
            _ => unreachable!(),
        };
        out.insert("cifra".into(), pick.clone());
    }

    // folders = channels: joined per channel (newest wins, lastId = highest)
    let mut by_channel: HashMap<String, Value> = HashMap::new();
    for side in [obj(base, &["pastas"]), obj(remote, &["pastas"]), obj(local, &["pastas"])] {
        for e in side.into_iter().flat_map(|m| m.values()) {
            let Some(id) = e.get("ref").and_then(|r| r.get("id")).map(id_str) else { continue };
            let cur = by_channel.get(&id);
            let last = f(cur.and_then(|c| c.get("lastId"))).max(f(e.get("lastId")));
            let mut chosen = match cur {
                Some(c) if f(e.get("at")) < f(c.get("at")) => c.clone(),
                _ => e.clone(),
            };
            if let Some(o) = chosen.as_object_mut() {
                o.insert("lastId".into(), json!(last as i64));
            }
            by_channel.insert(id, chosen);
        }
    }
    let live: BTreeSet<String> = [obj(local, &["pastas"]), obj(remote, &["pastas"])]
        .into_iter()
        .flat_map(|m| m.into_iter().flat_map(|m| m.values()))
        .filter_map(|e| e.get("ref").and_then(|r| r.get("id")).map(id_str))
        .collect();
    let mut pastas = Map::new();
    for id in live {
        if let Some(e) = by_channel.get(&id)
            && let Some(p) = e.get("path").and_then(|p| p.as_str()) {
                pastas.insert(key_of(p), e.clone());
            }
    }
    out.insert("pastas".into(), Value::Object(pastas));
    out
}

fn id_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 3-way merge. Returns (merged index, whether it equals `remote`).
pub fn merge(base: Option<&Value>, local: &Value, remote: &Value) -> (Value, bool) {
    let (b, l, r) = (node_map(base), node_map(Some(local)), node_map(Some(remote)));
    let now = now_ms() as f64;
    let mut tombstones: BTreeMap<String, f64> = BTreeMap::new();
    for t in [obj(Some(local), &["meta", "tombstones"]), obj(Some(remote), &["meta", "tombstones"])].into_iter().flatten() {
        for (k, v) in t {
            let at = f(Some(v)).max(*tombstones.get(k).unwrap_or(&0.0));
            if at > 0.0 && !(at > 1e12 && now - at > TOMBSTONE_TTL_MS) {
                tombstones.insert(k.clone(), at);
            }
        }
    }
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    let keys: BTreeSet<&String> = l.keys().chain(r.keys()).collect();
    for k in keys {
        let (bn, ln, rn) = (b.get(k), l.get(k), r.get(k));
        let (sb, sl, sr) = (signature(bn), signature(ln), signature(rn));
        let mut pick = match (ln, rn) {
            (Some(ln), Some(rn)) => Some(if sl == sr {
                ln
            } else if sl == sb {
                rn
            } else if sr == sb {
                ln
            } else if f(rn.get("mtime")) > f(ln.get("mtime")) {
                rn
            } else {
                ln
            }),
            (Some(ln), None) => (!(bn.is_some() && sl == sb)).then_some(ln), // deleted on the other computer
            (None, Some(rn)) => (!(bn.is_some() && sr == sb)).then_some(rn), // deleted on this computer
            (None, None) => None,
        };
        if let (Some(p), Some(at)) = (pick, tombstones.get(k).copied()) {
            let node_time = f(p.get("mtime")).max(f(p.get("ctime")));
            if at >= node_time {
                pick = None;
            } else {
                tombstones.remove(k);
            }
        }
        if let Some(p) = pick {
            out.insert(k.clone(), p.clone());
        }
    }
    let mut meta = merge_meta(base.and_then(|b| b.get("meta")), local.get("meta"), remote.get("meta"));
    if tombstones.is_empty() {
        meta.remove("tombstones");
    } else {
        meta.insert("tombstones".into(), Value::Object(tombstones.into_iter().map(|(k, v)| (k, json!(v as i64))).collect()));
    }
    let rmeta = remote.get("meta");
    let same = |k: &str, dflt: Value| meta.get(k).cloned().unwrap_or(dflt.clone()) == rmeta.and_then(|m| m.get(k)).cloned().unwrap_or(dflt);
    let mut equal = out.len() == r.len() && out.iter().all(|(k, n)| signature(r.get(k)) == signature(Some(n)));
    if equal {
        let chats_l = meta.get("sync").and_then(|s| s.get("chats")).cloned().unwrap_or(json!({}));
        let chats_r = rmeta.and_then(|m| m.get("sync")).and_then(|s| s.get("chats")).cloned().unwrap_or(json!({}));
        equal = chats_l == chats_r && same("pastas", json!({})) && same("cifra", Value::Null) && same("tombstones", json!({}));
    }
    let rev = f(local.get("rev")).max(f(remote.get("rev"))) as u64 + if equal { 0 } else { 1 };
    let mut root: Vec<Value> = remote.get("nodes").and_then(|n| n.as_array()).into_iter().flatten().filter(|n| n.get("path").and_then(|p| p.as_str()) == Some("/")).cloned().collect();
    root.extend(out.into_values());
    (json!({ "app": "xerife-teledisco", "version": 1, "rev": rev, "nodes": root, "meta": meta }), equal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(rev: u64, nodes: Value, tomb: Value) -> Value {
        json!({ "rev": rev, "nodes": nodes, "meta": { "tombstones": tomb } })
    }

    #[test]
    fn both_sides_changes_are_kept() {
        let now = now_ms();
        let base = idx(1, json!([{"path":"/a.txt","type":"file","size":1,"parts":[{"msgId":1,"size":1}],"mtime":1}]), json!({}));
        // this computer added b.txt; the other added c.txt and deleted a.txt
        let local = idx(2, json!([
            {"path":"/a.txt","type":"file","size":1,"parts":[{"msgId":1,"size":1}],"mtime":1},
            {"path":"/b.txt","type":"file","size":2,"parts":[{"msgId":2,"size":2}],"mtime":now}]), json!({}));
        let remote = idx(3, json!([{"path":"/c.txt","type":"file","size":3,"parts":[{"msgId":3,"size":3}],"mtime":now}]), json!({"/a.txt": now}));
        let (m, equal) = merge(Some(&base), &local, &remote);
        assert!(!equal);
        let paths: Vec<&str> = m["nodes"].as_array().unwrap().iter().map(|n| n["path"].as_str().unwrap()).collect();
        assert_eq!(paths, ["/b.txt", "/c.txt"]);
        assert_eq!(m["rev"], 4);
        assert!(m["meta"]["tombstones"].get("/a.txt").is_some());
    }

    #[test]
    fn nothing_new_is_equal() {
        let base = idx(5, json!([{"path":"/x","type":"dir","mtime":1}]), json!({}));
        let (m, equal) = merge(Some(&base), &base, &base);
        assert!(equal);
        assert_eq!(m["rev"], 5);
    }

    #[test]
    fn folder_channels_follow_renames() {
        let e = |path: &str, at: i64| json!({ "path": path, "title": path.trim_start_matches('/'), "ref": {"type":"channel","id":"9","hash":"1"}, "at": at });
        let base = json!({ "nodes": [], "meta": { "pastas": { "/old": e("/Old", 1) } } });
        let local = json!({ "nodes": [], "meta": { "pastas": { "/new": e("/New", 5) } } });
        let (m, _) = merge(Some(&base), &local, &base);
        let p = m["meta"]["pastas"].as_object().unwrap();
        assert_eq!(p.keys().collect::<Vec<_>>(), ["/new"]);
    }
}
