//! Security checks: dependency audit of a release and pending OS updates.
//!
//! The audit does not call npm, pnpm, yarn or bun (their audit commands and outputs all differ): it
//! walks `node_modules`, which every package manager but Yarn PnP produces, and sends the installed
//! package@versions to the npm registry's bulk advisory endpoint, the database `npm audit` uses.

use crate::apps::{app_dir, as_user, package_manager};
use nextpane_proto::{semver_satisfies, severity_rank, AppSpec, AuditReport, Dependency, HostUpdates, Vuln};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::Path,
    process::{Command as Cmd, Stdio},
};

// shortcut: public registry only; add a setting if hosts must use a private registry or a proxy.
const ADVISORIES: &str = "https://registry.npmjs.org/-/npm/v1/security/advisories/bulk";
/// Safety net against pathological trees (a large Next.js app has 1-2k packages).
const MAX_PACKAGES: usize = 20_000;

type Tree = BTreeMap<String, BTreeSet<String>>;

/// Files in a release belong to the app user: read at most 64 KB.
fn read_small(p: &Path) -> Option<String> {
    let mut s = String::new();
    fs::File::open(p).ok()?.take(64 * 1024).read_to_string(&mut s).ok()?;
    Some(s)
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 214 && n.bytes().all(|c| c.is_ascii_alphanumeric() || b"@/._-~".contains(&c))
}

fn valid_version(v: &str) -> bool {
    !v.is_empty() && v.len() <= 64 && v.bytes().all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c))
}

fn name_version(pkg: &Path) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(&read_small(&pkg.join("package.json"))?).ok()?;
    let (n, ver) = (v["name"].as_str()?, v["version"].as_str()?);
    (valid_name(n) && valid_version(ver)).then(|| (n.to_string(), ver.to_string()))
}

/// Every package@version under a `node_modules` folder: npm/yarn/bun nesting, scopes, pnpm's `.pnpm` store.
fn walk(nm: &Path, tree: &mut Tree, count: &mut usize, depth: u32) {
    let Ok(rd) = fs::read_dir(nm) else { return };
    if depth > 64 {
        return;
    }
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let p = e.path();
        if name == ".pnpm" {
            for s in fs::read_dir(&p).into_iter().flatten().flatten() {
                walk(&s.path().join("node_modules"), tree, count, depth + 1);
            }
        } else if name.starts_with('@') {
            for s in fs::read_dir(&p).into_iter().flatten().flatten() {
                visit(&s.path(), tree, count, depth);
            }
        } else if !name.starts_with('.') {
            visit(&p, tree, count, depth);
        }
    }
}

fn visit(dir: &Path, tree: &mut Tree, count: &mut usize, depth: u32) {
    if *count >= MAX_PACKAGES {
        return;
    }
    if let Some((n, v)) = name_version(dir) {
        if tree.entry(n).or_default().insert(v) {
            *count += 1;
        }
    }
    // Symlinks (pnpm, workspaces) lead to packages that are listed where they really live.
    if fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        walk(&dir.join("node_modules"), tree, count, depth + 1);
    }
}

/// package.json dependencies with the version actually installed.
fn direct(rel: &Path) -> BTreeMap<String, Dependency> {
    let mut out = BTreeMap::new();
    let Some(pkg) = read_small(&rel.join("package.json")).and_then(|s| serde_json::from_str::<Value>(&s).ok()) else { return out };
    for (field, dev) in [("devDependencies", true), ("dependencies", false)] {
        for (n, w) in pkg[field].as_object().into_iter().flatten().filter(|(n, _)| valid_name(n)) {
            let installed = name_version(&rel.join("node_modules").join(n)).map(|x| x.1);
            out.insert(n.clone(), Dependency { wanted: w.as_str().unwrap_or_default().chars().take(100).collect(), installed, dev });
        }
    }
    out
}

/// POST the tree to the advisory endpoint (curl, as the app user) and keep the matching versions.
fn advisories(tree: &Tree) -> Result<Vec<Vuln>, String> {
    let mut c = as_user("curl")?;
    c.args(["-sS", "--fail", "--max-time", "60", "--compressed", "-X", "POST", "-H", "content-type: application/json", "--data-binary", "@-", ADVISORIES]);
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("curl: {e}"))?;
    child.stdin.take().unwrap().write_all(serde_json::to_string(tree).unwrap().as_bytes()).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let resp: BTreeMap<String, Vec<Value>> = serde_json::from_slice(&out.stdout).map_err(|e| format!("unexpected answer: {e}"))?;
    Ok(matches(tree, &resp))
}

