//! Bringing things into NextPane: apps already running on a host, hosts in bulk, and a whole panel's
//! configuration (export / import, to migrate or back up a panel).

use crate::{
    api::{insert_app, load_env, load_git_key, require_password, store_env, store_git_key},
    auth::User,
    bad, crypto,
    db::audit,
    hub, notify, now, ApiErr, St,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use nextpane_proto::{valid_ssh_pubkey, validate_env, AppSpec, Command, EnvVar, Found};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashSet, time::Duration};

type R = Result<Json<Value>, ApiErr>;

// ---------- apps already on a host ----------

async fn discovered(st: &St, host: i64) -> Result<Vec<Found>, ApiErr> {
    let r = hub::command(st, host, Command::Discover, Duration::from_secs(60)).await?;
    if !r.ok {
        return Err(ApiErr(StatusCode::BAD_GATEWAY, r.output));
    }
    serde_json::from_str(r.data.as_deref().unwrap_or_default()).map_err(|e| bad(format!("unreadable answer: {e}")))
}

/// What runs on the host outside NextPane. Variable values stay on the server: only their names go to the browser.
pub async fn discover(State(st): State<St>, _: User, Path(host): Path<i64>) -> R {
    let found = discovered(&st, host).await?;
    let repos: HashSet<String> = {
        let db = st.db.lock().unwrap();
        let mut q = db.prepare("SELECT spec FROM apps WHERE host_id=?1")?;
        let specs = q.query_map([host], |r| r.get::<_, String>(0))?;
        specs.flatten().filter_map(|s| serde_json::from_str::<AppSpec>(&s).ok()).map(|s| s.repo).collect()
    };
    let list: Vec<Value> = found
        .into_iter()
        .map(|f| {
            let keys: Vec<String> = f.env.iter().map(|e| e.key.clone()).collect();
            let managed = !f.repo.is_empty() && repos.contains(&f.repo);
            let mut v = serde_json::to_value(f).unwrap();
            v["env"] = json!(keys);
            v["managed"] = managed.into();
            v
        })
        .collect();
    Ok(Json(json!({ "found": list })))
}

#[derive(Deserialize)]
pub struct ImportApp {
    dir: String,
    spec: AppSpec,
    #[serde(default)]
    env: bool,
}

/// Create a NextPane app from a discovered one. With `env`, its variables are read again from the host.
pub async fn import_app(State(st): State<St>, _: User, Path(host): Path<i64>, Json(req): Json<ImportApp>) -> R {
    let env = match req.env {
        true => discovered(&st, host).await?.into_iter().find(|f| f.dir == req.dir).ok_or_else(|| bad("that app is no longer on the host"))?.env,
        false => vec![],
    };
    validate_env(&env).map_err(bad)?;
    let id = insert_app(&st, host, &req.spec)?;
    if !env.is_empty() {
        store_env(&st, id, &env)?;
    }
    audit(&st.db.lock().unwrap(), "app.import", &format!("{} from {} ({} variables)", req.spec.name, req.dir, env.len()));
    hub::resync(&st, host);
    Ok(Json(json!({ "id": id, "env": env.len() })))
}

// ---------- hosts in bulk ----------

fn valid_host_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 64 && n.bytes().all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
}

/// Host names from a plain list, a CSV or an Ansible INI inventory: the first field of each line,
/// without comments, `[groups]` and the variables of `[group:vars]` sections.
fn parse_hosts(text: &str) -> (Vec<String>, Vec<String>) {
    let (mut ok, mut bad_lines, mut vars) = (vec![], vec![], false);
    for l in text.lines().map(str::trim) {
        if l.is_empty() || l.starts_with('#') || l.starts_with(';') {
            continue;
        }
        if l.starts_with('[') {
            vars = l.contains(":vars]");
            continue;
        }
        let name = l.split([',', ' ', '\t', ';']).next().unwrap_or_default().trim_matches('"');
        if vars || ["name", "hostname", "host"].contains(&name.to_lowercase().as_str()) {
            continue;
        }
        if !valid_host_name(name) {
            bad_lines.push(l.chars().take(80).collect());
        } else if !ok.iter().any(|n| n == name) {
            ok.push(name.to_string());
        }
    }
    (ok, bad_lines)
}

/// A host row that waits for its agent: the first agent announcing this name (NEXTPANE_NAME, or its
/// hostname) takes it over at enrollment.
fn pending_host(db: &rusqlite::Connection, name: &str) -> rusqlite::Result<i64> {
    db.execute("INSERT INTO hosts (machine_id, secret_hash, name, created) VALUES (?1, '', ?2, ?3)", params![format!("pending-{}", crypto::token()), name, now()])?;
    Ok(db.last_insert_rowid())
}

