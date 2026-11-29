//! Whether a virtual environment is committed to the git repository that
//! holds it.
//!
//! Dependency introspection *executes* the venv's `bin/python`. A venv that
//! `uv` or `python -m venv` created on this machine holds an interpreter the
//! user installed. A venv checked into the repository holds whatever bytes
//! the repository's author committed, so cloning a repository and running
//! `tyc check` (or opening it in an editor) would run them. Such a venv is
//! not used for introspection.
//!
//! The check reads git's index file directly rather than running `git`:
//! running git inside an untrusted repository is itself unsafe (its config
//! can name programs to run, such as `core.fsmonitor`). Anything unexpected —
//! no repository, an index format this does not read, an oversized index —
//! answers "not known to be tracked", which keeps the previous behaviour.

use std::path::{Path, PathBuf};

/// Indexes larger than this are not read (a very large monorepo's index can
/// be hundreds of megabytes; reading one on every check is not worth it).
const MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;

/// The repository path of `venv` when the git repository containing it
/// tracks at least one file inside it, e.g. `Some(".venv")`.
pub fn tracked_in_git(venv: &Path) -> Option<String> {
    let venv = std::path::absolute(venv).ok()?;
    let (worktree, git_dir) = find_repository(&venv)?;
    let rel = venv.strip_prefix(&worktree).ok()?;
    let mut prefix = String::new();
    for part in rel.components() {
        let std::path::Component::Normal(part) = part else {
            return None;
        };
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part.to_str()?);
    }
    if prefix.is_empty() {
        return None;
    }
    let index = git_dir.join("index");
    if std::fs::metadata(&index).ok()?.len() > MAX_INDEX_BYTES {
        return None;
    }
    let bytes = std::fs::read(&index).ok()?;
    let hash_len = if sha256_repository(&git_dir) { 32 } else { 20 };
    let wanted = format!("{prefix}/");
    let mut found = false;
    index_paths(&bytes, hash_len, &mut |path| {
        if path.starts_with(wanted.as_bytes()) {
            found = true;
        }
        !found
    })?;
    found.then_some(prefix)
}

/// The nearest enclosing repository: its working-tree root and git
/// directory. A `.git` *file* (a linked worktree or a submodule) points at
/// the git directory with a `gitdir:` line.
fn find_repository(start: &Path) -> Option<(PathBuf, PathBuf)> {
    for dir in start.ancestors() {
        let dot_git = dir.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir() {
            return Some((dir.to_path_buf(), dot_git));
        }
        if meta.is_file() {
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let target = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
            let target = PathBuf::from(target);
            let git_dir = if target.is_absolute() {
                target
            } else {
                dir.join(target)
            };
            return Some((dir.to_path_buf(), git_dir));
        }
        return None;
    }
    None
}

/// Whether the repository stores SHA-256 object names (its index entries
/// are then 12 bytes longer).
fn sha256_repository(git_dir: &Path) -> bool {
    // A linked worktree's `config` lives in the common directory.
    let common = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|c| {
            let c = PathBuf::from(c.trim());
            if c.is_absolute() {
                c
            } else {
                git_dir.join(c)
            }
        })
        .unwrap_or_else(|| git_dir.to_path_buf());
    std::fs::read_to_string(common.join("config")).is_ok_and(|config| {
        config.lines().any(|line| {
            let line: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            line.eq_ignore_ascii_case("objectformat=sha256")
        })
    })
}

