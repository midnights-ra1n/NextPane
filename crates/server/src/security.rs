//! Security: dependency audits of apps, OS updates and Node.js versions of hosts, refreshed daily.

use crate::{api::host_of_app, auth::User, bad, db::audit, hub, notify, now, update::is_newer, ApiErr, St};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use nextpane_proto::{severity_rank, AuditReport, Command, HostUpdates};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::{collections::{BTreeSet, HashMap}, time::Duration};

const DAY: i64 = 86400;
const REGISTRY: &str = "https://registry.npmjs.org";

type R = Result<Json<Value>, ApiErr>;

/// Audit the live release of an app on its host and store the report. Notifies new critical/high
/// vulnerabilities. A report that could not reach the advisory database does not replace a good one.
pub async fn audit_app(st: &St, id: i64) -> Result<(), ApiErr> {
    let (host, spec) = host_of_app(st, id)?;
    let r = hub::command(st, host, Command::Audit { app: spec.name.clone() }, Duration::from_secs(180)).await?;
    if !r.ok {
        return Err(ApiErr(StatusCode::BAD_GATEWAY, r.output));
    }
    let report: AuditReport = serde_json::from_str(r.data.as_deref().unwrap_or_default()).map_err(|e| bad(format!("unreadable audit report: {e}")))?;
    let db = st.db.lock().unwrap();
    let old: Option<AuditReport> = db.query_row("SELECT report FROM audits WHERE app_id=?1", [id], |r| r.get::<_, String>(0)).optional()?.and_then(|s| serde_json::from_str(&s).ok());
    if report.error.is_some() && old.as_ref().is_some_and(|o| o.error.is_none()) {
        return Ok(());
    }
    let n = |s: &str| report.vulns.iter().filter(|v| v.severity == s).count() as i64;
    db.execute(
        "INSERT INTO audits (app_id, ts, report, critical, high, moderate, low) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(app_id) DO UPDATE SET ts=excluded.ts, report=excluded.report, critical=excluded.critical, high=excluded.high, moderate=excluded.moderate, low=excluded.low",
        params![id, now(), serde_json::to_string(&report).unwrap(), n("critical"), n("high"), n("moderate"), n("low")],
    )?;
    drop(db);
    let known: BTreeSet<u64> = old.iter().flat_map(|o| o.vulns.iter().map(|v| v.id)).collect();
    let fresh: BTreeSet<String> = report.vulns.iter().filter(|v| severity_rank(&v.severity) >= 2 && !known.contains(&v.id)).map(|v| format!("{}@{} ({})", v.name, v.version, v.severity)).collect();
    if !fresh.is_empty() {
        let list: Vec<String> = fresh.iter().take(5).cloned().collect();
        let more = if fresh.len() > 5 { format!(" and {} more", fresh.len() - 5) } else { String::new() };
        notify::send(st, "security", format!("NextPane: new vulnerabilities in {} on {}: {}{more}", spec.name, notify::host_name(st, host), list.join(", ")));
    }
    Ok(())
}

/// Pending OS updates of a host, stored with the time of the check. Notifies when security updates appear.
pub async fn host_updates(st: &St, host: i64) -> Result<Value, ApiErr> {
    let r = hub::command(st, host, Command::HostUpdates, Duration::from_secs(120)).await?;
    if !r.ok {
        return Err(ApiErr(StatusCode::BAD_GATEWAY, r.output));
    }
    let u: HostUpdates = serde_json::from_str(r.data.as_deref().unwrap_or_default()).map_err(|e| bad(format!("unreadable update report: {e}")))?;
    let before = stored_updates(st, host).and_then(|v| v["security"].as_u64()).unwrap_or(0);
    let mut v = serde_json::to_value(&u).unwrap();
    v["ts"] = now().into();
    st.db.lock().unwrap().execute("UPDATE hosts SET updates=?1 WHERE id=?2", params![v.to_string(), host])?;
    if u.security as u64 > before {
        notify::send(st, "security", format!("NextPane: {} has {} security update(s) pending ({})", notify::host_name(st, host), u.security, u.packages.iter().take(8).cloned().collect::<Vec<_>>().join(", ")));
    }
    Ok(v)
}

