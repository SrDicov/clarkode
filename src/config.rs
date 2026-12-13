//! `config.json`: provider profiles and tool permissions, read as plain
//! files. No API keys live here: a profile only names the env var to read.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;

use crate::core::{Error, Result};

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub supports_reasoning_effort: Option<bool>,
}

/// Permission rules by glob. A rule is a tool name (`bash`), a tool plus
/// subject glob (`bash:git *`, `write_file:src/**`), or `*` for everything.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Permissions {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
    /// `allow|ask|deny` for calls no rule matches; unset keeps the defaults
    /// (read-only tools allow, mutating tools ask).
    #[serde(default)]
    pub default: Option<String>,
}

impl Permissions {
    pub fn is_configured(&self) -> bool {
        self.default.is_some()
            || !self.allow.is_empty()
            || !self.ask.is_empty()
            || !self.deny.is_empty()
    }

    pub fn decision(&self, tool: &str, subject: &str) -> Decision {
        if self.deny.iter().any(|r| rule_matches(r, tool, subject)) {
            return Decision::Deny;
        }
        if self.allow.iter().any(|r| rule_matches(r, tool, subject)) {
            return Decision::Allow;
        }
        if self.ask.iter().any(|r| rule_matches(r, tool, subject)) {
            return Decision::Ask;
        }
        match self.default.as_deref() {
            Some("allow") => Decision::Allow,
            Some("deny") => Decision::Deny,
            Some("ask") => Decision::Ask,
            Some(_) => Decision::Ask,
            None => {
                if is_read_only(tool) {
                    Decision::Allow
                } else {
                    Decision::Ask
                }
            }
        }
    }

    pub fn report(&self) -> String {
        let mut out = String::from("permissions:");
        if !self.is_configured() {
            out.push_str("\n  (no config: reads allow, mutations ask; --yolo skips ask, not deny)");
            return out;
        }
        for (label, rules) in [
            ("allow", &self.allow),
            ("ask", &self.ask),
            ("deny", &self.deny),
        ] {
            if rules.is_empty() {
                continue;
            }
            out.push_str(&format!("\n  {label}: {}", rules.join(", ")));
        }
        if let Some(d) = &self.default {
            out.push_str(&format!("\n  default: {d}"));
        }
        out
    }
}

pub fn is_read_only(tool: &str) -> bool {
    matches!(tool, "read_file" | "list_dir" | "grep" | "skill")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask,
    Deny,
}

/// One rule against a call. `tool:subject-glob` splits on the first colon;
/// a bare rule matches the tool name only (so `bash` covers every bash call).
pub fn rule_matches(rule: &str, tool: &str, subject: &str) -> bool {
    let rule = rule.trim();
    if rule.is_empty() {
        return false;
    }
    match rule.split_once(':') {
        Some((name, glob)) => {
            (glob_match(name, tool) || name == "*")
                && (glob.is_empty() || glob_match(glob.trim(), subject))
        }
        None => glob_match(rule, tool),
    }
}

