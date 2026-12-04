//! Node.js apps that already run on the host outside NextPane (PM2, systemd units, project folders),
//! described well enough to be imported as NextPane apps. Read-only: nothing is run or changed.

use crate::apps::{framework, package_manager, HOME};
use nextpane_proto::{app_name_from, valid_env_key, EnvVar, Found};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Read,
    os::unix::fs::MetadataExt,
    path::Path,
};

const NODE_BINS: &[&str] = &["node", "nodejs", "npm", "npx", "pnpm", "yarn", "bun", "next", "nuxt", "tsx", "ts-node"];
/// Process environment that is not app configuration (PM2 copies the whole shell environment).
const NOT_CONFIG: &[&str] = &["PATH", "HOME", "PWD", "OLDPWD", "SHELL", "USER", "LOGNAME", "TERM", "LANG", "LANGUAGE", "SHLVL", "MAIL", "HOSTNAME", "_",
    "LS_COLORS", "LESSOPEN", "LESSCLOSE", "EDITOR", "VISUAL", "MOTD_SHOWN", "NODE_APP_INSTANCE", "NODE_ENV", "PORT", "SUDO_USER", "SUDO_UID", "SUDO_GID",
    "SUDO_COMMAND", "COLORTERM", "TMUX", "TMUX_PANE", "STY", "WINDOW", "DISPLAY", "unique_id", "INVOCATION_ID", "JOURNAL_STREAM", "SYSTEMD_EXEC_PID"];
const NOT_CONFIG_PREFIX: &[&str] = &["PM2", "pm_", "npm_", "SSH_", "XDG_", "LC_", "DBUS_", "TERM_", "VSCODE_", "km_", "axm_"];

struct User {
    name: String,
    uid: u32,
    home: String,
}

fn users() -> Vec<User> {
    fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            let uid: u32 = f.get(2)?.parse().ok()?;
            (f.len() >= 7 && (uid == 0 || (1000..65534).contains(&uid))).then(|| User { name: f[0].into(), uid, home: f[5].into() })
        })
        .collect()
}

/// Files of other users: read at most `max` bytes.
fn read_small(p: &Path, max: u64) -> Option<String> {
    let mut s = String::new();
    fs::File::open(p).ok()?.take(max).read_to_string(&mut s).ok()?;
    Some(s)
}

/// `KEY=value` lines (`export`, quotes and comments handled), as in a `.env` or systemd EnvironmentFile.
fn parse_dotenv(s: &str) -> Vec<(String, String)> {
    s.lines()
        .filter_map(|l| {
            let l = l.trim();
            let l = l.strip_prefix("export ").unwrap_or(l);
            let (k, v) = l.split_once('=')?;
            let v = v.trim();
            let v = ['"', '\''].iter().find_map(|q| v.strip_prefix(*q)?.strip_suffix(*q)).unwrap_or(v);
            (!l.starts_with('#')).then(|| (k.trim().to_string(), v.to_string()))
        })
        .collect()
}

/// `Environment=` values: space-separated assignments, each optionally double-quoted.
fn parse_environment(s: &str) -> Vec<(String, String)> {
    let (mut out, mut cur, mut quoted) = (vec![], String::new(), false);
    for c in s.chars().chain([' ']) {
        match c {
            '"' => quoted = !quoted,
            ' ' if !quoted => {
                if let Some((k, v)) = cur.split_once('=') {
                    out.push((k.to_string(), v.to_string()));
                }
                cur.clear();
            }
            c => cur.push(c),
        }
    }
    out
}

/// (origin URL without credentials, checked out branch), read from `.git` without running git.
fn git_info(dir: &Path) -> (String, String) {
    let cfg = read_small(&dir.join(".git/config"), 64 * 1024).unwrap_or_default();
    let mut in_origin = false;
    let mut url = String::new();
    for l in cfg.lines().map(str::trim) {
        if l.starts_with('[') {
            in_origin = l == "[remote \"origin\"]";
        } else if let Some(u) = l.strip_prefix("url").map(str::trim_start).and_then(|r| r.strip_prefix('=')).filter(|_| in_origin) {
            url = u.trim().to_string();
        }
    }
    // https://user:token@host/... : the token would end up in clear text in the app settings.
    if let Some((scheme, rest)) = url.split_once("://") {
        if let Some((_, host)) = rest.split_once('@').filter(|(user, _)| !user.contains('/')) {
            if scheme.starts_with("http") {
                url = format!("{scheme}://{host}");
            }
        }
    }
    let branch = read_small(&dir.join(".git/HEAD"), 1024).and_then(|h| h.trim().strip_prefix("ref: refs/heads/").map(String::from)).unwrap_or_default();
    (url, branch)
}

fn port_in(cmd: &str) -> Option<u16> {
    let t: Vec<&str> = cmd.split_whitespace().collect();
    t.iter().enumerate().find_map(|(i, a)| match *a {
        "-p" | "--port" => t.get(i + 1)?.parse().ok(),
        a => a.strip_prefix("--port=")?.parse().ok(),
    })
}