pub fn stored_updates(st: &St, host: i64) -> Option<Value> {
    let s: Option<String> = st.db.lock().unwrap().query_row("SELECT updates FROM hosts WHERE id=?1", [host], |r| r.get(0)).ok().flatten();
    serde_json::from_str(&s?).ok()
}

// ---------- Node.js releases ----------

/// `YYYY-MM-DD` of a unix time (civil-from-days, proleptic Gregorian).
fn date(ts: i64) -> String {
    let z = ts.div_euclid(DAY) + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    format!("{:04}-{m:02}-{d:02}", yoe + era * 400 + i64::from(m <= 2))
}

/// End of life and security releases of a Node.js version, from the release schedule and the
/// list of releases published by the Node.js project.
fn node_status(v: &str, schedule: &Value, index: &[Value], today: &str) -> Option<Value> {
    let major = v.split('.').next().filter(|m| m.starts_with('v'))?;
    let same: Vec<&Value> = index.iter().filter(|r| r["version"].as_str().is_some_and(|x| x.starts_with(&format!("{major}.")))).collect();
    let latest = same.first().and_then(|r| r["version"].as_str()).unwrap_or(v);
    let security = same.iter().any(|r| r["security"] == true && r["version"].as_str().is_some_and(|x| is_newer(x, v)));
    let end = schedule[major]["end"].as_str();
    Some(json!({ "version": v, "latest": latest, "security": security, "end": end, "eol": end.is_some_and(|e| e < today) }))
}

pub fn node_info(st: &St, v: &str) -> Option<Value> {
    let data = st.node_releases.lock().unwrap();
    let (_, schedule, index) = data.as_ref()?;
    node_status(v, schedule, index, &date(now()))
}

fn get_json(url: &str) -> Result<Value, String> {
    ureq::get(url).timeout(Duration::from_secs(20)).call().map_err(|e| e.to_string())?.into_json().map_err(|e| e.to_string())
}

async fn refresh_node_releases(st: &St) {
    if st.node_releases.lock().unwrap().as_ref().is_some_and(|d| now() - d.0 < DAY) {
        return;
    }
    let r = tokio::task::spawn_blocking(|| Ok::<_, String>((get_json("https://raw.githubusercontent.com/nodejs/Release/main/schedule.json")?, get_json("https://nodejs.org/dist/index.json")?))).await;
    match r {
        Ok(Ok((schedule, Value::Array(index)))) => *st.node_releases.lock().unwrap() = Some((now(), schedule, index)),
        Ok(Err(e)) => eprintln!("node.js release data: {e}"),
        _ => eprintln!("node.js release data: unexpected format"),
    }
}

// ---------- latest versions of dependencies ----------

