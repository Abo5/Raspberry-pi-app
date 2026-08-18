//! `agent.toml` load + defaults (planning/05-AGENT.md §8).
//!
//! Resolution order for the file: `$AGENT_CONFIG` → `$XDG_CONFIG_HOME/raspberry-agent/agent.toml`
//! → `~/.config/raspberry-agent/agent.toml` → `/etc/raspberry-agent/agent.toml`.
//! Missing file → defaults are written to the user path on first run so the
//! operator has something to edit. Invalid file → the last good config is kept
//! (hot reload) or defaults are used at startup, and the error is logged — never
//! a silent half-applied config.
//!
//! Env vars still override the file, so a one-off `AGENT_BIND=… cargo run` works.

use std::path::{Path, PathBuf};

use rand::Rng;
use serde::{Deserialize, Serialize};

/// Metric-store defaults live here so both the agent and the compactor agree.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Where the SQLite database lives. Relative paths resolve against the state dir.
    /// Point this at an attached SSD to spare the SD card (data-model §8).
    pub path: String,
    pub raw_retention_days: i64,
    pub rollup_1m_retention_days: i64,
    pub rollup_10m_retention_days: i64,
    pub rollup_1h_retention_days: i64,
    /// How often raw samples are rolled into tiers and old rows pruned.
    pub compact_interval_s: u64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        StorageConfig {
            path: "metrics.db".into(),
            raw_retention_days: 90,
            rollup_1m_retention_days: 90,
            rollup_10m_retention_days: 365,
            rollup_1h_retention_days: 730,
            compact_interval_s: 300,
        }
    }
}

/// One allow-listed action. `command` is always shown to the user verbatim
/// (design decision 5) — the client never sends a command, only an id.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ActionConfig {
    pub id: String,
    pub category: String,
    pub name: String,
    pub command: String,
    #[serde(default = "default_duration")]
    pub expected_duration_s: u64,
    #[serde(default)]
    pub destructive: bool,
    #[serde(default)]
    pub drops_tunnel: bool,
    /// Routed through the root helper instead of being run by the agent user.
    #[serde(default)]
    pub privileged: bool,
    #[serde(default)]
    pub confirm_text: Option<String>,
}

fn default_duration() -> u64 {
    5
}

/// A persisted alert rule as it appears in `agent.toml`. Rules the user creates
/// in the app live in SQLite; these are the shipped defaults, seeded once.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RuleConfig {
    pub id: String,
    pub series_key: String,
    pub op: String, // "above" | "below"
    pub threshold: f64,
    #[serde(default = "default_dwell")]
    pub dwell_s: f64,
    #[serde(default = "default_severity")]
    pub severity: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub notify: bool,
}

fn default_dwell() -> f64 {
    60.0
}
fn default_severity() -> String {
    "warning".into()
}
fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
struct AgentSection {
    name: String,
    bind_addr: String,
    sampling_interval_s: u64,
    log_level: String,
    /// Grace period a PTY stays alive after a transport drop (spec §4 reattach).
    shell_grace_s: u64,
}

