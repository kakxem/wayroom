use anyhow::{bail, Context, Result};
use clap::Subcommand;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

const SKILL: &str = include_str!("../skills/wayroom/SKILL.md");

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
    /// Parent skills directory (default: ~/.agents/skills).
    #[arg(long, global = true, value_name = "DIRECTORY")]
    dir: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Action {
    /// Print the bundled Markdown without installing it.
    Show,
    /// Install or refresh the skill bundled with this binary.
    Install,
    /// Compare the installed skill with this binary's copy.
    Status,
    /// Remove only an unmodified skill installed by Wayroom.
    Uninstall,
}

impl Args {
    pub fn run(self) -> Result<()> {
        if matches!(self.action, Action::Show) {
            std::io::stdout().lock().write_all(SKILL.as_bytes())?;
            return Ok(());
        }
        let dir = match self.dir {
            Some(root) => root.join("wayroom"),
            None => default_dir()?,
        };
        manage(self.action, &dir, SKILL.as_bytes())
            .with_context(|| format!("skill directory {}", dir.display()))
    }
}

fn default_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .context("HOME is unset, specify --dir")?;
    Ok(PathBuf::from(home).join(".agents/skills/wayroom"))
}

#[derive(Debug, PartialEq)]
enum State {
    Missing,
    External,
    Modified,
    Current,
    Outdated,
}

fn inspect(dir: &Path, bundled: &[u8]) -> Result<State> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(State::External),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(State::Missing),
        Err(e) => return Err(e.into()),
    }
    let file = dir.join("SKILL.md");
    let original = dir.join(".wayroom-installed");
    if file.is_symlink() || original.is_symlink() || !file.is_file() || !original.is_file() {
        return Ok(State::External);
    }
    let installed = fs::read(file)?;
    Ok(if installed != fs::read(original)? {
        State::Modified
    } else if installed == bundled {
        State::Current
    } else {
        State::Outdated
    })
}

impl State {
    fn label(&self) -> &'static str {
        match self {
            Self::Missing => "Not installed (optional)",
            Self::External => "Externally managed",
            Self::Modified => "Locally modified",
            Self::Current => "Up to date",
            Self::Outdated => "Update available",
        }
    }
}

pub(super) fn doctor_check() -> super::DoctorCheck {
    let result = default_dir().and_then(|dir| inspect(&dir, SKILL.as_bytes()));
    let (status, detail, hint) = match result {
        Ok(state) => {
            let (status, hint) = match state {
                State::Outdated => (
                    "warn",
                    Some("Run wayroom skill install to refresh the skill."),
                ),
                State::Missing => ("ok", Some("Optional: wayroom skill install")),
                _ => ("ok", None),
            };
            (status, state.label().to_owned(), hint)
        }
        Err(e) => ("warn", e.to_string(), None),
    };
    super::DoctorCheck {
        name: "agent_skill",
        status,
        detail,
        hint,
    }
}

fn write_file(path: &Path, contents: &[u8], replace: bool) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(contents)?;
    if replace {
        tmp.persist(path)?;
    } else {
        tmp.persist_noclobber(path)?;
    }
    Ok(())
}

fn manage(action: Action, dir: &Path, bundled: &[u8]) -> Result<()> {
    let file = dir.join("SKILL.md");
    // Save the last installed bytes so updates can distinguish old versions from local edits.
    let original = dir.join(".wayroom-installed");
    let location = file.display();
    let state = inspect(dir, bundled)?;
    match (action, state) {
        (Action::Status, state) => {
            println!("{}: {location}", state.label());
            if state == State::Outdated {
                println!("Run wayroom skill install with the same directory to refresh it.");
            }
        }
        (_, State::External) => {
            bail!("existing directory or link is not managed by Wayroom, leaving it untouched")
        }
        (_, State::Modified) => {
            bail!("refusing to overwrite or remove local changes in {location}")
        }
        (Action::Install, State::Missing) => {
            fs::create_dir_all(dir.parent().unwrap())?;
            fs::create_dir(dir)?;
            write_file(&original, bundled, false)?;
            write_file(&file, bundled, false)?;
            println!("Installed {location}");
        }
        (Action::Uninstall, State::Missing) => println!("Not installed: {location}"),
        (Action::Uninstall, _) => {
            fs::remove_file(&file)?;
            fs::remove_file(&original)?;
            if let Err(e) = fs::remove_dir(dir) {
                if e.kind() != ErrorKind::DirectoryNotEmpty {
                    return Err(e.into());
                }
            }
            println!("Uninstalled {location}");
        }
        (Action::Install, State::Current) => println!("Up to date: {location}"),
        (Action::Install, State::Outdated) => {
            write_file(&file, bundled, true)?;
            write_file(&original, bundled, true)?;
            println!("Updated {location}");
        }
        (Action::Show, _) => unreachable!(),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn refresh_preserves_edits_and_unrelated_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("skills/wayroom");
        let file = dir.join("SKILL.md");
        manage(Action::Install, &dir, b"old")?;
        assert_eq!(inspect(&dir, b"new")?, State::Outdated);
        manage(Action::Install, &dir, b"new")?;
        assert_eq!(inspect(&dir, b"new")?, State::Current);
        assert_eq!(fs::read(&file)?, b"new");
        fs::write(&file, b"custom")?;
        assert!(manage(Action::Install, &dir, b"next").is_err());
        assert!(manage(Action::Uninstall, &dir, b"new").is_err());
        assert_eq!(fs::read(&file)?, b"custom");
        fs::write(&file, b"new")?;
        fs::write(dir.join("notes"), b"keep")?;
        manage(Action::Uninstall, &dir, b"new")?;
        assert!(!file.exists());
        assert_eq!(fs::read(dir.join("notes"))?, b"keep");
        Ok(())
    }

    #[test]
    fn respects_external_directories_and_symlinks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().join("wayroom");
        let linked = tmp.path().join("linked");
        fs::create_dir(&dir)?;
        let managed = tmp.path().join("managed");
        manage(Action::Install, &managed, b"old")?;
        symlink(&managed, &linked)?;
        for path in [&dir, &linked] {
            assert!(manage(Action::Install, path, b"new").is_err());
            assert!(manage(Action::Uninstall, path, b"new").is_err());
        }
        assert!(linked.is_symlink());
        assert_eq!(fs::read(managed.join("SKILL.md"))?, b"old");
        assert!(!dir.join("SKILL.md").exists());
        Ok(())
    }
}