/// `{version, deprecated}` of the latest version of each package, from the npm registry, cached 12 h.
fn latest_versions(st: &St, names: Vec<String>) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let mut missing = vec![];
    {
        let cache = st.npm_latest.lock().unwrap();
        for n in names {
            match cache.get(&n) {
                Some((ts, v)) if now() - ts < DAY / 2 => {
                    out.insert(n, v.clone());
                }
                _ => missing.push(n),
            }
        }
    }
    // Eight requests at a time: a typical app has 20-80 direct dependencies.
    let fetched: Vec<(String, Value)> = std::thread::scope(|s| {
        let chunk = missing.len().div_ceil(8).max(1);
        let handles: Vec<_> = missing
            .chunks(chunk)
            .map(|c| s.spawn(move || c.iter().map(|n| {
                let v = get_json(&format!("{REGISTRY}/{}/latest", n.replace('/', "%2f"))).map(|m| json!({ "version": m["version"], "deprecated": m["deprecated"].is_string() })).unwrap_or(Value::Null);
                (n.clone(), v)
            }).collect::<Vec<_>>()))
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    let mut cache = st.npm_latest.lock().unwrap();
    for (n, v) in fetched {
        cache.insert(n.clone(), (now(), v.clone()));
        out.insert(n, v);
    }
    out
}

// ---------- API ----------

pub async fn get_app(State(st): State<St>, _: User, Path(id): Path<i64>) -> R {
    let row: Option<(i64, String)> = st.db.lock().unwrap().query_row("SELECT ts, report FROM audits WHERE app_id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((ts, report)) = row else { return Ok(Json(json!({ "report": null }))) };
    let report: AuditReport = serde_json::from_str(&report).map_err(|e| bad(e.to_string()))?;
    let names: Vec<String> = report.direct.keys().cloned().collect();
    let st2 = st.clone();
    let latest = tokio::task::spawn_blocking(move || latest_versions(&st2, names)).await.unwrap_or_default();
    Ok(Json(json!({ "ts": ts, "report": report, "latest": latest })))
}

pub async fn run_app(State(st): State<St>, u: User, Path(id): Path<i64>) -> R {
    audit_app(&st, id).await?;
    get_app(State(st), u, Path(id)).await
}

pub async fn run_host(State(st): State<St>, _: User, Path(id): Path<i64>) -> R {
    audit(&st.db.lock().unwrap(), "host.check_updates", &id.to_string());
    Ok(Json(host_updates(&st, id).await?))
}

// ---------- schedule ----------

/// Every 30 minutes, audit the apps and check the hosts whose last check is more than a day old.
pub fn spawn(st: St) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(120)).await; // let the agents reconnect after a restart
        loop {
            refresh_node_releases(&st).await;
            let due = |sql: &str| -> Vec<i64> {
                let db = st.db.lock().unwrap();
                let ids = db.prepare(sql).and_then(|mut q| q.query_map([now() - DAY], |r| r.get(0))?.collect());
                ids.unwrap_or_default()
            };
            let online = |host: i64| st.live.lock().unwrap().contains_key(&host);
            for id in due("SELECT a.id FROM apps a LEFT JOIN audits u ON u.app_id=a.id WHERE a.last_sha IS NOT NULL AND COALESCE(u.ts, 0) < ?1") {
                if host_of_app(&st, id).is_ok_and(|(h, _)| online(h)) {
                    let _ = audit_app(&st, id).await;
                }
            }
            for id in due("SELECT id FROM hosts WHERE COALESCE(json_extract(updates, '$.ts'), 0) < ?1") {
                if online(id) {
                    let _ = host_updates(&st, id).await;
                }
            }
            tokio::time::sleep(Duration::from_secs(1800)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_versions() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_709_210_096), "2024-02-29");
        let schedule = json!({ "v18": { "end": "2025-04-30" }, "v22": { "end": "2027-04-30" } });
        let index: Vec<Value> = serde_json::from_value(json!([
            { "version": "v22.12.0", "security": false }, { "version": "v22.11.1", "security": true }, { "version": "v22.11.0", "security": false },
            { "version": "v18.20.5", "security": false } ])).unwrap();
        let s = node_status("v22.11.0", &schedule, &index, "2025-06-01").unwrap();
        assert_eq!((s["latest"].as_str(), s["security"].as_bool(), s["eol"].as_bool()), (Some("v22.12.0"), Some(true), Some(false)));
        let s = node_status("v22.12.0", &schedule, &index, "2025-06-01").unwrap();
        assert_eq!(s["security"], false);
        assert_eq!(node_status("v18.20.5", &schedule, &index, "2025-06-01").unwrap()["eol"], true);
        assert!(node_status("", &schedule, &index, "2025-06-01").is_none());
    }
}