#[derive(Deserialize)]
pub struct HostList {
    text: String,
}

pub async fn import_hosts(State(st): State<St>, _: User, Json(l): Json<HostList>) -> R {
    let (names, invalid) = parse_hosts(&l.text);
    if names.is_empty() {
        return Err(bad("no host name found (one per line, or an Ansible inventory)"));
    }
    let db = st.db.lock().unwrap();
    let mut existing: HashSet<String> = db.prepare("SELECT name FROM hosts")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let (mut created, mut skipped) = (vec![], vec![]);
    for n in names {
        if existing.insert(n.clone()) {
            pending_host(&db, &n)?;
            created.push(n);
        } else {
            skipped.push(n);
        }
    }
    audit(&db, "host.import", &format!("{} host(s): {}", created.len(), created.join(", ")));
    Ok(Json(json!({ "created": created, "skipped": skipped, "invalid": invalid })))
}

// ---------- whole configuration ----------

#[derive(Deserialize)]
pub struct ExportReq {
    password: String,
    passphrase: String,
}

/// Everything needed to rebuild this panel elsewhere, secrets included, so always encrypted.
pub async fn export_config(State(st): State<St>, User(uid): User, Json(r): Json<ExportReq>) -> R {
    require_password(&st, uid, &r.password).await?;
    if r.passphrase.len() < 12 {
        return Err(bad("passphrase must be at least 12 characters"));
    }
    let hosts: Vec<(i64, String)> = st.db.lock().unwrap().prepare("SELECT id, name FROM hosts ORDER BY name")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    let mut out_hosts = vec![];
    for (id, name) in hosts {
        let (keys, apps): (Vec<Value>, Vec<(i64, String)>) = {
            let db = st.db.lock().unwrap();
            let keys = db.prepare("SELECT name, pubkey FROM ssh_keys WHERE host_id=?1")?.query_map([id], |r| Ok(json!({ "name": r.get::<_, String>(0)?, "pubkey": r.get::<_, String>(1)? })))?.collect::<Result<_, _>>()?;
            let apps = db.prepare("SELECT id, spec FROM apps WHERE host_id=?1 ORDER BY name")?.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
            (keys, apps)
        };
        let mut out_apps = vec![];
        for (app, spec) in apps {
            out_apps.push(json!({ "spec": serde_json::from_str::<Value>(&spec).unwrap_or_default(), "env": load_env(&st, app)? }));
        }
        out_hosts.push(json!({ "name": name, "ssh_keys": keys, "apps": out_apps }));
    }
    let (saved, git_key) = {
        let db = st.db.lock().unwrap();
        let saved: Vec<Value> = db.prepare("SELECT name, pubkey FROM saved_keys")?.query_map([], |r| Ok(json!({ "name": r.get::<_, String>(0)?, "pubkey": r.get::<_, String>(1)? })))?.collect::<Result<_, _>>()?;
        (saved, load_git_key(&db, &st.key).map(|(public, private)| json!({ "public": public, "private": private })))
    };
    let n = notify::load(&st);
    let doc = json!({ "nextpane": 1, "exported": now(), "version": crate::VERSION, "hosts": out_hosts, "saved_keys": saved, "git_key": git_key,
                      "notifications": if n.url.is_empty() { Value::Null } else { serde_json::to_value(n).unwrap() } });
    audit(&st.db.lock().unwrap(), "config.export", &format!("{} hosts", doc["hosts"].as_array().map_or(0, Vec::len)));
    let pass = r.passphrase;
    let content = tokio::task::spawn_blocking(move || crypto::openssl_enc(&pass, doc.to_string().as_bytes())).await.map_err(|e| bad(e.to_string()))?;
    Ok(Json(json!({ "filename": format!("nextpane-config-{}.enc", crate::now()), "content": content, "iter": crypto::EXPORT_ITER })))
}

#[derive(Deserialize)]
pub struct ImportReq {
    passphrase: String,
    content: String,
}

