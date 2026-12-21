use crate::style;
use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use std::fs;
use std::path::{Path, PathBuf};

pub const SKILL: &str = include_str!("../../../docs/agent-skills/neals/SKILL.md");
const SKILL_NAME: &str = "neals";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Agent {
    Claude,
    Codex,
    Cursor,
    Opencode,
    Gemini,
    Copilot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    Claude,
    Agents,
}

impl Dir {
    const ALL: [Dir; 2] = [Dir::Claude, Dir::Agents];

    fn relative(self) -> &'static str {
        match self {
            Dir::Claude => ".claude/skills",
            Dir::Agents => ".agents/skills",
        }
    }

    fn readers(self) -> &'static [Agent] {
        match self {
            Dir::Claude => &[Agent::Claude, Agent::Opencode, Agent::Cursor],
            Dir::Agents => &[
                Agent::Codex,
                Agent::Opencode,
                Agent::Gemini,
                Agent::Copilot,
                Agent::Cursor,
            ],
        }
    }

    fn home_label(self) -> &'static str {
        match self {
            Dir::Claude => "~/.claude",
            Dir::Agents => "~/.agents",
        }
    }

    fn skill_file(self, home: &Path) -> PathBuf {
        home.join(self.relative()).join(SKILL_NAME).join("SKILL.md")
    }
}

impl Agent {
    fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Codex => "Codex",
            Agent::Cursor => "Cursor",
            Agent::Opencode => "OpenCode",
            Agent::Gemini => "Gemini CLI",
            Agent::Copilot => "GitHub Copilot",
        }
    }

    fn config_dir(self, home: &Path) -> PathBuf {
        match self {
            Agent::Claude => home.join(".claude"),
            Agent::Codex => home.join(".codex"),
            Agent::Cursor => home.join(".cursor"),
            Agent::Opencode => std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"))
                .join("opencode"),
            Agent::Gemini => home.join(".gemini"),
            Agent::Copilot => home.join(".copilot"),
        }
    }
}

fn dirs_for(agents: &[Agent]) -> Vec<Dir> {
    let mut dirs = Vec::new();
    if agents.contains(&Agent::Claude) {
        dirs.push(Dir::Claude);
    }
    if agents
        .iter()
        .any(|a| !dirs.iter().any(|d| d.readers().contains(a)))
    {
        dirs.push(Dir::Agents);
    }
    dirs
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("$HOME is not set")
}

fn detected(home: &Path) -> Vec<Agent> {
    Agent::value_variants()
        .iter()
        .copied()
        .filter(|a| a.config_dir(home).is_dir())
        .collect()
}

fn is_ours(text: &str) -> bool {
    let Some(front) = text.strip_prefix("---\n") else {
        return false;
    };
    front
        .split("\n---")
        .next()
        .is_some_and(|f| f.lines().any(|l| l.trim() == format!("name: {SKILL_NAME}")))
}

enum Installed {
    Missing,
    Current,
    Outdated,
    Foreign,
}

fn installed(path: &Path) -> Installed {
    if path.is_symlink() {
        return Installed::Foreign;
    }
    match fs::read_to_string(path) {
        Err(_) if !path.exists() => Installed::Missing,
        Err(_) => Installed::Foreign,
        Ok(text) if text == SKILL => Installed::Current,
        Ok(text) if is_ours(&text) => Installed::Outdated,
        Ok(_) => Installed::Foreign,
    }
}

pub fn install(requested: &[Agent]) -> Result<()> {
    let home = home()?;
    let agents = if requested.is_empty() {
        let found = detected(&home);
        if found.is_empty() {
            bail!("no supported agent found in $HOME; name one, e.g. `neals skill install claude`");
        }
        found
    } else {
        requested.to_vec()
    };
    let mut dirs = dirs_for(&agents);
    if requested.is_empty() {
        for dir in Dir::ALL {
            let present = matches!(
                installed(&dir.skill_file(&home)),
                Installed::Current | Installed::Outdated
            );
            if present && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    for dir in &dirs {
        let path = dir.skill_file(&home);
        let action = match installed(&path) {
            Installed::Foreign => {
                bail!(
                    "{} exists and is not the neals skill; not touching it",
                    path.display()
                )
            }
            Installed::Current => "up to date",
            Installed::Outdated => "updated",
            Installed::Missing => "installed",
        };
        if action != "up to date" {
            let parent = path.parent().expect("skill file has a parent");
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
            fs::write(&path, SKILL)
                .with_context(|| format!("failed to write {}", path.display()))?;
        }
        let mut readers: Vec<&str> = dir
            .readers()
            .iter()
            .filter(|a| agents.contains(a))
            .map(|a| a.label())
            .collect();
        if readers.is_empty() {
            readers = dir.readers().iter().map(|a| a.label()).collect();
        }
        style::print_ok(&format!(
            "{action}: {} (read by {})",
            path.display(),
            readers.join(", ")
        ));
    }
    if dirs.len() > 1 {
        style::eprint_dim("Cursor and OpenCode read both directories and may list the skill twice");
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let home = home()?;
    let mut removed = 0;
    for dir in Dir::ALL {
        let path = dir.skill_file(&home);
        match installed(&path) {
            Installed::Missing => continue,
            Installed::Foreign => {
                style::print_warn(&format!(
                    "{} is not the neals skill; left in place",
                    path.display()
                ));
                continue;
            }
            Installed::Current | Installed::Outdated => {}
        }
        fs::remove_file(&path).with_context(|| format!("failed to remove {}", path.display()))?;
        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir(parent);
        }
        style::print_ok(&format!("removed {}", path.display()));
        removed += 1;
    }
    if removed == 0 {
        style::print_dim("neals skill is not installed");
    }
    Ok(())
}

pub fn doctor_status() -> (bool, String) {
    let Ok(home) = home() else {
        return (true, "$HOME is not set".into());
    };
    let mut current = Vec::new();
    let mut outdated = Vec::new();
    for dir in Dir::ALL {
        let path = dir.skill_file(&home);
        match installed(&path) {
            Installed::Current => current.push(dir.home_label()),
            Installed::Outdated => outdated.push(dir.home_label()),
            Installed::Missing | Installed::Foreign => {}
        }
    }
    if !outdated.is_empty() {
        return (
            false,
            format!(
                "outdated ({}); run `neals skill install`",
                outdated.join(", ")
            ),
        );
    }
    if current.is_empty() {
        return (true, "not installed (`neals skill install`)".into());
    }
    (true, format!("up to date ({})", current.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_skill_is_recognised() {
        assert!(is_ours(SKILL));
        assert!(!is_ours("---\nname: other\n---\nbody"));
        assert!(!is_ours("name: neals\n"));
    }

    #[test]
    fn picks_fewest_directories() {
        use Agent::*;
        assert_eq!(dirs_for(&[Claude]), vec![Dir::Claude]);
        assert_eq!(dirs_for(&[Claude, Cursor, Opencode]), vec![Dir::Claude]);
        assert_eq!(dirs_for(&[Codex]), vec![Dir::Agents]);
        assert_eq!(dirs_for(&[Cursor]), vec![Dir::Agents]);
        assert_eq!(dirs_for(&[Gemini, Copilot, Opencode]), vec![Dir::Agents]);
        assert_eq!(dirs_for(&[Claude, Codex]), vec![Dir::Claude, Dir::Agents]);
    }

    #[test]
    fn every_agent_reads_a_chosen_directory() {
        for agent in Agent::value_variants() {
            let dirs = dirs_for(&[*agent]);
            assert!(
                dirs.iter().any(|d| d.readers().contains(agent)),
                "{agent:?}"
            );
        }
    }
}