fn matches(tree: &Tree, resp: &BTreeMap<String, Vec<Value>>) -> Vec<Vuln> {
    let mut vulns = vec![];
    for (name, advs) in resp {
        let Some(versions) = tree.get(name) else { continue };
        for a in advs {
            let range = a["vulnerable_versions"].as_str().unwrap_or("*");
            // The endpoint already filtered on our versions: when the range is unreadable, trust it.
            for v in versions.iter().filter(|v| semver_satisfies(v, range).unwrap_or(true)) {
                let s = |k: &str| a[k].as_str().unwrap_or_default().chars().take(300).collect::<String>();
                vulns.push(Vuln { name: name.clone(), version: v.clone(), id: a["id"].as_u64().unwrap_or(0), url: s("url"), title: s("title"), severity: s("severity"), range: range.into() });
            }
        }
    }
    vulns.sort_by(|a, b| severity_rank(&b.severity).cmp(&severity_rank(&a.severity)).then_with(|| a.name.cmp(&b.name)));
    vulns
}

pub fn report(rel: &Path) -> AuditReport {
    let (mut tree, mut n) = (Tree::new(), 0);
    walk(&rel.join("node_modules"), &mut tree, &mut n, 0);
    let mut r = AuditReport { packages: n as u32, direct: direct(rel), pm: package_manager(rel).into(), ..Default::default() };
    if n == 0 {
        r.error = Some(if rel.join(".pnp.cjs").exists() { "Yarn Plug'n'Play has no node_modules to inspect" } else { "no installed packages found" }.into());
        return r;
    }
    match advisories(&tree) {
        Ok(v) => r.vulns = v,
        Err(e) => r.error = Some(format!("advisory database unreachable: {e}")),
    }
    r
}

fn summary(r: &AuditReport) -> String {
    let count = |s: &str| r.vulns.iter().filter(|v| v.severity == s).count();
    format!("{} packages audited: {} critical, {} high, {} moderate, {} low\n", r.packages, count("critical"), count("high"), count("moderate"), count("low"))
}

pub fn audit(app: &str) -> crate::apps::Out {
    let rel = app_dir(app).join("current");
    if !rel.exists() {
        return Err(format!("{app} is not deployed yet"));
    }
    let r = report(&rel);
    let text = r.error.clone().map_or_else(|| summary(&r), |e| format!("{}{e}\n", summary(&r)));
    Ok((text, Some(serde_json::to_string(&r).unwrap())))
}

/// Deploy step: refuse a release whose dependencies have a vulnerability at or above the app's gate.
/// When the advisory database cannot be reached the deploy goes on (a registry outage must not block
/// every deploy), with a warning in the log.
pub fn gate(log: &mut String, spec: &AppSpec, rel: &Path) -> Result<(), String> {
    log.push_str(&format!("\n$ audit (block at {} or worse)\n", spec.audit_gate));
    let r = report(rel);
    if let Some(e) = &r.error {
        log.push_str(&format!("warning: audit skipped, {e}\n"));
        return Ok(());
    }
    log.push_str(&summary(&r));
    let min = severity_rank(&spec.audit_gate);
    let bad: Vec<&Vuln> = r.vulns.iter().filter(|v| severity_rank(&v.severity) >= min).collect();
    for v in bad.iter().take(30) {
        log.push_str(&format!("  {} {}@{}: {} ({})\n", v.severity, v.name, v.version, v.title, v.url));
    }
    if bad.is_empty() {
        return Ok(());
    }
    Err(format!("{} known vulnerabilit{} at '{}' or worse: deploy blocked by the audit gate (update the dependencies, or lower the gate in Settings)", bad.len(), if bad.len() == 1 { "y" } else { "ies" }, spec.audit_gate))
}

// ---------- OS updates ----------

/// `apt list --upgradable` lines: `name/suite1,suite2 version arch [upgradable from: old]`.
fn parse_apt(s: &str) -> HostUpdates {
    let mut u = HostUpdates { manager: "apt".into(), ..Default::default() };
    for l in s.lines().filter(|l| l.contains("[upgradable from")) {
        u.total += 1;
        let Some((name, rest)) = l.split_once('/') else { continue };
        if rest.split_whitespace().next().is_some_and(|suites| suites.split(',').any(|x| x.ends_with("-security"))) {
            u.security += 1;
            u.packages.push(name.to_string());
        }
    }
    u
}

/// `<pm> updateinfo list --security` lines: `RHSA-2024:1234 Important/Sec. openssl-libs-1:3.0.7-27.el9.x86_64`;
/// `<pm> check-update` lines: `openssl.x86_64  1:3.0.7-27.el9  baseos`.
fn parse_dnf(manager: &str, security: &str, all: &str) -> HostUpdates {
    let names: BTreeSet<String> = security
        .lines()
        .filter_map(|l| l.split_whitespace().nth(2))
        .filter_map(|nevra| Some(nevra.rsplit_once('.')?.0.rsplitn(3, '-').nth(2)?.to_string()))
        .collect();
    let total = all.lines().take_while(|l| !l.starts_with("Obsoleting")).filter(|l| l.split_whitespace().count() == 3 && l.split_whitespace().next().is_some_and(|p| p.contains('.'))).count();
    HostUpdates { manager: manager.into(), total: total as u32, security: names.len() as u32, packages: names.into_iter().collect() }
}