/// Merge an exported configuration into this panel. Nothing existing is overwritten: hosts are matched by
/// name (missing ones wait for their agent), apps that already exist on a host are skipped, the deploy key
/// and notifications are imported only when this panel has none.
pub async fn import_config(State(st): State<St>, _: User, Json(r): Json<ImportReq>) -> R {
    let (pass, content) = (r.passphrase, r.content);
    let plain = tokio::task::spawn_blocking(move || crypto::openssl_dec(&pass, &content)).await.map_err(|e| bad(e.to_string()))?;
    let doc: Value = plain.and_then(|p| serde_json::from_slice(&p).ok()).ok_or_else(|| bad("wrong passphrase, or not a NextPane configuration export"))?;
    if doc["nextpane"] != 1 {
        return Err(bad("not a NextPane configuration export"));
    }
    let (mut hosts_created, mut apps_created, mut skipped) = (vec![], vec![], vec![]);
    let mut touched = vec![];
    for h in doc["hosts"].as_array().into_iter().flatten() {
        let Some(name) = h["name"].as_str().filter(|n| !n.is_empty() && n.len() <= 64) else { continue };
        let host = {
            let db = st.db.lock().unwrap();
            let id = match db.query_row("SELECT id FROM hosts WHERE name=?1 ORDER BY id LIMIT 1", [name], |r| r.get(0)).optional()? {
                Some(id) => id,
                None => {
                    hosts_created.push(name.to_string());
                    pending_host(&db, name)?
                }
            };
            for k in h["ssh_keys"].as_array().into_iter().flatten() {
                let (kn, pk) = (k["name"].as_str().unwrap_or("key"), k["pubkey"].as_str().unwrap_or_default());
                if valid_ssh_pubkey(pk) && db.query_row("SELECT 1 FROM ssh_keys WHERE host_id=?1 AND pubkey=?2", params![id, pk], |_| Ok(())).optional()?.is_none() {
                    db.execute("INSERT INTO ssh_keys (host_id, name, pubkey) VALUES (?1, ?2, ?3)", params![id, kn, pk])?;
                }
            }
            id
        };
        touched.push(host);
        for a in h["apps"].as_array().into_iter().flatten() {
            let Ok(spec) = serde_json::from_value::<AppSpec>(a["spec"].clone()) else { continue };
            let label = format!("{} on {name}", spec.name);
            let env: Vec<EnvVar> = serde_json::from_value(a["env"].clone()).unwrap_or_default();
            let exists = st.db.lock().unwrap().query_row("SELECT 1 FROM apps WHERE host_id=?1 AND name=?2", params![host, spec.name], |_| Ok(())).optional()?.is_some();
            if exists {
                skipped.push(format!("{label}: already exists"));
                continue;
            }
            match insert_app(&st, host, &spec) {
                Ok(id) => {
                    if let Err(e) = store_env(&st, id, &env) {
                        skipped.push(format!("{label}: variables not imported ({})", e.1));
                    }
                    apps_created.push(label);
                }
                Err(e) => skipped.push(format!("{label}: {}", e.1)),
            }
        }
    }
    {
        let db = st.db.lock().unwrap();
        for k in doc["saved_keys"].as_array().into_iter().flatten() {
            if let (Some(n), Some(pk)) = (k["name"].as_str(), k["pubkey"].as_str().filter(|p| valid_ssh_pubkey(p))) {
                db.execute("INSERT INTO saved_keys (name, pubkey) VALUES (?1, ?2) ON CONFLICT (pubkey) DO NOTHING", params![n, pk])?;
            }
        }
    }
    let has_key = load_git_key(&st.db.lock().unwrap(), &st.key).is_some();
    if let Some(private) = doc["git_key"]["private"].as_str() {
        match (has_key, crypto::import_ssh_key(private)) {
            (false, Ok((private, public))) => {
                let _ = store_git_key(&st, "git_key.import", private, public)?;
            }
            (true, _) => skipped.push("deploy key: this panel already has one, kept it".into()),
            (false, Err(e)) => skipped.push(format!("deploy key: {e}")),
        }
    }
    if let Ok(n) = serde_json::from_value::<notify::Notifications>(doc["notifications"].clone()) {
        if notify::load(&st).url.is_empty() && !n.url.is_empty() {
            if let Err(e) = notify::save(&st, &n) {
                skipped.push(format!("notifications: {}", e.1));
            }
        }
    }
    audit(&st.db.lock().unwrap(), "config.import", &format!("{} hosts and {} apps created", hosts_created.len(), apps_created.len()));
    touched.into_iter().for_each(|h| hub::resync(&st, h));
    Ok(Json(json!({ "hosts_created": hosts_created, "apps_created": apps_created, "skipped": skipped })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_lists() {
        let inv = "# prod\n[web]\nweb-1.example.com ansible_user=debian\nweb-2\n\n[web:vars]\nnextpane_server_url=wss://x\n[db]\n10.0.0.12\nweb-2\nweb[01:03].example.com\n";
        let (ok, bad) = parse_hosts(inv);
        assert_eq!(ok, ["web-1.example.com", "web-2", "10.0.0.12"]);
        assert_eq!(bad, ["web[01:03].example.com"]);
        assert_eq!(parse_hosts("name,ip\napi-1,10.0.0.5\n").0, ["api-1"]);
    }
}