impl Default for AgentSection {
    fn default() -> Self {
        AgentSection {
            name: hostname(),
            bind_addr: "0.0.0.0:8443".into(),
            sampling_interval_s: 5,
            log_level: "info".into(),
            shell_grace_s: 120,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct FileConfig {
    agent: AgentSection,
    storage: StorageConfig,
    #[serde(rename = "actions")]
    actions: Vec<ActionConfig>,
    #[serde(rename = "rules")]
    rules: Vec<RuleConfig>,
}

/// The flattened, ready-to-use config the rest of the agent reads.
#[derive(Clone, Debug)]
pub struct Config {
    pub name: String,
    pub bind_addr: String,
    pub interval_s: u64,
    pub log_level: String,
    pub shell_grace_s: u64,
    pub token: String,
    pub storage: StorageConfig,
    pub actions: Vec<ActionConfig>,
    pub default_rules: Vec<RuleConfig>,
    /// Absolute path of the file this config came from (None = built-in defaults).
    pub source: Option<PathBuf>,
    /// Directory for the database, token, and audit log.
    pub state_dir: PathBuf,
}

impl Config {
    pub fn load() -> Self {
        let state_dir = state_dir();
        let _ = std::fs::create_dir_all(&state_dir);

        let (file, source) = match config_path() {
            Some(p) if p.exists() => match parse_file(&p) {
                Ok(f) => (f, Some(p)),
                Err(e) => {
                    tracing::error!(
                        "agent.toml at {} is invalid ({e}); using defaults",
                        p.display()
                    );
                    (default_file(), None)
                }
            },
            Some(p) => {
                let f = default_file();
                if let Err(e) = write_default(&p, &f) {
                    tracing::warn!(
                        "could not write a starter agent.toml to {}: {e}",
                        p.display()
                    );
                } else {
                    tracing::info!("wrote a starter agent.toml to {}", p.display());
                }
                (f, Some(p))
            }
            None => (default_file(), None),
        };

        Config::from_file(file, source, state_dir)
    }

    /// Re-read the same source. `Err` means "keep the config you already have".
    pub fn reload(&self) -> anyhow::Result<Config> {
        let path = self
            .source
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no config file to reload"))?;
        let file = parse_file(&path)?;
        let mut next = Config::from_file(file, Some(path), self.state_dir.clone());
        // The bearer token is an identity, not a preference: never rotate it on reload.
        next.token = self.token.clone();
        Ok(next)
    }

    fn from_file(f: FileConfig, source: Option<PathBuf>, state_dir: PathBuf) -> Config {
        let name = std::env::var("AGENT_NAME").unwrap_or(f.agent.name);
        let bind_addr = std::env::var("AGENT_BIND").unwrap_or(f.agent.bind_addr);
        let interval_s = std::env::var("AGENT_INTERVAL_S")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(f.agent.sampling_interval_s)
            .max(1);
        let token = std::env::var("AGENT_TOKEN").unwrap_or_else(|_| persisted_token(&state_dir));
        Config {
            name,
            bind_addr,
            interval_s,
            log_level: f.agent.log_level,
            shell_grace_s: f.agent.shell_grace_s,
            token,
            storage: f.storage,
            actions: f.actions,
            default_rules: f.rules,
            source,
            state_dir,
        }
    }

    /// Absolute path of the metric database.
    pub fn db_path(&self) -> PathBuf {
        let p = Path::new(&self.storage.path);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.state_dir.join(p)
        }
    }

    pub fn audit_log_path(&self) -> PathBuf {
        self.state_dir.join("shell-audit.log")
    }

    pub fn action(&self, id: &str) -> Option<&ActionConfig> {
        self.actions.iter().find(|a| a.id == id)
    }
}

fn parse_file(path: &Path) -> anyhow::Result<FileConfig> {
    let text = std::fs::read_to_string(path)?;
    let f: FileConfig = toml::from_str(&text)?;
    validate(&f)?;
    Ok(f)
}

/// Reject a config that would behave surprisingly rather than half-applying it.
fn validate(f: &FileConfig) -> anyhow::Result<()> {
    if f.agent.sampling_interval_s == 0 {
        anyhow::bail!("agent.sampling_interval_s must be ≥ 1");
    }
    let mut ids = std::collections::HashSet::new();
    for a in &f.actions {
        if a.id.trim().is_empty() {
            anyhow::bail!("an action has an empty id");
        }
        if !ids.insert(&a.id) {
            anyhow::bail!("duplicate action id `{}`", a.id);
        }
        if a.command.trim().is_empty() {
            anyhow::bail!("action `{}` has an empty command", a.id);
        }
    }
    let mut rule_ids = std::collections::HashSet::new();
    for r in &f.rules {
        if !matches!(r.op.as_str(), "above" | "below") {
            anyhow::bail!("rule `{}` has op `{}` (expected above|below)", r.id, r.op);
        }
        if !matches!(r.severity.as_str(), "info" | "warning" | "critical") {
            anyhow::bail!("rule `{}` has severity `{}`", r.id, r.severity);
        }
        if !rule_ids.insert(&r.id) {
            anyhow::bail!("duplicate rule id `{}`", r.id);
        }
    }
    Ok(())
}

fn config_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("AGENT_CONFIG") {
        return Some(PathBuf::from(p));
    }
    let etc = PathBuf::from("/etc/raspberry-agent/agent.toml");
    if etc.exists() {
        return Some(etc);
    }
    Some(config_dir()?.join("raspberry-agent").join("agent.toml"))
}

fn config_dir() -> Option<PathBuf> {
    if let Ok(x) = std::env::var("XDG_CONFIG_HOME") {
        if !x.is_empty() {
            return Some(PathBuf::from(x));
        }
    }
    std::env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".config"))
}

/// `$AGENT_STATE_DIR` → `$XDG_DATA_HOME/raspberry-agent` → `~/.local/share/raspberry-agent`.
pub fn state_dir() -> PathBuf {
    if let Ok(p) = std::env::var("AGENT_STATE_DIR") {
        return PathBuf::from(p);
    }
    if let Ok(x) = std::env::var("XDG_DATA_HOME") {
        if !x.is_empty() {
            return PathBuf::from(x).join("raspberry-agent");
        }
    }
    match std::env::var("HOME") {
        Ok(h) => PathBuf::from(h).join(".local/share/raspberry-agent"),
        Err(_) => PathBuf::from("/var/lib/raspberry-agent"),
    }
}

fn write_default(path: &Path, f: &FileConfig) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut text = String::from(
        "# Raspberry App Agent configuration. See planning/05-AGENT.md §8.\n\
         # Edited by hand; the agent hot-reloads this file (invalid → last good kept).\n\n",
    );
    text.push_str(&toml::to_string_pretty(f)?);
    std::fs::write(path, text)?;
    restrict_perms(path);
    Ok(())
}