/// A project folder plus what its process manager knows about it.
#[allow(clippy::too_many_arguments)]
fn project(dir: &str, source: &str, process: &str, user: &str, start_cmd: String, process_env: Vec<(String, String)>, running: bool, stop_hint: String) -> Found {
    let d = Path::new(dir);
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    // The process environment wins over .env, like dotenv does.
    for (k, v) in read_small(&d.join(".env"), 256 * 1024).map(|s| parse_dotenv(&s)).unwrap_or_default().into_iter().chain(process_env) {
        env.insert(k, v);
    }
    let port = env.get("PORT").and_then(|p| p.parse().ok()).or_else(|| port_in(&start_cmd));
    env.retain(|k, v| valid_env_key(k) && !v.contains(['\n', '\r', '\0']) && !NOT_CONFIG.contains(&k.as_str()) && !NOT_CONFIG_PREFIX.iter().any(|p| k.starts_with(p)));
    let pkg: Option<Value> = read_small(&d.join("package.json"), 256 * 1024).and_then(|s| serde_json::from_str(&s).ok());
    let (repo, branch) = git_info(d);
    let base = d.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let name = pkg.as_ref().and_then(|p| p["name"].as_str()).filter(|_| process.is_empty()).map(String::from).unwrap_or(if process.is_empty() { base } else { process.to_string() });
    Found {
        source: source.into(),
        name: app_name_from(&name),
        process: process.into(),
        dir: dir.into(),
        repo,
        branch: if branch.is_empty() { "main".into() } else { branch },
        port,
        start_cmd: start_cmd.trim().to_string(),
        user: user.into(),
        pm: package_manager(d).into(),
        framework: pkg.as_ref().and_then(framework).map(|f| f.0.to_string()),
        running,
        stop_hint,
        env: env.into_iter().map(|(key, value)| EnvVar { key, value }).collect(),
    }
}

/// Saved PM2 process lists (`pm2 save` writes `~/.pm2/dump.pm2`).
fn pm2(u: &User, out: &mut Vec<Found>) {
    let home = Path::new(&u.home);
    let Some(Value::Array(procs)) = read_small(&home.join(".pm2/dump.pm2"), 8 << 20).and_then(|s| serde_json::from_str(&s).ok()) else { return };
    for p in procs {
        let Some(dir) = p["pm_cwd"].as_str() else { continue };
        let name = p["name"].as_str().unwrap_or("app");
        let exec = p["pm_exec_path"].as_str().unwrap_or_default();
        let args = match &p["args"] {
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "),
            Value::String(s) => s.clone(),
            _ => String::new(),
        };
        let script = exec.strip_prefix(&format!("{dir}/")).unwrap_or(exec);
        let interp = p["exec_interpreter"].as_str().unwrap_or("node");
        let start = if exec.ends_with("/npm") || exec.ends_with("npm-cli.js") {
            format!("npm {args}") // `pm2 start npm -- start`
        } else if interp == "none" || interp.is_empty() {
            format!("{script} {args}")
        } else {
            format!("{} {script} {args}", interp.rsplit('/').next().unwrap_or(interp))
        };
        let env = p["env"].as_object().map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect()).unwrap_or_default();
        let pid = read_small(&home.join(format!(".pm2/pids/{name}-{}.pid", p["pm_id"].as_u64().unwrap_or(0))), 32);
        let running = pid.is_some_and(|p| Path::new(&format!("/proc/{}", p.trim())).exists());
        let hint = format!("sudo -u {} pm2 delete {name} && sudo -u {} pm2 save", u.name, u.name);
        out.push(project(dir, "pm2", name, &u.name, start, env, running, hint));
    }
}

/// Units in /etc/systemd/system whose ExecStart runs Node.js.
fn systemd(out: &mut Vec<Found>) {
    for e in fs::read_dir("/etc/systemd/system").into_iter().flatten().flatten() {
        let unit = e.file_name().to_string_lossy().to_string();
        if !unit.ends_with(".service") || unit.starts_with("nextpane") || !e.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Some(body) = read_small(&e.path(), 64 * 1024) else { continue };
        let get = |k: &str| body.lines().filter_map(|l| l.trim().strip_prefix(k)?.strip_prefix('=')).map(str::trim).collect::<Vec<_>>();
        let Some(exec) = get("ExecStart").first().map(|x| x.trim_start_matches(['-', '@', '+', '!', ':'])) else { continue };
        if !exec.split_whitespace().any(|t| NODE_BINS.contains(&t.trim_matches(['\'', '"']).rsplit('/').next().unwrap_or(t))) {
            continue;
        }
        let Some(dir) = get("WorkingDirectory").first().map(|d| d.trim_start_matches('-').to_string()) else { continue };
        let mut env: Vec<(String, String)> = get("EnvironmentFile").iter().filter_map(|f| read_small(Path::new(f.trim_start_matches('-')), 256 * 1024)).flat_map(|s| parse_dotenv(&s)).collect();
        env.extend(get("Environment").iter().flat_map(|e| parse_environment(e)));
        let running = read_small(Path::new(&format!("/sys/fs/cgroup/system.slice/{unit}/cgroup.events")), 256).is_some_and(|s| s.contains("populated 1"));
        let user = get("User").first().map_or("root".to_string(), |u| u.to_string());
        let start = exec.replace(&format!("{dir}/"), "");
        out.push(project(&dir, "systemd", unit.trim_end_matches(".service"), &user, start, env, running, format!("systemctl disable --now {unit}")));
    }
}

