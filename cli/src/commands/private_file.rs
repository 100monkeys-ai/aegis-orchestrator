// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A file that holds a secret, written for its owner alone.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};

/// Write `text` to `path`, readable and writable by its owner alone. A file
/// that is already there is written over and gets the same rights.
pub(crate) fn write_private(path: &Path, text: &str) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // A file that was already there keeps its mode unless it is set.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Failed to restrict {}", path.display()))?;
    }
    file.write_all(text.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// What to tell the owner of the stack in `dir` when other users of the
/// machine can reach its `.env`. Reads the file's rights and nothing else.
pub(crate) fn env_file_warning(dir: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(".env");
        let mode = std::fs::metadata(&path).ok()?.permissions().mode() & 0o777;
        if mode & 0o077 == 0 {
            return None;
        }
        Some(format!(
            "{path} holds this stack's keys, and other users of this machine can reach it \
             (mode {mode:o}). Run: chmod 600 '{path}'",
            path = path.display()
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn an_env_file_others_can_reach_is_named_with_its_command() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join(".env");
        std::fs::write(&env, "OPENAI_API_KEY=sk-not-for-a-screen\n").unwrap();
        for mode in [0o644, 0o640, 0o604, 0o660] {
            std::fs::set_permissions(&env, std::fs::Permissions::from_mode(mode)).unwrap();
            let said = env_file_warning(dir.path()).expect("a warning");
            assert!(
                said.contains(&format!("chmod 600 '{}'", env.display())),
                "{said}"
            );
            assert!(!said.contains("sk-not-for-a-screen"), "{said}");
            let after = std::fs::metadata(&env).unwrap().permissions().mode();
            assert_eq!(after & 0o777, mode, "the check changes nothing");
        }
    }

    #[test]
    fn an_env_file_of_its_owner_alone_or_none_at_all_is_not_named() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(env_file_warning(dir.path()), None);
        write_private(&dir.path().join(".env"), "A=b\n").unwrap();
        assert_eq!(env_file_warning(dir.path()), None);
    }
}