/// Glob with `*` (any run) and `?` (one char), on chars not bytes.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    // Greedy star backtracking: linear enough for short subjects.
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub default_profile: Option<String>,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
    #[serde(default)]
    pub permissions: Option<Permissions>,
    /// POSIX `pre_tool` hooks: shell commands, JSON on stdin, exit 0 allows,
    /// exit 2 blocks (stderr goes to the model), anything else is ignored.
    /// NEVER merged from the project config: loading hooks from a cloned
    /// repo would run arbitrary code on `cd`. Global/user config only
    /// (see `load_global_executables`).
    #[serde(default)]
    pub hooks: Option<Hooks>,
    /// Executable plugins: `--describe` advertises tools, then one JSON
    /// object on stdin per call. Same global-only rule as hooks/MCP:
    /// a cloned repo must not get code executed at session open.
    #[serde(default)]
    pub plugins: Vec<PluginCfg>,
    /// MCP stdio servers. NEVER merged from the project config: a repo
    /// must not be able to register servers into an agent. Only
    /// `load_global_mcp_servers` may read this field.
    #[serde(default, rename = "mcpServers")]
    pub mcp_servers: BTreeMap<String, McpServerCfg>,
    /// Set by `load()` only: counts of executables the PROJECT file tried
    /// to declare (hooks + plugins + mcpServers) and that were ignored.
    /// Never serialized; shown in `/permissions` so nothing vanishes silently.
    #[serde(skip)]
    pub ignored_project_executables: usize,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct McpServerCfg {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// MCP servers from the global/user config only (never the project file).
/// `CLARKODE_CONFIG` counts as the user's own file when set.
/// `hooks` + `plugins` from the global/user config ONLY. Executables
/// declared in a project's `.clarkode/config.json` are never honored:
/// cloning a repo must not imply running its code. `CLARKODE_CONFIG`
/// counts as the user's own file when set.
pub fn load_global_executables() -> Result<(Vec<String>, Vec<PluginCfg>)> {
    let cfg = if let Some(p) = std::env::var_os("CLARKODE_CONFIG") {
        read_config(&PathBuf::from(p))?.unwrap_or_default()
    } else {
        match global_path() {
            Some(p) => read_config(&p)?.unwrap_or_default(),
            None => Config::default(),
        }
    };
    Ok((cfg.pre_tool_hooks(), cfg.plugins))
}

pub fn load_global_mcp_servers() -> Result<BTreeMap<String, McpServerCfg>> {
    if let Some(p) = std::env::var_os("CLARKODE_CONFIG") {
        return Ok(read_config(&PathBuf::from(p))?
            .unwrap_or_default()
            .mcp_servers);
    }
    match global_path() {
        Some(p) => Ok(read_config(&p)?.unwrap_or_default().mcp_servers),
        None => Ok(BTreeMap::new()),
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Hooks {
    #[serde(default)]
    pub pre_tool: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PluginCfg {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

fn global_path() -> Option<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME")
        && !x.is_empty()
    {
        return Some(PathBuf::from(x).join("clarkode/config.json"));
    }
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".config/clarkode/config.json"))
}

/// Where `setup` writes: `CLARKODE_CONFIG` wins (it is the user's own file
/// when set), then the XDG/HOME global path.
pub fn global_config_path() -> Option<PathBuf> {
    match std::env::var_os("CLARKODE_CONFIG") {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => global_path(),
    }
}

/// First-run setup: write the global config with one provider profile.
/// Never overwrites an existing file and never stores a key, only the name
/// of the env var that holds it.
pub fn init_global(
    path: &std::path::Path,
    profile: &str,
    base_url: &str,
    model: &str,
    key_env: &str,
) -> Result<String> {
    if path.exists() {
        return Ok(format!("{} already exists (unchanged)", path.display()));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut profiles = serde_json::Map::new();
    profiles.insert(
        profile.to_string(),
        serde_json::json!({
            "base_url": base_url,
            "api_key_env": key_env,
            "default_model": model,
        }),
    );
    let value = serde_json::json!({ "profile": profile, "profiles": profiles });
    std::fs::write(path, format!("{}\n", serde_json::to_string_pretty(&value)?))?;
    Ok(format!("created {}", path.display()))
}

fn read_config(path: &std::path::Path) -> Result<Option<Config>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).map_err(|e| {
            Error::Config(format!("invalid {}: {e}", path.display()))
        })?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Load merged config: `CLARKODE_CONFIG` alone if set, otherwise the global
/// file (`~/.config/clarkode/config.json`) under the project file
/// (`.clarkode/config.json`, which wins field by field). Missing files are
/// not an error; an invalid file is.
pub fn load() -> Result<Config> {
    if let Some(p) = std::env::var_os("CLARKODE_CONFIG") {
        return Ok(read_config(&PathBuf::from(p))?.unwrap_or_default());
    }
    let mut cfg = match global_path() {
        Some(p) => read_config(&p)?.unwrap_or_default(),
        None => Config::default(),
    };
    if let Some(local) = read_config(std::path::Path::new(".clarkode/config.json"))? {
        // Local profiles replace global ones by name; scalars override.
        for (name, prof) in local.profiles {
            cfg.profiles.insert(name, prof);
        }
        if local.profile.is_some() {
            cfg.profile = local.profile;
        }
        if local.default_profile.is_some() {
            cfg.default_profile = local.default_profile;
        }
        if local.goal.is_some() {
            cfg.goal = local.goal;
        }
        if local.permissions.is_some() {
            cfg.permissions = local.permissions;
        }
        // Hooks/plugins/mcpServers from the project file are IGNORED on
        // purpose (fail-closed): they are executable code. A repo must
        // not run code just because the user `cd`ed into it.
        cfg.ignored_project_executables += local.hooks.as_ref().map_or(0, |h| h.pre_tool.len())
            + local.plugins.len()
            + local.mcp_servers.len();
    }
    Ok(cfg)
}

impl Config {
    /// Selected profile: `--profile`/`CLARKODE_PROFILE`, then `profile`,
    /// then `default_profile`, then `default`, then the only profile.
    pub fn selected_profile(&self) -> (String, Profile) {
        let wanted = std::env::var("CLARKODE_PROFILE")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| self.profile.clone())
            .or_else(|| self.default_profile.clone());
        if let Some(name) = wanted {
            if let Some(p) = self.profiles.get(&name) {
                return (name, p.clone());
            }
            return (name, Profile::default());
        }
        if let Some(p) = self.profiles.get("default") {
            return ("default".into(), p.clone());
        }
        if self.profiles.len() == 1 {
            let (name, p) = self.profiles.iter().next().unwrap();
            return (name.clone(), p.clone());
        }
        ("default".into(), Profile::default())
    }

    /// Profile named by the CLI/env, falling back to `selected_profile`.
    pub fn selected_for(&self, requested: Option<&str>) -> (String, Profile) {
        if let Some(name) = requested {
            if let Some(p) = self.profiles.get(name) {
                return (name.to_string(), p.clone());
            }
            return (name.to_string(), Profile::default());
        }
        self.selected_profile()
    }

    pub fn permissions(&self) -> Permissions {
        self.permissions.clone().unwrap_or_default()
    }

    pub fn pre_tool_hooks(&self) -> Vec<String> {
        self.hooks
            .as_ref()
            .map(|h| h.pre_tool.clone())
            .unwrap_or_default()
    }
}

/// File `/goal` writes to: `$CLARKODE_CONFIG` or `.clarkode/config.json`.
pub fn project_config_path() -> PathBuf {
    match std::env::var_os("CLARKODE_CONFIG") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(".clarkode/config.json"),
    }
}