/// The token is stable across restarts so a paired phone keeps working.
fn persisted_token(state_dir: &Path) -> String {
    let path = state_dir.join("token");
    if let Ok(t) = std::fs::read_to_string(&path) {
        let t = t.trim().to_string();
        if !t.is_empty() {
            return t;
        }
    }
    let t = random_token();
    if std::fs::write(&path, &t).is_ok() {
        restrict_perms(&path);
    }
    t
}

fn restrict_perms(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "raspberry-pi".into())
}

fn random_token() -> String {
    const CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::thread_rng();
    (0..24)
        .map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char)
        .collect()
}

/// The shipped starter config: a couple of safe actions, the reboot/shutdown
/// pair marked destructive, and two obvious rules.
fn default_file() -> FileConfig {
    FileConfig {
        agent: AgentSection::default(),
        storage: StorageConfig::default(),
        actions: vec![
            ActionConfig {
                id: "restart-agent".into(),
                category: "Services".into(),
                name: "Restart the Agent".into(),
                command: "systemctl --user restart raspberry-agent".into(),
                expected_duration_s: 3,
                destructive: false,
                drops_tunnel: true,
                privileged: false,
                confirm_text: Some("The connection drops while the Agent restarts.".into()),
            },
            ActionConfig {
                id: "clear-apt-cache".into(),
                category: "Maintenance".into(),
                name: "Clear the apt cache".into(),
                command: "apt-get clean".into(),
                expected_duration_s: 4,
                destructive: false,
                drops_tunnel: false,
                privileged: true,
                confirm_text: None,
            },
            ActionConfig {
                id: "apt-upgrade".into(),
                category: "Maintenance".into(),
                name: "Install package updates".into(),
                command: "apt-get -y upgrade".into(),
                expected_duration_s: 180,
                destructive: false,
                drops_tunnel: false,
                privileged: true,
                confirm_text: Some("Upgrades every out-of-date package. Can take minutes.".into()),
            },
            ActionConfig {
                id: "reboot".into(),
                category: "Power".into(),
                name: "Reboot the Pi".into(),
                command: "systemctl reboot".into(),
                expected_duration_s: 45,
                destructive: true,
                drops_tunnel: true,
                privileged: true,
                confirm_text: Some(
                    "Everything running on the Pi stops. Open shells are lost.".into(),
                ),
            },
            ActionConfig {
                id: "shutdown".into(),
                category: "Power".into(),
                name: "Shut the Pi down".into(),
                command: "systemctl poweroff".into(),
                expected_duration_s: 20,
                destructive: true,
                drops_tunnel: true,
                privileged: true,
                confirm_text: Some(
                    "The Pi powers off. You will need physical access to turn it back on.".into(),
                ),
            },
        ],
        rules: vec![
            RuleConfig {
                id: "temp-warning".into(),
                series_key: "cpu.temp_c".into(),
                op: "above".into(),
                threshold: 75.0,
                dwell_s: 120.0,
                severity: "warning".into(),
                enabled: true,
                notify: true,
            },
            RuleConfig {
                id: "disk-critical".into(),
                series_key: "disk.used_pct".into(),
                op: "above".into(),
                threshold: 90.0,
                dwell_s: 300.0,
                severity: "critical".into(),
                enabled: true,
                notify: true,
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip_through_toml() {
        let f = default_file();
        let text = toml::to_string_pretty(&f).unwrap();
        let back: FileConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.actions.len(), f.actions.len());
        assert_eq!(back.rules.len(), f.rules.len());
        assert_eq!(back.agent.sampling_interval_s, f.agent.sampling_interval_s);
        validate(&back).unwrap();
    }

    #[test]
    fn a_partial_file_keeps_the_defaults_for_everything_else() {
        let f: FileConfig = toml::from_str("[agent]\nname = \"pi5-attic\"\n").unwrap();
        assert_eq!(f.agent.name, "pi5-attic");
        assert_eq!(f.agent.bind_addr, "0.0.0.0:8443");
        assert_eq!(f.storage.raw_retention_days, 90);
    }

    #[test]
    fn duplicate_action_ids_are_rejected() {
        let text = r#"
            [[actions]]
            id = "a"
            category = "c"
            name = "n"
            command = "true"
            [[actions]]
            id = "a"
            category = "c"
            name = "n2"
            command = "true"
        "#;
        let f: FileConfig = toml::from_str(text).unwrap();
        assert!(validate(&f).is_err());
    }

    #[test]
    fn a_bad_rule_op_is_rejected() {
        let text = r#"
            [[rules]]
            id = "r"
            series_key = "cpu.temp_c"
            op = "sideways"
            threshold = 1.0
        "#;
        let f: FileConfig = toml::from_str(text).unwrap();
        assert!(validate(&f).is_err());
    }
}