/// Git checkouts with a package.json in the usual places, one or two levels deep.
fn folders(users: &[User], out: &mut Vec<Found>) {
    let mut roots: Vec<String> = ["/var/www", "/srv", "/opt"].map(String::from).to_vec();
    roots.extend(users.iter().map(|u| u.home.clone()).filter(|h| h != "/" && !h.starts_with(HOME)));
    let owner = |p: &Path| fs::metadata(p).ok().and_then(|m| users.iter().find(|u| u.uid == m.uid()).map(|u| u.name.clone())).unwrap_or_else(|| "?".into());
    let is_project = |p: &Path| p.join("package.json").is_file() && p.join(".git").is_dir();
    let subdirs = |p: &Path| -> Vec<std::path::PathBuf> {
        fs::read_dir(p).into_iter().flatten().flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| !n.to_string_lossy().starts_with('.') && n != "node_modules")).take(200).collect()
    };
    for root in roots {
        for d1 in subdirs(Path::new(&root)) {
            let candidates = if is_project(&d1) { vec![d1] } else { subdirs(&d1).into_iter().filter(|d| is_project(d)).collect() };
            for d in candidates {
                out.push(project(&d.to_string_lossy(), "folder", "", &owner(&d), String::new(), vec![], false, String::new()));
            }
        }
    }
}

pub fn discover() -> crate::apps::Out {
    let users = users();
    let mut found = vec![];
    users.iter().for_each(|u| pm2(u, &mut found));
    systemd(&mut found);
    folders(&users, &mut found);
    // One entry per folder: what PM2 or systemd know beats a bare folder.
    let mut seen = HashSet::new();
    found.retain(|f| !f.dir.starts_with(HOME) && seen.insert(f.dir.trim_end_matches('/').to_string()));
    Ok((format!("{} app(s) found\n", found.len()), Some(serde_json::to_string(&found).unwrap())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsers() {
        assert_eq!(parse_dotenv("# c\nexport A=1\nB=\"two words\"\nC='x=y'\n"), [("A".into(), "1".into()), ("B".into(), "two words".into()), ("C".into(), "x=y".into())]);
        assert_eq!(parse_environment(r#""A=1 2" B=3"#), [("A".into(), "1 2".into()), ("B".into(), "3".into())]);
        assert_eq!(port_in("node server.js --port=4000"), Some(4000));
        assert_eq!(port_in("next start -p 3001"), Some(3001));
        assert_eq!(port_in("node index.js"), None);
    }

    #[test]
    fn project_folder() {
        let d = std::env::temp_dir().join(format!("np-disc-{}", std::process::id()));
        fs::create_dir_all(d.join(".git")).unwrap();
        fs::write(d.join(".git/config"), "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = https://bob:ghp_secret@github.com/acme/shop.git\n").unwrap();
        fs::write(d.join(".git/HEAD"), "ref: refs/heads/prod\n").unwrap();
        fs::write(d.join("package.json"), r#"{"name":"@acme/Shop","dependencies":{"next":"15"}}"#).unwrap();
        fs::write(d.join("pnpm-lock.yaml"), "").unwrap();
        fs::write(d.join(".env"), "DATABASE_URL=postgres://x\nPORT=4000\nSECRET=from-file\n").unwrap();
        let f = project(&d.to_string_lossy(), "pm2", "", "bob", "node server.js".into(), vec![("SECRET".into(), "from-pm2".into()), ("PM2_HOME".into(), "/x".into()), ("PATH".into(), "/bin".into())], true, String::new());
        fs::remove_dir_all(&d).ok();
        assert_eq!((f.name.as_str(), f.repo.as_str(), f.branch.as_str(), f.port, f.pm.as_str()), ("acme-shop", "https://github.com/acme/shop.git", "prod", Some(4000), "pnpm"));
        assert_eq!(f.framework.as_deref(), Some("Next.js"));
        assert_eq!(f.env.iter().map(|e| format!("{}={}", e.key, e.value)).collect::<Vec<_>>(), ["DATABASE_URL=postgres://x", "SECRET=from-pm2"]);
    }
}