/// Reads the package manager's cache only (refreshed by apt-daily / dnf-makecache), no network.
pub fn host_updates() -> crate::apps::Out {
    let out = |prog: &str, args: &[&str]| Cmd::new(prog).args(args).env("LANG", "C").stdin(Stdio::null()).stderr(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).to_string());
    let has = |p: &str| Path::new(p).exists();
    let mut u = if has("/usr/bin/apt") {
        parse_apt(&out("apt", &["list", "--upgradable"]).map_err(|e| format!("apt: {e}"))?)
    } else if let Some(pm) = ["dnf", "yum"].into_iter().find(|p| has(&format!("/usr/bin/{p}"))) {
        let sec = out(pm, &["-q", "-C", "updateinfo", "list", "--security"]).map_err(|e| format!("{pm}: {e}"))?;
        parse_dnf(pm, &sec, &out(pm, &["-q", "-C", "check-update"]).unwrap_or_default())
    } else {
        return Err("no apt, dnf or yum on this host".into());
    };
    u.packages.truncate(50);
    Ok((format!("{} updates, {} security\n", u.total, u.security), Some(serde_json::to_string(&u).unwrap())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_walk_and_matching() {
        let d = std::env::temp_dir().join(format!("np-audit-{}", std::process::id()));
        let pkg = |p: &str, n: &str, v: &str| {
            fs::create_dir_all(d.join(p)).unwrap();
            fs::write(d.join(p).join("package.json"), format!(r#"{{"name":"{n}","version":"{v}"}}"#)).unwrap();
        };
        pkg("node_modules/minimist", "minimist", "1.2.5");
        pkg("node_modules/a/node_modules/minimist", "minimist", "1.2.8");
        pkg("node_modules/@scope/b", "@scope/b", "2.0.0");
        pkg("node_modules/.pnpm/lodash@4.17.4/node_modules/lodash", "lodash", "4.17.4");
        pkg("node_modules/evil", "x; rm -rf /", "1.0.0");
        fs::write(d.join("package.json"), r#"{"dependencies":{"minimist":"^1.2.0"},"devDependencies":{"@scope/b":"2"}}"#).unwrap();
        let (mut t, mut n) = (Tree::new(), 0);
        walk(&d.join("node_modules"), &mut t, &mut n, 0);
        assert_eq!(n, 4, "{t:?}");
        assert_eq!(t["minimist"].len(), 2);
        let dir = direct(&d);
        assert_eq!(dir["minimist"], Dependency { wanted: "^1.2.0".into(), installed: Some("1.2.5".into()), dev: false });
        assert!(dir["@scope/b"].dev);
        let resp: BTreeMap<String, Vec<Value>> = serde_json::from_str(r#"{"minimist":[{"id":1,"url":"u","title":"t","severity":"critical","vulnerable_versions":">=1.0.0 <1.2.6"}],
            "lodash":[{"id":2,"url":"u","title":"t","severity":"moderate","vulnerable_versions":"<4.17.5"}]}"#).unwrap();
        let v = matches(&t, &resp);
        assert_eq!(v.iter().map(|v| format!("{}@{} {}", v.name, v.version, v.severity)).collect::<Vec<_>>(), ["minimist@1.2.5 critical", "lodash@4.17.4 moderate"]);
        fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn os_updates() {
        let apt = "Listing...\nopenssl/jammy-updates,jammy-security 3.0.2-0ubuntu1.18 amd64 [upgradable from: 3.0.2-0ubuntu1.15]\ncurl/jammy-updates 7.81.0-1ubuntu1.20 amd64 [upgradable from: 7.81.0-1ubuntu1.18]\n";
        let u = parse_apt(apt);
        assert_eq!((u.total, u.security, u.packages), (2, 1, vec!["openssl".to_string()]));
        let sec = "RHSA-2024:1234 Important/Sec. openssl-libs-1:3.0.7-27.el9.x86_64\nRHSA-2024:1234 Important/Sec. openssl-1:3.0.7-27.el9.x86_64\n";
        let all = "\nopenssl.x86_64     1:3.0.7-27.el9   baseos\nopenssl-libs.x86_64  1:3.0.7-27.el9  baseos\nvim.x86_64 2:9.0-1.el9 appstream\nObsoleting Packages\nfoo.x86_64 1-1 baseos\n";
        let u = parse_dnf("dnf", sec, all);
        assert_eq!((u.total, u.security, u.packages), (3, 2, vec!["openssl".to_string(), "openssl-libs".to_string()]));
    }
}
