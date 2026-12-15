//! Per-profile configuration for dc v2. Lives in its own `dc-v2` tree so the
//! installed dc is untouched.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const DEFAULT_PORT: u16 = 8791;
pub const DEFAULT_PROFILE: &str = "default";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Approval {
    #[default]
    Destructive,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alias {
    pub kind: String,
    pub name: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guild: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub approval: Approval,
    #[serde(default)]
    pub aliases: Vec<Alias>,
    /// Name of an env var holding the token; the literal token is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
}

fn default_profile() -> String {
    DEFAULT_PROFILE.to_string()
}
fn default_port() -> u16 {
    DEFAULT_PORT
}

impl Default for Config {
    fn default() -> Self {
        Config {
            profile: default_profile(),
            port: DEFAULT_PORT,
            approval: Approval::Destructive,
            aliases: Vec::new(),
            token_env: None,
        }
    }
}

pub fn config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DC_V2_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if cfg!(windows) {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("dc-v2");
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("dc-v2");
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config").join("dc-v2")
}

pub fn profile_dir(profile: &str) -> PathBuf {
    config_dir().join("profiles").join(profile)
}

pub fn config_path(profile: &str) -> PathBuf {
    profile_dir(profile).join("config.toml")
}

impl Config {
    pub fn load(profile: &str) -> Config {
        let path = config_path(profile);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => {
                return Config { profile: profile.to_string(), ..Default::default() };
            }
        };
        match parse_str(&text) {
            Ok(mut c) => {
                c.profile = profile.to_string();
                c
            }
            Err(_) => Config { profile: profile.to_string(), ..Default::default() },
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let dir = profile_dir(&self.profile);
        std::fs::create_dir_all(&dir).map_err(|e| format!("config dir: {e}"))?;
        let text = toml::to_string_pretty(self).map_err(|e| format!("config encode: {e}"))?;
        std::fs::write(config_path(&self.profile), text).map_err(|e| format!("config write: {e}"))
    }

    pub fn alias(&self, kind: &str, name: &str, guild: Option<&str>) -> Option<&Alias> {
        self.aliases.iter().find(|a| {
            a.kind == kind
                && a.name.eq_ignore_ascii_case(name)
                && a.guild.as_deref() == guild
        })
    }

    pub fn set_alias(&mut self, alias: Alias) {
        self.aliases.retain(|a| {
            !(a.kind == alias.kind
                && a.name.eq_ignore_ascii_case(&alias.name)
                && a.guild == alias.guild)
        });
        self.aliases.push(alias);
    }

    pub fn remove_alias(&mut self, kind: &str, name: &str, guild: Option<&str>) -> bool {
        let before = self.aliases.len();
        self.aliases.retain(|a| {
            !(a.kind == kind && a.name.eq_ignore_ascii_case(name) && a.guild.as_deref() == guild)
        });
        self.aliases.len() != before
    }
}

/// Parse config text, refusing a literal `token` key so secrets stay out of files.
pub fn parse_str(text: &str) -> Result<Config, String> {
    let v: toml::Value = toml::from_str(text).map_err(|e| format!("config parse: {e}"))?;
    if let Some(t) = v.as_table() {
        if t.contains_key("token") {
            return Err("config must not contain a literal `token`; use token_env or `dc setup`".into());
        }
    }
    let cfg: Config = v.try_into().map_err(|e| format!("config shape: {e}"))?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_aliases_and_approval() {
        let mut c = Config { approval: Approval::Off, ..Default::default() };
        c.set_alias(Alias { kind: "channel".into(), name: "general".into(), id: "123".into(), guild: None });
        let text = toml::to_string_pretty(&c).unwrap();
        let back = parse_str(&text).unwrap();
        assert_eq!(back.approval, Approval::Off);
        assert_eq!(back.alias("channel", "GENERAL", None).unwrap().id, "123");
    }

    #[test]
    fn refuses_literal_token() {
        let err = parse_str("token = \"abc\"\n").unwrap_err();
        assert!(err.contains("literal `token`"));
    }

    #[test]
    fn alias_remove_and_replace() {
        let mut c = Config::default();
        c.set_alias(Alias { kind: "user".into(), name: "bob".into(), id: "1".into(), guild: None });
        c.set_alias(Alias { kind: "user".into(), name: "bob".into(), id: "2".into(), guild: None });
        assert_eq!(c.aliases.len(), 1);
        assert_eq!(c.aliases[0].id, "2");
        assert!(c.remove_alias("user", "bob", None));
        assert!(!c.remove_alias("user", "bob", None));
    }
}
