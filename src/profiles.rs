//! Local terminal profiles, stored independently of the reference webview.
use crate::session_store::SessionStore;
use anyhow::{anyhow, bail, Context, Result};
use ring::rand::SecureRandom;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub(crate) const KEY: &str = "native_terminal_profiles_v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub program: String,
    pub args: String,
    #[serde(rename = "defaultWorkingDirectory")]
    pub cwd: String,
    pub platform: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Profiles {
    pub profiles: Vec<Profile>,
    #[serde(rename = "defaultProfileId")]
    pub default_id: String,
}

pub fn platform() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

impl Profiles {
    pub fn seeds() -> Self {
        let platform = platform();
        let candidates: Vec<(&str, &str, String)> = if cfg!(windows) {
            vec![
                ("windows:powershell", "PowerShell", "powershell.exe".into()),
                ("windows:cmd", "Command Prompt", "cmd.exe".into()),
                ("windows:wsl", "WSL", "wsl.exe".into()),
            ]
        } else {
            let mut candidates: Vec<(&str, &str, String)> = [
                ("unix:bash", "Bash", "/bin/bash"),
                ("unix:zsh", "Zsh", "/bin/zsh"),
                ("unix:fish", "Fish", "/usr/bin/fish"),
            ]
            .into_iter()
            .filter(|(_, _, path)| std::path::Path::new(path).exists())
            .map(|(id, name, path)| (id, name, path.into()))
            .collect();
            if candidates.is_empty() {
                candidates.push(("unix:bash", "Bash", "/bin/bash".into()));
            }
            candidates
        };
        let profiles: Vec<_> = candidates
            .into_iter()
            .map(|(id, name, program)| Profile {
                id: id.into(),
                name: name.into(),
                program,
                args: String::new(),
                cwd: String::new(),
                platform: platform.into(),
            })
            .collect();
        let default_id = profiles[0].id.clone();
        Self {
            profiles,
            default_id,
        }
    }
    pub fn load(store: &SessionStore) -> Result<Self> {
        let Some(raw) = store.get_setting(KEY).map_err(|e| anyhow!(e))? else {
            return Ok(Self::seeds());
        };
        let parsed: Self = serde_json::from_str(&raw).context("invalid saved terminal profiles")?;
        parsed.validate()?;
        Ok(parsed)
    }
    pub fn save(&self, store: &SessionStore) -> Result<()> {
        self.validate()?;
        store
            .set_setting(KEY, &serde_json::to_string(self)?)
            .map_err(|e| anyhow!(e))
    }
    pub fn default_profile(&self) -> &Profile {
        self.profiles
            .iter()
            .find(|profile| profile.id == self.default_id)
            .expect("validated profiles have a default")
    }
    pub fn validate(&self) -> Result<()> {
        let mut seen = HashSet::new();
        if self.profiles.is_empty() {
            bail!("At least one profile is required");
        }
        for profile in &self.profiles {
            if profile.id.is_empty()
                || profile.name.trim().is_empty()
                || profile.program.trim().is_empty()
                || profile.platform != platform()
                || !seen.insert(&profile.id)
            {
                bail!("Invalid or duplicate terminal profile");
            }
        }
        if !seen.contains(&self.default_id) {
            bail!("Default terminal profile is missing");
        }
        Ok(())
    }
}

pub fn new_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow!("Could not generate profile ID"))?;
    Ok(format!(
        "{}:profile:{}",
        platform(),
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ))
}

/// Matches the reference profile argument parser, including empty quoted args.
pub fn parse_arguments(input: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    let mut quote = None;
    let mut content = false;
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if matches!(chars.peek(), Some('"' | '\'')) => {
                current.push(chars.next().unwrap());
                content = true;
            }
            '"' | '\'' if quote == Some(ch) => quote = None,
            '"' | '\'' if quote.is_none() => {
                quote = Some(ch);
                content = true;
            }
            ch if ch.is_whitespace() && quote.is_none() => {
                if content {
                    args.push(std::mem::take(&mut current));
                    content = false;
                }
            }
            ch => {
                current.push(ch);
                content = true;
            }
        }
    }
    if quote.is_some() {
        bail!("Command-Line Arguments contains an unterminated quote");
    }
    if content {
        args.push(current);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arguments_match_reference_rules() {
        assert_eq!(
            parse_arguments(r#"a 'two words' "" "escaped\"quote" C:\work"#).unwrap(),
            ["a", "two words", "", "escaped\"quote", "C:\\work"]
        );
        assert!(parse_arguments("'unterminated").is_err());
    }
    #[test]
    fn profiles_persist_and_corruption_is_not_overwritten() {
        let store = SessionStore::in_memory().unwrap();
        let mut profiles = Profiles::load(&store).unwrap();
        let mut custom = profiles.default_profile().clone();
        custom.id = new_id().unwrap();
        custom.name = "Custom".into();
        custom.args = "--flag 'two words'".into();
        custom.cwd = "/tmp".into();
        profiles.default_id = custom.id.clone();
        profiles.profiles.push(custom);
        profiles.save(&store).unwrap();
        assert_eq!(Profiles::load(&store).unwrap(), profiles);
        store.set_setting(KEY, "corrupt").unwrap();
        assert!(Profiles::load(&store).is_err());
        assert_eq!(store.get_setting(KEY).unwrap().as_deref(), Some("corrupt"));
    }
}
