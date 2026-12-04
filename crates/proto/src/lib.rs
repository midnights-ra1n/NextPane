//! Wire protocol shared by the NextPane server and agent.
//! Every message is one JSON text frame on the agent WebSocket.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::IpAddr;

/// Agent -> server.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum AgentMsg {
    Hello(HostInfo),
    Metrics(Metrics),
    /// Answer to a `ServerMsg::Cmd` with the same id. `data` carries a command-specific value
    /// (deployed commit sha, generated public key...).
    Result { id: u64, ok: bool, output: String, #[serde(default)] data: Option<String> },
    /// Current head of an auto-deployed app's branch (sent on every poll).
    Head { app: String, sha: String },
}

/// Server -> agent.
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ServerMsg {
    /// Sent once, the first time a host enrolls. The agent stores it and presents it on reconnect.
    Welcome { host_secret: String },
    /// Desired state, sent after every (re)connection.
    Sync {
        apps: Vec<AppSpec>,
        ssh_keys: Vec<String>,
        metrics_interval: u64,
        poll_interval: u64,
        /// Shared deploy key (OpenSSH private key) used by git for every app without its own key.
        #[serde(default)]
        git_key: Option<String>,
    },
    Cmd { id: u64, cmd: Command },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Command {
    Deploy { app: AppSpec, env: Vec<EnvVar>, sha: Option<String> },
    /// Rewrite unit, env file and firewall rules; restart the app if it was deployed.
    Configure { app: AppSpec, env: Vec<EnvVar> },
    Action { app: String, action: AppAction },
    Remove { app: String },
    ClearCache { app: String, paths: Vec<String> },
    Logs { app: String, lines: u32 },
    DeployKey { app: String },
    SshKeys { keys: Vec<String> },
    /// `files` maps release asset names to sha256; the agent picks the one for its arch/install method.
    SelfUpdate { base_url: String, version: String, files: BTreeMap<String, String> },
    /// Switch `current` back to a release still on disk (no rebuild) and restart.
    Rollback { app: AppSpec, env: Vec<EnvVar>, sha: String },
    /// Known vulnerabilities and direct dependencies of the live release; `data` is an `AuditReport`.
    Audit { app: String },
    /// Pending OS package updates; `data` is a `HostUpdates`.
    HostUpdates,
    /// Node.js apps already on the host outside NextPane (PM2, systemd, project folders);
    /// `data` is a `Vec<Found>`.
    Discover,
}

/// Features an agent supports beyond the original command set, announced in `HostInfo::caps`.
/// Agents older than this list announce nothing: the panel refuses what they would silently ignore.
pub const CAPS: &[&str] = &["rollback", "release_cmd", "shared_paths", "audit", "audit_gate", "host_updates", "discover"];

impl Command {
    /// Capabilities the agent needs to run this command correctly.
    pub fn needs(&self) -> Vec<&'static str> {
        let spec = match self {
            Command::Rollback { .. } => return vec!["rollback"],
            Command::Audit { .. } => return vec!["audit"],
            Command::HostUpdates => return vec!["host_updates"],
            Command::Discover => return vec!["discover"],
            Command::Deploy { app, .. } => app,
            _ => return vec![],
        };
        let mut n = vec![];
        if !spec.release_cmd.is_empty() {
            n.push("release_cmd");
        }
        if !spec.shared_paths.is_empty() {
            n.push("shared_paths");
        }
        if !spec.audit_gate.is_empty() {
            n.push("audit_gate");
        }
        n
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AppAction { Start, Stop, Restart }

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct HostInfo {
    pub version: String,
    pub hostname: String,
    pub os: String,
    pub kernel: String,
    pub arch: String,
    pub cpus: u32,
    pub mem_total: u64,
    pub firewall: String,
    /// deb | rpm | binary
    pub install: String,
    /// Local address the agent uses to reach the panel (apps are served on <ip>:<port>).
    #[serde(default)]
    pub ip: String,
    /// See `CAPS`.
    #[serde(default)]
    pub caps: Vec<String>,
    /// `node --version` with the apps' PATH (e.g. `v22.11.0`), empty when Node.js is missing.
    #[serde(default)]
    pub node: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Metrics {
    pub ts: u64,
    /// Whole-host CPU usage, percent of total capacity.
    pub cpu: f32,
    pub load: [f32; 3],
    pub mem_used: u64,
    pub mem_total: u64,
    pub swap_used: u64,
    pub swap_total: u64,
    pub disk_used: u64,
    pub disk_total: u64,
    /// Bytes per second, all interfaces but loopback.
    pub net_rx: u64,
    pub net_tx: u64,
    pub uptime: u64,
    pub apps: Vec<AppMetrics>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct AppMetrics {
    pub name: String,
    pub running: bool,
    /// Percent of total host capacity, so it is directly comparable with `Metrics::cpu`.
    pub cpu: f32,
    pub mem: u64,
    pub disk: u64,
    /// discord.js version found in the deployed release (the app is a Discord bot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discord_js: Option<String>,
    /// Framework detected from the deployed package.json (Next.js, Nuxt, Vue...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
    /// Commit (12 chars) of the release `current` points to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// Commits (12 chars) of the releases still on disk, newest first: instant rollback targets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub releases: Vec<String>,
    /// Automatic restarts since the app was last started on purpose (systemd NRestarts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarts: Option<u32>,
    /// How the process last ended (systemd Result: success, exit-code, signal, oom-kill...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct AppSpec {
    pub name: String,
    pub repo: String,
    pub branch: String,
    /// Empty = detected from the lockfile.
    #[serde(default)]
    pub install_cmd: String,
    /// Empty = `<pm> run build` when package.json has a build script.
    #[serde(default)]
    pub build_cmd: String,
    /// Empty = `npm start`.
    #[serde(default)]
    pub start_cmd: String,
    #[serde(default)]
    pub port: Option<u16>,
    /// systemd CPUQuota, 100 = one full core.
    #[serde(default)]
    pub cpu_percent: Option<u32>,
    #[serde(default)]
    pub memory_mb: Option<u64>,
    /// Paths relative to the release dir, wiped by "clear cache".
    #[serde(default)]
    pub cache_paths: Vec<String>,
    #[serde(default)]
    pub auto_deploy: bool,
    #[serde(default)]
    pub firewall: Vec<FwRule>,
    /// Paths relative to the release kept across deploys (uploads, SQLite files...), symlinked into
    /// every release from `apps/<name>/shared/`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_paths: Vec<String>,
    /// Run after the build, before the new release starts (e.g. database migrations). Failing aborts the deploy.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub release_cmd: String,
    /// Fail the deploy when the installed dependencies have a known vulnerability of this severity or
    /// worse: low | moderate | high | critical. Empty = never.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub audit_gate: String,
}

pub const SEVERITIES: [&str; 4] = ["low", "moderate", "high", "critical"];

/// 0 (low) to 3 (critical); unknown severities count as low.
pub fn severity_rank(s: &str) -> usize {
    SEVERITIES.iter().position(|x| *x == s).unwrap_or(0)
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct AuditReport {
    /// Distinct package@version installed in the release (whole tree).
    pub packages: u32,
    pub vulns: Vec<Vuln>,
    /// package.json dependencies: name -> what is asked and what is installed.
    pub direct: BTreeMap<String, Dependency>,
    /// Package manager detected from the lockfile.
    pub pm: String,
    /// Set when the advisory database could not be reached (the dependency list is still valid).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Vuln {
    pub name: String,
    pub version: String,
    /// Advisory id in the npm registry, with its GitHub advisory URL.
    pub id: u64,
    pub url: String,
    pub title: String,
    pub severity: String,
    /// Affected range, e.g. `>=1.0.0 <1.2.6`.
    pub range: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Dependency {
    pub wanted: String,
    pub installed: Option<String>,
    pub dev: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct HostUpdates {
    /// apt | dnf | yum
    pub manager: String,
    pub total: u32,
    pub security: u32,
    /// Names of the packages with a security update (at most 50).
    pub packages: Vec<String>,
}

/// An app found on a host, ready to become a NextPane app.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Found {
    /// pm2 | systemd | folder
    pub source: String,
    /// Suggested NextPane name (valid app name).
    pub name: String,
    /// Process name in PM2 or unit name in systemd.
    #[serde(default)]
    pub process: String,
    pub dir: String,
    pub repo: String,
    pub branch: String,
    pub port: Option<u16>,
    pub start_cmd: String,
    /// User the app runs as today.
    pub user: String,
    pub pm: String,
    pub framework: Option<String>,
    pub running: bool,
    /// Command that stops the old process once the NextPane copy works.
    pub stop_hint: String,
    /// From the process manager and the project's `.env` file.
    pub env: Vec<EnvVar>,
}

/// Lowercase, `[a-z0-9-]`, at most 24 characters: a valid app name made from anything.
pub fn app_name_from(s: &str) -> String {
    let mut n: String = s.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    while n.contains("--") {
        n = n.replace("--", "-");
    }
    let n: String = n.trim_matches('-').chars().take(24).collect();
    let n = n.trim_end_matches('-').to_string();
    if n.is_empty() { "app".into() } else { n }
}

fn parse_semver(v: &str) -> Option<(u64, u64, u64, bool)> {
    let v = v.trim().trim_start_matches(['v', '=']);
    let (core, pre) = match v.split_once(['-', '+']) {
        Some((c, rest)) => (c, v.as_bytes()[c.len()] == b'-' && !rest.is_empty()),
        None => (v, false),
    };
    let mut n = core.split('.').map(|x| x.parse::<u64>());
    let r = (n.next()?.ok()?, n.next().unwrap_or(Ok(0)).ok()?, n.next().unwrap_or(Ok(0)).ok()?);
    // A prerelease sorts before its release: 1.2.3-beta < 1.2.3.
    Some((r.0, r.1, r.2, !pre))
}

/// Does `version` fall in a node-semver range made of `||` alternatives of space-separated
/// comparators (`>=1.0.0 <1.2.6 || 2.0.0`), the form npm advisories use? None when it cannot tell.
// shortcut: no hyphen ranges, x-ranges, ~ or ^ (advisory ranges do not use them); extend if parsing fails.
pub fn semver_satisfies(version: &str, range: &str) -> Option<bool> {
    let v = parse_semver(version)?;
    let mut any = false;
    for alt in range.split("||") {
        let mut ok = true;
        for c in alt.split_whitespace() {
            if c == "*" {
                continue;
            }
            let (op, rest) = ["<=", ">=", "<", ">", "="].iter().find_map(|op| c.strip_prefix(op).map(|r| (*op, r))).unwrap_or(("=", c));
            let b = parse_semver(rest)?;
            ok &= match op { "<=" => v <= b, ">=" => v >= b, "<" => v < b, ">" => v > b, _ => v == b };
        }
        any |= ok;
    }
    Some(any)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct FwRule {
    pub port: u16,
    /// tcp | udp
    pub proto: String,
    /// IP or CIDR; None = anywhere.
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct EnvVar {
    pub key: String,
    pub value: String,
}

fn no_ctrl(field: &str, v: &str) -> Result<(), String> {
    if v.chars().any(|c| c == '\n' || c == '\r' || c == '\0') {
        return Err(format!("{field}: line breaks are not allowed"));
    }
    Ok(())
}

pub fn valid_app_name(n: &str) -> bool {
    // <= 24 chars so firewall chain names ("NP-" + name) stay under iptables' 28-char limit.
    let b = n.as_bytes();
    !b.is_empty() && b.len() <= 24 && b[0] != b'-'
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

pub fn valid_env_key(k: &str) -> bool {
    let b = k.as_bytes();
    !b.is_empty() && !b[0].is_ascii_digit() && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

pub fn valid_branch(b: &str) -> bool {
    !b.is_empty() && !b.starts_with('-') && !b.contains("..") && b.len() <= 200
        && b.bytes().all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(&c))
}

pub fn valid_cidr(s: &str) -> bool {
    let (ip, prefix) = s.split_once('/').map_or((s, None), |(a, p)| (a, Some(p)));
    let Ok(ip) = ip.parse::<IpAddr>() else { return false };
    match prefix {
        None => true,
        Some(p) => p.parse::<u8>().is_ok_and(|p| p <= if ip.is_ipv4() { 32 } else { 128 }),
    }
}

pub fn valid_rel_path(p: &str) -> bool {
    !p.is_empty() && !p.starts_with('/') && p.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
        && no_ctrl("path", p).is_ok()
}

pub fn valid_ssh_pubkey(k: &str) -> bool {
    let k = k.trim();
    no_ctrl("key", k).is_ok()
        && ["ssh-", "ecdsa-", "sk-"].iter().any(|p| k.starts_with(p))
        && k.split_whitespace().count() >= 2
}

impl AppSpec {
    /// Checked by the server on input and again by the agent before touching the host.
    pub fn validate(&self) -> Result<(), String> {
        if !valid_app_name(&self.name) {
            return Err("name: 1-24 chars, lowercase letters, digits and '-'".into());
        }
        if self.repo.is_empty() || self.repo.starts_with('-') || self.repo.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("repo: invalid git URL".into());
        }
        if !valid_branch(&self.branch) {
            return Err("branch: invalid".into());
        }
        no_ctrl("install_cmd", &self.install_cmd)?;
        no_ctrl("build_cmd", &self.build_cmd)?;
        no_ctrl("start_cmd", &self.start_cmd)?;
        no_ctrl("release_cmd", &self.release_cmd)?;
        if !self.audit_gate.is_empty() && !SEVERITIES.contains(&self.audit_gate.as_str()) {
            return Err("audit gate: low, moderate, high or critical".into());
        }
        if self.cpu_percent == Some(0) || self.memory_mb == Some(0) {
            return Err("limits must be > 0".into());
        }
        if let Some(p) = self.cache_paths.iter().find(|p| !valid_rel_path(p)) {
            return Err(format!("cache path '{p}' must be relative, without '..'"));
        }
        if let Some(p) = self.shared_paths.iter().find(|p| !valid_rel_path(p) || *p == "node_modules" || p.starts_with("node_modules/")) {
            return Err(format!("shared path '{p}' must be relative, without '..', outside node_modules"));
        }
        for r in &self.firewall {
            if r.port == 0 || !(r.proto == "tcp" || r.proto == "udp") {
                return Err("firewall: port 1-65535, proto tcp|udp".into());
            }
            if r.source.as_deref().is_some_and(|s| !valid_cidr(s)) {
                return Err("firewall: source must be an IP or CIDR".into());
            }
        }
        Ok(())
    }
}

pub fn validate_env(env: &[EnvVar]) -> Result<(), String> {
    for v in env {
        if !valid_env_key(&v.key) {
            return Err(format!("invalid variable name '{}'", v.key));
        }
        no_ctrl(&v.key, &v.value)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> AppSpec {
        AppSpec { name: "web".into(), repo: "git@github.com:a/b.git".into(), branch: "main".into(), ..Default::default() }
    }

    #[test]
    fn semver() {
        assert_eq!(semver_satisfies("1.2.5", ">=1.0.0 <1.2.6"), Some(true));
        assert_eq!(semver_satisfies("1.2.6", ">=1.0.0 <1.2.6"), Some(false));
        assert_eq!(semver_satisfies("4.17.21", "<4.17.5"), Some(false));
        assert_eq!(semver_satisfies("4.17.23", ">=4.0.0 <=4.17.23"), Some(true));
        assert_eq!(semver_satisfies("2.1.0", "<1.0.0 || >=2.0.0 <2.1.1"), Some(true));
        assert_eq!(semver_satisfies("1.5.0", "<1.0.0 || >=2.0.0 <2.1.1"), Some(false));
        assert_eq!(semver_satisfies("3.0.0", "*"), Some(true));
        assert_eq!(semver_satisfies("1.2.3-beta.1", "<1.2.3"), Some(true));
        assert_eq!(semver_satisfies("1.2.3", "~1.2"), None);
        assert_eq!(severity_rank("critical"), 3);
        for (raw, want) in [("My_Site.com", "my-site-com"), ("--x--", "x"), ("", "app"), ("@scope/api server", "scope-api-server")] {
            assert_eq!(app_name_from(raw), want);
            assert!(valid_app_name(&app_name_from(raw)));
        }
        assert!(valid_app_name(&app_name_from(&"a-".repeat(30))));
    }

    #[test]
    fn validation() {
        assert!(spec().validate().is_ok());
        for bad in ["", "-x", "Web", "a_b", "abcdefghijklmnopqrstuvwxy"] {
            assert!(!valid_app_name(bad), "{bad}");
        }
        assert!(AppSpec { repo: "--upload-pack=x".into(), ..spec() }.validate().is_err());
        assert!(AppSpec { branch: "-f".into(), ..spec() }.validate().is_err());
        assert!(AppSpec { start_cmd: "node a\nUser=root".into(), ..spec() }.validate().is_err());
        assert!(AppSpec { cache_paths: vec!["../etc".into()], ..spec() }.validate().is_err());
        assert!(AppSpec { cache_paths: vec![".next/cache".into()], ..spec() }.validate().is_ok());
        assert!(AppSpec { shared_paths: vec!["public/uploads".into()], ..spec() }.validate().is_ok());
        assert!(AppSpec { shared_paths: vec!["../data".into()], ..spec() }.validate().is_err());
        assert!(AppSpec { shared_paths: vec!["node_modules".into()], ..spec() }.validate().is_err());
        assert!(AppSpec { release_cmd: "npx prisma migrate deploy\nUser=root".into(), ..spec() }.validate().is_err());
        let deploy = |s: AppSpec| Command::Deploy { app: s, env: vec![], sha: None }.needs();
        assert!(deploy(spec()).is_empty());
        assert_eq!(deploy(AppSpec { release_cmd: "x".into(), shared_paths: vec!["d".into()], ..spec() }), ["release_cmd", "shared_paths"]);
        assert!(valid_cidr("10.0.0.0/8") && valid_cidr("::1") && valid_cidr("2001:db8::/32"));
        assert!(!valid_cidr("10.0.0.0/33") && !valid_cidr("any") && !valid_cidr("1.2.3.4; rm"));
        assert!(validate_env(&[EnvVar { key: "1A".into(), value: "x".into() }]).is_err());
        assert!(validate_env(&[EnvVar { key: "A".into(), value: "x\ny".into() }]).is_err());
        assert!(valid_ssh_pubkey("ssh-ed25519 AAAA me@x") && !valid_ssh_pubkey("ssh-ed25519 A\nB"));
    }
}