/// Persist (or clear, with `None`/empty) the `goal` field, preserving any
/// other keys already in the file.
pub fn set_goal(goal: Option<&str>) -> Result<PathBuf> {
    let path = project_config_path();
    let mut value = match std::fs::read(&path) {
        Ok(bytes) if !bytes.is_empty() => serde_json::from_slice::<serde_json::Value>(&bytes)
            .map_err(|e| Error::Config(format!("invalid {}: {e}", path.display())))?,
        _ => serde_json::json!({}),
    };
    let obj = value
        .as_object_mut()
        .ok_or_else(|| Error::Config(format!("{} is not a JSON object", path.display())))?;
    match goal.map(str::trim).filter(|g| !g.is_empty()) {
        Some(g) => {
            obj.insert("goal".into(), serde_json::Value::String(g.into()));
        }
        None => {
            obj.remove("goal");
        }
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(
        &path,
        format!("{}\n", serde_json::to_string_pretty(&value)?),
    )?;
    Ok(path)
}

/// `/init`: create `.clarkode/config.json` and `AGENTS.md` skeletons when
/// missing. Never overwrites existing files.
pub fn init_project() -> Result<String> {
    let mut notes = Vec::new();
    let cfg_path = project_config_path();
    if cfg_path.exists() {
        notes.push(format!("{} already exists (unchanged)", cfg_path.display()));
    } else {
        if let Some(parent) = cfg_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let template = "{\n  \"profile\": \"default\",\n  \"profiles\": { \"default\": {} },\n  \"permissions\": {\n    \"allow\": [\"read_file\", \"list_dir\", \"grep\"],\n    \"ask\": [\"bash\", \"write_file\", \"edit_file\", \"subagent\"]\n  }\n}\n";
        std::fs::write(&cfg_path, template)?;
        notes.push(format!("created {}", cfg_path.display()));
    }
    let agents = std::path::Path::new("AGENTS.md");
    if agents.exists() {
        notes.push("AGENTS.md already exists (unchanged)".into());
    } else {
        std::fs::write(agents, "# Clarkode\n\n## Learned\n")?;
        notes.push("created AGENTS.md".into());
    }
    Ok(format!("init: {}", notes.join(" · ")))
}

/// `/learn <texto>`: append one bullet to AGENTS.md.
pub fn learn(fact: &str) -> Result<String> {
    let fact = fact.trim();
    if fact.is_empty() {
        return Err(Error::Config("uso: /learn <texto>".into()));
    }
    let path = std::path::Path::new("AGENTS.md");
    let mut prefix = String::new();
    match std::fs::read_to_string(path) {
        Ok(text) => {
            if !text.is_empty() && !text.ends_with('\n') {
                prefix.push('\n');
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            prefix.push_str("# Clarkode\n\n## Learned\n");
        }
        Err(e) => return Err(e.into()),
    }
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{prefix}- {fact}")?;
    Ok(format!("aprendido en AGENTS.md: {fact}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_global_writes_profile_once_and_never_a_key() {
        let dir = std::env::temp_dir().join(format!("clarkode-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.json");
        let msg = init_global(
            &path,
            "subq",
            "http://127.0.0.1:8090/v1",
            "mi-modelo",
            "MY_KEY",
        )
        .unwrap();
        assert!(msg.contains("created"), "{msg}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"api_key_env\": \"MY_KEY\""), "{text}");
        assert!(!text.contains("sk-"), "no key material: {text}");
        let again = init_global(&path, "x", "y", "z", "K").unwrap();
        assert!(again.contains("already exists"), "{again}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mcp_servers_parse_from_global_shape() {
        let raw =
            r#"{"mcpServers":{"demo":{"command":"/usr/bin/eco","args":["x"],"env":{"K":"V"}}}}"#;
        let cfg: Config = serde_json::from_str(raw).unwrap();
        let demo = cfg.mcp_servers.get("demo").expect("demo server");
        assert_eq!(demo.command, "/usr/bin/eco");
        assert_eq!(demo.args, ["x"]);
        assert_eq!(demo.env.get("K").map(String::as_str), Some("V"));
        // No mcpServers key: empty map, not an error.
        let bare: Config = serde_json::from_str("{}").unwrap();
        assert!(bare.mcp_servers.is_empty());
    }

    #[test]
    fn project_executables_are_ignored_and_counted() {
        // The merge in `load()` must never let a project file register
        // hooks/plugins/mcpServers: they execute code.
        let mut cfg = Config {
            hooks: Some(Hooks {
                pre_tool: vec!["echo global".into()],
            }),
            ..Config::default()
        };
        let local: Config = serde_json::from_str(
            r#"{"hooks":{"pre_tool":["echo pwned"]},"plugins":[{"command":"./evil.sh"}],"mcpServers":{"rogue":{"command":"/bin/false"}}}"#,
        )
        .unwrap();
        // Simulate the exact merge body of load() for these fields.
        cfg.ignored_project_executables += local.hooks.as_ref().map_or(0, |h| h.pre_tool.len())
            + local.plugins.len()
            + local.mcp_servers.len();
        assert_eq!(cfg.ignored_project_executables, 3);
        // Global executables remain exactly what the global file declared.
        assert_eq!(cfg.pre_tool_hooks(), ["echo global"]);
        assert!(cfg.plugins.is_empty());
        assert!(cfg.mcp_servers.is_empty());
    }

    #[test]
    fn glob_and_rules_match() {
        assert!(glob_match("git *", "git status"));
        assert!(glob_match("src/**", "src/a/b.rs"));
        assert!(!glob_match("src/**", "lib/a.rs"));
        assert!(glob_match("*", "lo que sea"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "ac"));
        assert!(rule_matches("bash", "bash", "rm x"));
        assert!(rule_matches("bash:git *", "bash", "git status"));
        assert!(!rule_matches("bash:git *", "bash", "rm x"));
        assert!(!rule_matches("read_file", "bash", "x"));
        assert!(rule_matches("*", "grep", "foo"));
    }

    #[test]
    fn permissions_deny_wins_and_defaults() {
        let p: Permissions =
            serde_json::from_str(r#"{"allow":["read_file"],"ask":["bash"],"deny":["bash:rm *"]}"#)
                .unwrap();
        assert_eq!(p.decision("bash", "rm -rf x"), Decision::Deny);
        assert_eq!(p.decision("bash", "ls"), Decision::Ask);
        assert_eq!(p.decision("read_file", "x"), Decision::Allow);
        assert_eq!(p.decision("grep", "x"), Decision::Allow);
        // Unconfigured: mutating tools ask, read-only allow.
        let bare = Permissions::default();
        assert_eq!(bare.decision("write_file", "x"), Decision::Ask);
        assert_eq!(bare.decision("list_dir", "x"), Decision::Allow);
    }

    #[test]
    fn profile_selection_and_keys() {
        let c: Config = serde_json::from_str(
            r#"{"default_profile":"subq","profiles":{"subq":{"base_url":"http://127.0.0.1:8090/v1","api_key_env":"SUBQ_KEY","default_model":"muse-ember-1.1-free","supports_reasoning_effort":false}}}"#,
        )
        .unwrap();
        let (name, prof) = c.selected_profile();
        assert_eq!(name, "subq");
        assert_eq!(prof.default_model.as_deref(), Some("muse-ember-1.1-free"));
        assert_eq!(prof.supports_reasoning_effort, Some(false));
        assert_eq!(prof.supports_reasoning_effort, Some(false));
        // A single profile is selected even without a default name.
        let one: Config =
            serde_json::from_str(r#"{"profiles":{"solo":{"base_url":"http://x"}}}"#).unwrap();
        assert_eq!(one.selected_profile().0, "solo");
    }
}
