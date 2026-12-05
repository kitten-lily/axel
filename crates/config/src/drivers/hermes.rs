//! Hermes discovers skills at the nearest Git root, including linked worktrees.
//! It loads those skills only after the owner trusts that root in Hermes.

use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{SkillDriver, cleanup_nested, install_nested, remove_symlink};
use crate::{Error, Skill, config::expand_tilde};

pub struct HermesDriver;

impl SkillDriver for HermesDriver {
    fn install(&self, project: &Path, skills: &[Skill]) -> Result<(), Error> {
        if let Some(root) = project_root(project) {
            install_nested(&root.join(".hermes/skills"), skills)?;
        }
        Ok(())
    }

    fn cleanup(&self, project: &Path) -> Result<(), Error> {
        if let Some(root) = project_root(project) {
            cleanup_nested(&root.join(".hermes/skills"))?;
        }
        remove_symlink(&project.join(self.context_filename()))?;
        Ok(())
    }

    fn name(&self) -> &'static str {
        "hermes"
    }

    fn skills_dir(&self, project: &Path) -> PathBuf {
        project_root(project)
            .as_deref()
            .unwrap_or(project)
            .join(".hermes/skills")
    }

    fn context_filename(&self) -> &'static str {
        "AGENTS.md"
    }
}

/// Match Hermes's nearest-.git walk, including its 64-directory limit and
/// exclusion of a home-directory checkout.
pub fn project_root(dir: &Path) -> Option<PathBuf> {
    let dir = dir.canonicalize().ok()?;
    let root = dir
        .ancestors()
        .take(64)
        .find(|dir| dir.join(".git").exists())?;
    let home = dirs::home_dir().and_then(|path| path.canonicalize().ok());
    (home.as_deref() != Some(root)).then(|| root.to_path_buf())
}

/// Read the active Hermes home from the environment, defaulting to ~/.hermes.
/// The result is only used for a notice. Hermes enforces trust at discovery.
pub fn project_is_trusted(root: &Path, work_dir: &Path) -> bool {
    let home = std::env::var("HERMES_HOME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|value| expand_tilde(Path::new(value.trim())))
        .or_else(|| dirs::home_dir().map(|home| home.join(".hermes")));
    home.is_some_and(|home| config_trusts(&work_dir.join(home).join("config.yaml"), root, work_dir))
}

fn config_trusts(config: &Path, root: &Path, work_dir: &Path) -> bool {
    let Ok(config) = fs::read_to_string(config) else {
        return false;
    };
    let Ok(config) = serde_norway::from_str::<serde_norway::Value>(&config) else {
        return false;
    };
    let entries = &config["skills"]["trusted_project_dirs"];
    let resolves_to_root = |entry: &serde_norway::Value| {
        entry.as_str().is_some_and(|path| {
            let path = path.trim();
            !path.is_empty()
                && work_dir
                    .join(expand_tilde(Path::new(path)))
                    .canonicalize()
                    .is_ok_and(|path| path == root)
        })
    };
    match entries.as_sequence() {
        Some(entries) => entries.iter().any(resolves_to_root),
        None => resolves_to_root(entries),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_config_matches_the_exact_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("checkout");
        let nested = root.join("subdir");
        let worktree = temp.path().join("worktree");
        let config = temp.path().join("config.yaml");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir(&nested).unwrap();
        fs::create_dir(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            "gitdir: ../checkout/.git/worktrees/worktree\n",
        )
        .unwrap();

        assert_eq!(project_root(&nested), Some(root.canonicalize().unwrap()));
        assert_eq!(
            project_root(&worktree),
            Some(worktree.canonicalize().unwrap())
        );
        assert!(!config_trusts(&config, &root, &nested));

        fs::write(&config, "skills:\n  trusted_project_dirs: ['..']\n").unwrap();
        assert!(config_trusts(&config, &root, &nested));
        assert!(!config_trusts(&config, &worktree, &nested));

        fs::write(
            &config,
            format!(
                "skills:\n  trusted_project_dirs: '{}'\n",
                worktree.display()
            ),
        )
        .unwrap();
        assert!(config_trusts(&config, &worktree, &nested));

        fs::write(&config, "skills: [").unwrap();
        assert!(!config_trusts(&config, &worktree, &nested));
    }
}