/// Call `each` with the path of every entry in a git index (versions 2, 3
/// and 4) until it returns `false`. `None` when the file is not an index
/// this can read.
fn index_paths(bytes: &[u8], hash_len: usize, each: &mut dyn FnMut(&[u8]) -> bool) -> Option<()> {
    let be32 = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    };
    if bytes.get(0..4)? != b"DIRC" {
        return None;
    }
    let version = be32(4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let count = be32(8)? as usize;
    let mut pos = 12;
    let mut previous: Vec<u8> = Vec::new();
    // ctime, mtime, dev, ino, mode, uid, gid, size: ten 32-bit fields.
    let fixed = 40 + hash_len;
    for _ in 0..count {
        let start = pos;
        let flags_at = start + fixed;
        let flags = u16::from_be_bytes(bytes.get(flags_at..flags_at + 2)?.try_into().ok()?);
        pos = flags_at + 2;
        if version >= 3 && flags & 0x4000 != 0 {
            pos += 2;
        }
        let path: Vec<u8> = if version == 4 {
            // A varint count of bytes to drop from the previous path, then
            // the NUL-terminated remainder.
            let mut strip: usize = 0;
            loop {
                let b = *bytes.get(pos)?;
                pos += 1;
                strip = strip.checked_shl(7)? | usize::from(b & 0x7f);
                if b & 0x80 == 0 {
                    break;
                }
                strip = strip.checked_add(1)?;
            }
            let keep = previous.len().checked_sub(strip)?;
            let end = pos + bytes.get(pos..)?.iter().position(|&b| b == 0)?;
            let mut path = previous[..keep].to_vec();
            path.extend_from_slice(&bytes[pos..end]);
            pos = end + 1;
            path
        } else {
            let end = pos + bytes.get(pos..)?.iter().position(|&b| b == 0)?;
            let path = bytes[pos..end].to_vec();
            // Entries are NUL-padded to a multiple of eight bytes.
            let len = end - start;
            pos = start + (len + 8) / 8 * 8;
            path
        };
        if !each(&path) {
            return Some(());
        }
        previous = path;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(dir)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn venv_repo(index_version: &str) -> Option<tempfile::TempDir> {
        let tmp = tempfile::tempdir().ok()?;
        let root = tmp.path();
        if !git(root, &["init", "-q"]) {
            return None;
        }
        git(root, &["config", "index.version", index_version]);
        for d in ["src", ".venv/bin", "other/.venv"] {
            std::fs::create_dir_all(root.join(d)).ok()?;
        }
        std::fs::write(root.join("src/main.ty"), "x").ok()?;
        std::fs::write(root.join(".venv/pyvenv.cfg"), "home = /usr/bin\n").ok()?;
        std::fs::write(root.join(".venv/bin/python"), "#!/bin/sh\n").ok()?;
        std::fs::write(root.join("other/.venv/pyvenv.cfg"), "").ok()?;
        Some(tmp)
    }

    #[test]
    fn untracked_venv_is_not_reported() {
        let Some(tmp) = venv_repo("2") else { return };
        let root = tmp.path();
        assert!(git(root, &["add", "src/main.ty"]));
        assert_eq!(tracked_in_git(&root.join(".venv")), None);
    }

    #[test]
    fn committed_venv_is_reported_for_every_index_version() {
        for version in ["2", "3", "4"] {
            let Some(tmp) = venv_repo(version) else {
                return;
            };
            let root = tmp.path();
            assert!(git(root, &["add", "-f", "src/main.ty", ".venv"]));
            assert_eq!(
                tracked_in_git(&root.join(".venv")).as_deref(),
                Some(".venv"),
                "index version {version}"
            );
            // A sibling path that merely shares the prefix is not inside.
            assert_eq!(tracked_in_git(&root.join(".ve")), None);
            assert_eq!(tracked_in_git(&root.join("other/.venv")), None);
        }
    }

    #[test]
    fn not_a_repository_or_garbage_index_is_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(tracked_in_git(&tmp.path().join(".venv")), None);
        std::fs::create_dir_all(tmp.path().join(".git")).unwrap();
        std::fs::write(
            tmp.path().join(".git/index"),
            b"DIRC\0\0\0\x02\xff\xff\xff\xff",
        )
        .unwrap();
        assert_eq!(tracked_in_git(&tmp.path().join(".venv")), None);
    }

    #[test]
    fn index_parser_survives_truncation() {
        let Some(tmp) = venv_repo("4") else { return };
        let root = tmp.path();
        assert!(git(root, &["add", "-f", "src/main.ty", ".venv"]));
        let bytes = std::fs::read(root.join(".git/index")).unwrap();
        for cut in 0..bytes.len() {
            let _ = index_paths(&bytes[..cut], 20, &mut |_| true);
        }
    }
}
