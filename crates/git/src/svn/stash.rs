//! Stashes for Subversion working copies.
//!
//! Subversion has no stash, so a stash is a directory inside the working copy's `.svn`
//! directory that holds a copy of every stashed file, along with the text it was based
//! on. Stashing reverts those files, and applying a stash puts the copies back.
//!
//! Unlike `git stash pop`, applying never merges: if a stashed path has changed since it
//! was stashed (it was edited, or an update brought in a newer version), nothing is
//! applied and the stash is kept, so that no change can be lost on either side.

use super::{
    Change, ItemStatus, StatusEntry, SvnBinary, base_text, check_output, is_within_any,
    path_ancestors, path_target, status_entries,
};
use crate::repository::RepoPath;
use crate::stash::{GitStash, StashEntry};
use crate::{DOT_GIT, DOT_SVN, Oid};
use anyhow::{Context as _, Result, bail};
use collections::HashMap;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const STASH_DIRECTORY: &str = "zed-stash";
const MANIFEST: &str = "manifest";
const MANIFEST_HEADER: &str = "zed-svn-stash 1";
const FILES: &str = "files";
const BASE: &str = "base";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// A versioned file with local edits. Both its text and its base text are kept.
    Modified,
    /// A file scheduled for addition.
    Added,
    /// A directory scheduled for addition.
    AddedDirectory,
    /// A file or directory scheduled for deletion.
    Deleted,
    /// A versioned file that was deleted from disk without telling Subversion.
    Missing,
    /// An unversioned file.
    Unversioned,
}

impl Kind {
    fn code(self) -> &'static str {
        match self {
            Kind::Modified => "M",
            Kind::Added => "A",
            Kind::AddedDirectory => "AD",
            Kind::Deleted => "D",
            Kind::Missing => "X",
            Kind::Unversioned => "U",
        }
    }

    fn parse(code: &str) -> Option<Self> {
        Some(match code {
            "M" => Kind::Modified,
            "A" => Kind::Added,
            "AD" => Kind::AddedDirectory,
            "D" => Kind::Deleted,
            "X" => Kind::Missing,
            "U" => Kind::Unversioned,
            _ => return None,
        })
    }

    fn has_file(self) -> bool {
        matches!(self, Kind::Modified | Kind::Added | Kind::Unversioned)
    }
}

#[derive(Debug, PartialEq)]
struct Item {
    kind: Kind,
    path: String,
}

#[derive(Debug, PartialEq)]
struct Manifest {
    timestamp: i64,
    branch: Option<String>,
    message: String,
    items: Vec<Item>,
}

struct Stash {
    directory: PathBuf,
    id: u128,
    manifest: Manifest,
}

impl Stash {
    fn file(&self, index: usize) -> PathBuf {
        self.directory.join(FILES).join(index.to_string())
    }

    fn base(&self, index: usize) -> PathBuf {
        self.directory.join(BASE).join(index.to_string())
    }
}

impl Manifest {
    fn serialize(&self) -> String {
        let mut text = format!("{MANIFEST_HEADER}\ntime {}\n", self.timestamp);
        if let Some(branch) = &self.branch {
            text.push_str(&format!("branch {}\n", single_line(branch)));
        }
        text.push_str(&format!("message {}\n", single_line(&self.message)));
        for item in &self.items {
            text.push_str(&format!("entry {} {}\n", item.kind.code(), item.path));
        }
        text
    }

    fn parse(text: &str) -> Result<Self> {
        let mut lines = text.lines();
        if lines.next() != Some(MANIFEST_HEADER) {
            bail!("not a stash manifest");
        }
        let mut manifest = Manifest {
            timestamp: 0,
            branch: None,
            message: String::new(),
            items: Vec::new(),
        };
        for line in lines {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "time" => manifest.timestamp = value.parse().context("invalid stash time")?,
                "branch" => manifest.branch = Some(value.to_string()),
                "message" => manifest.message = value.to_string(),
                "entry" => {
                    let (code, path) = value.split_once(' ').context("invalid stash entry")?;
                    manifest.items.push(Item {
                        kind: Kind::parse(code).context("unknown stash entry kind")?,
                        path: path.to_string(),
                    });
                }
                _ => {}
            }
        }
        Ok(manifest)
    }
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn stash_root(admin_dir: &Path) -> PathBuf {
    admin_dir.join(STASH_DIRECTORY)
}

/// Lists the stashes, newest first, which is the order of their indices.
fn list(admin_dir: &Path) -> Result<Vec<Stash>> {
    let children = match std::fs::read_dir(stash_root(admin_dir)) {
        Ok(children) => children,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("failed to read stashes"),
    };
    let mut stashes = Vec::new();
    for child in children.flatten() {
        let directory = child.path();
        // Other names are stashes that were interrupted while being written.
        let Some(id) = child
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u128>().ok())
        else {
            continue;
        };
        let manifest = std::fs::read_to_string(directory.join(MANIFEST))
            .map_err(anyhow::Error::from)
            .and_then(|text| Manifest::parse(&text));
        match manifest {
            Ok(manifest) => stashes.push(Stash {
                directory,
                id,
                manifest,
            }),
            Err(error) => log::warn!("ignoring unreadable stash {directory:?}: {error:#}"),
        }
    }
    stashes.sort_by_key(|stash| std::cmp::Reverse(stash.id));
    Ok(stashes)
}

fn stash_at(admin_dir: &Path, index: Option<usize>) -> Result<Stash> {
    let index = index.unwrap_or(0);
    list(admin_dir)?
        .into_iter()
        .nth(index)
        .with_context(|| format!("there is no stash at index {index}"))
}

/// Stash ids are timestamps, so they can't collide with the ids of Subversion revisions.
fn oid_for(id: u128) -> Oid {
    let mut bytes = [0u8; 20];
    bytes[..16].copy_from_slice(&id.to_be_bytes());
    bytes[16] = 0xff;
    Oid::from_bytes(&bytes).unwrap_or_else(|_| Oid::from_svn_revision(0))
}

pub(super) fn entries(admin_dir: &Path) -> Result<GitStash> {
    let entries = list(admin_dir)?
        .into_iter()
        .enumerate()
        .map(|(index, stash)| StashEntry {
            index,
            oid: oid_for(stash.id),
            message: stash.manifest.message,
            branch: stash.manifest.branch,
            timestamp: stash.manifest.timestamp,
        })
        .collect::<Vec<_>>();
    Ok(GitStash {
        entries: entries.into(),
    })
}

/// Stashes the local changes inside `paths` and reverts them. With `only_included`,
/// files that are left out of the next commit and unversioned files stay as they are.
pub(super) async fn save(
    svn: &SvnBinary,
    admin_dir: &Path,
    paths: &[RepoPath],
    only_included: bool,
    message: Option<String>,
    branch: Option<String>,
    env: &HashMap<String, String>,
) -> Result<()> {
    let working_directory = svn.working_directory.clone();
    let entries = status_entries(svn, &[]).await?;
    let entries_by_path = entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect::<HashMap<_, _>>();

    let mut selected = BTreeMap::new();
    // The unversioned directory that each stashed unversioned file is in, if any, so
    // that it can be removed once it's empty.
    let mut unversioned_roots = HashMap::default();
    for entry in &entries {
        if entry.path.is_empty() || !is_within_any(&entry.path, paths) {
            continue;
        }
        if only_included && entry.is_excluded_from_commit() {
            continue;
        }
        let Some(change) = entry.change() else {
            continue;
        };
        let path = entry.path.as_str();
        let absolute_path = working_directory.join(path);
        let kind = match change {
            Change::Untracked => {
                if !only_included {
                    let mut files = Vec::new();
                    collect_files(&absolute_path, path, &mut files);
                    for file in files {
                        if file != path {
                            unversioned_roots.insert(file.clone(), path.to_string());
                        }
                        selected.insert(file, Kind::Unversioned);
                    }
                }
                continue;
            }
            Change::Conflicted => {
                bail!("Resolve the conflict in {path} before stashing")
            }
            Change::TypeChanged => {
                bail!("{path} is obstructed by an unversioned item, so it can't be stashed")
            }
            Change::Added if entry.copied => bail!(
                "{path} was moved or copied, which a stash can't record. Commit or revert it first."
            ),
            Change::Added if absolute_path.is_dir() => Kind::AddedDirectory,
            Change::Added => Kind::Added,
            Change::Deleted => Kind::Deleted,
            Change::Missing => Kind::Missing,
            Change::Modified => {
                if entry.item == ItemStatus::Replaced {
                    bail!(
                        "{path} was replaced, which a stash can't record. Commit or revert it first."
                    )
                }
                if entry.props == "modified" {
                    bail!(
                        "{path} has property changes, which a stash can't record. Commit or revert them first."
                    )
                }
                if absolute_path.is_dir() {
                    continue;
                }
                Kind::Modified
            }
        };
        selected.insert(path.to_string(), kind);
    }
    // Files inside unversioned directories aren't reported individually.
    if !only_included {
        for path in paths {
            let path = path.as_unix_str();
            if selected.contains_key(path) || entries_by_path.contains_key(path) {
                continue;
            }
            let root = path_ancestors(path).find(|ancestor| {
                entries_by_path
                    .get(ancestor)
                    .is_some_and(|entry| entry.item == ItemStatus::Unversioned)
            });
            if let Some(root) = root
                && working_directory.join(path).is_file()
            {
                unversioned_roots.insert(path.to_string(), root.to_string());
                selected.insert(path.to_string(), Kind::Unversioned);
            }
        }
    }
    // Git doesn't track directories, so the paths to stash never name them. A newly added
    // directory goes into the stash once everything that changed inside it does.
    let mut added_directories = entries
        .iter()
        .filter(|entry| {
            entry.item == ItemStatus::Added
                && !entry.copied
                && !entry.path.is_empty()
                && !selected.contains_key(&entry.path)
                && !(only_included && entry.is_excluded_from_commit())
                && working_directory.join(&entry.path).is_dir()
        })
        .map(|entry| entry.path.as_str())
        .collect::<Vec<_>>();
    added_directories.sort_unstable_by(|a, b| b.cmp(a));
    for directory in added_directories {
        let is_inside = |path: &str| {
            path.strip_prefix(directory)
                .is_some_and(|rest| rest.starts_with('/'))
        };
        let has_stashed_content = selected.keys().any(|path| is_inside(path));
        let has_other_content = entries.iter().any(|entry| {
            is_inside(&entry.path)
                && entry.change().is_some()
                && entry.item != ItemStatus::Unversioned
                && !selected.contains_key(&entry.path)
        });
        if has_stashed_content && !has_other_content {
            selected.insert(directory.to_string(), Kind::AddedDirectory);
        }
    }
    if selected.is_empty() {
        bail!("There are no local changes to stash");
    }

    let items = selected
        .into_iter()
        .map(|(path, kind)| Item { kind, path })
        .collect::<Vec<_>>();
    for item in &items {
        if item.path.contains(['\n', '\r']) {
            bail!("{:?} can't be stashed because of its name", item.path);
        }
        if item.kind.has_file() {
            let metadata = std::fs::symlink_metadata(working_directory.join(&item.path))
                .with_context(|| format!("failed to read {}", item.path))?;
            if !metadata.is_file() {
                bail!("{} isn't a regular file, so it can't be stashed", item.path);
            }
        }
    }

    // Write the stash under a temporary name first, so that an interrupted stash is
    // never mistaken for a complete one.
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let id = timestamp.as_nanos();
    let root = stash_root(admin_dir);
    let temporary_directory = root.join(format!("incomplete-{id}"));
    let stash = Stash {
        directory: temporary_directory.clone(),
        id,
        manifest: Manifest {
            timestamp: timestamp.as_secs() as i64,
            message: match message.as_deref().map(single_line) {
                Some(message) if !message.is_empty() => message,
                _ => match &branch {
                    Some(branch) => format!("WIP on {branch}"),
                    None => "WIP".to_string(),
                },
            },
            branch,
            items,
        },
    };
    let written = write_stash(svn, &stash, &working_directory).await;
    if let Err(error) = written {
        std::fs::remove_dir_all(&temporary_directory).ok();
        return Err(error.context("failed to save the stash"));
    }
    let directory = root.join(id.to_string());
    std::fs::rename(&temporary_directory, &directory).context("failed to save the stash")?;

    // Everything is saved, so now the working copy can be cleaned.
    let items = &stash.manifest.items;
    let revert = |depth: &'static str, paths: Vec<&str>| {
        let mut command = svn.command(["revert", "--depth", depth, "--"]);
        command
            .args(paths.into_iter().map(path_target))
            .envs(env.iter());
        async move {
            let output = command.output().await?;
            check_output(&output)
        }
    };
    let to_restore = items
        .iter()
        .filter(|item| matches!(item.kind, Kind::Modified | Kind::Missing))
        .map(|item| item.path.as_str())
        .collect::<Vec<_>>();
    if !to_restore.is_empty() {
        revert("empty", to_restore).await?;
    }
    // Everything inside a deleted directory was deleted with it, and comes back with it.
    let deleted = topmost_paths(
        items
            .iter()
            .filter(|item| item.kind == Kind::Deleted)
            .map(|item| item.path.as_str()),
    );
    if !deleted.is_empty() {
        revert("infinity", deleted).await?;
    }
    // And additions have to be undone from the inside out.
    let added = items
        .iter()
        .rev()
        .filter(|item| matches!(item.kind, Kind::Added | Kind::AddedDirectory))
        .map(|item| item.path.as_str())
        .collect::<Vec<_>>();
    if !added.is_empty() {
        revert("empty", added).await?;
    }
    for item in items.iter().rev() {
        let absolute_path = working_directory.join(&item.path);
        match item.kind {
            Kind::Added => {
                std::fs::remove_file(&absolute_path).ok();
            }
            Kind::AddedDirectory => {
                // This leaves the directory alone if something unstashed is still in it.
                std::fs::remove_dir(&absolute_path).ok();
            }
            Kind::Unversioned => {
                std::fs::remove_file(&absolute_path).ok();
                if let Some(root) = unversioned_roots.get(&item.path) {
                    // Innermost first, stopping at a directory that still has something
                    // in it.
                    let ancestors = path_ancestors(&item.path).collect::<Vec<_>>();
                    for ancestor in ancestors.into_iter().rev() {
                        if std::fs::remove_dir(working_directory.join(ancestor)).is_err()
                            || ancestor == root
                        {
                            break;
                        }
                    }
                }
            }
            Kind::Modified | Kind::Deleted | Kind::Missing => {}
        }
    }
    Ok(())
}

async fn write_stash(svn: &SvnBinary, stash: &Stash, working_directory: &Path) -> Result<()> {
    std::fs::create_dir_all(stash.directory.join(FILES))?;
    std::fs::create_dir_all(stash.directory.join(BASE))?;
    for (index, item) in stash.manifest.items.iter().enumerate() {
        if item.kind.has_file() {
            // Copying keeps the file's permissions.
            std::fs::copy(working_directory.join(&item.path), stash.file(index))
                .with_context(|| format!("failed to copy {}", item.path))?;
        }
        if item.kind == Kind::Modified {
            let base = base_text(svn, &item.path)
                .await?
                .with_context(|| format!("{} has no base text", item.path))?;
            std::fs::write(stash.base(index), base)?;
        }
    }
    std::fs::write(stash.directory.join(MANIFEST), stash.manifest.serialize())?;
    Ok(())
}

/// Drops the paths that are inside another one of the paths. They have to be sorted.
fn topmost_paths<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut topmost: Vec<&str> = Vec::new();
    for path in paths {
        let is_inside = topmost.iter().any(|parent| {
            path.strip_prefix(parent)
                .is_some_and(|rest| rest.starts_with('/'))
        });
        if !is_inside {
            topmost.push(path);
        }
    }
    topmost
}

/// Lists the files in an unversioned file or directory, like `git stash --include-untracked`
/// would.
fn collect_files(absolute_path: &Path, path: &str, files: &mut Vec<String>) {
    let Ok(metadata) = std::fs::symlink_metadata(absolute_path) else {
        return;
    };
    if metadata.is_file() {
        files.push(path.to_string());
        return;
    }
    if !metadata.is_dir() {
        return;
    }
    // Nested working copies and repositories are separate repositories.
    if absolute_path.join(DOT_SVN).exists() || absolute_path.join(DOT_GIT).exists() {
        return;
    }
    let Ok(children) = std::fs::read_dir(absolute_path) else {
        return;
    };
    for child in children.flatten() {
        if let Some(name) = child.file_name().to_str() {
            collect_files(&child.path(), &format!("{path}/{name}"), files);
        }
    }
}

/// Puts a stash's changes back into the working copy, and deletes the stash if `pop` is
/// set. Nothing is changed unless every stashed path is still the way stashing left it.
pub(super) async fn apply(
    svn: &SvnBinary,
    admin_dir: &Path,
    index: Option<usize>,
    pop: bool,
    env: &HashMap<String, String>,
) -> Result<()> {
    let stash = stash_at(admin_dir, index)?;
    let working_directory = svn.working_directory.clone();
    let entries = status_entries(svn, &[]).await?;
    let entries_by_path = entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect::<HashMap<_, _>>();
    let status_of = |path: &str| -> Option<&StatusEntry> {
        entries_by_path
            .get(path)
            .copied()
            .filter(|entry| entry.change().is_some())
    };

    let items = &stash.manifest.items;
    let mut changed_paths = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let absolute_path = working_directory.join(&item.path);
        let exists = std::fs::symlink_metadata(&absolute_path).is_ok();
        let is_unchanged = status_of(&item.path).is_none();
        let can_apply = match item.kind {
            Kind::Modified => {
                is_unchanged && {
                    let current = std::fs::read(&absolute_path).ok();
                    current.is_some()
                        && (current == std::fs::read(stash.base(index)).ok()
                            || current == std::fs::read(stash.file(index)).ok())
                }
            }
            Kind::Added | Kind::Unversioned => !exists,
            Kind::AddedDirectory => !exists || absolute_path.is_dir(),
            Kind::Deleted | Kind::Missing => is_unchanged && exists,
        };
        if !can_apply {
            changed_paths.push(item.path.as_str());
        }
    }
    if !changed_paths.is_empty() {
        let count = changed_paths.len();
        let mut listed = changed_paths
            .iter()
            .take(10)
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        if count > 10 {
            listed.push_str(&format!(" and {} more", count - 10));
        }
        bail!(
            "The stash wasn't applied, because these paths changed since it was made: {listed}. Commit or revert them and try again."
        );
    }

    let mut to_add = Vec::new();
    let mut to_delete = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let absolute_path = working_directory.join(&item.path);
        let restore_file = || -> Result<()> {
            if let Some(parent) = absolute_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(stash.file(index), &absolute_path)
                .with_context(|| format!("failed to restore {}", item.path))?;
            Ok(())
        };
        match item.kind {
            Kind::Modified | Kind::Unversioned => restore_file()?,
            Kind::Added => {
                restore_file()?;
                to_add.push(item.path.as_str());
            }
            Kind::AddedDirectory => {
                let is_versioned = absolute_path.is_dir()
                    && entries_by_path.get(item.path.as_str()).is_none_or(|entry| {
                        !matches!(entry.item, ItemStatus::Unversioned | ItemStatus::Ignored)
                    });
                std::fs::create_dir_all(&absolute_path)?;
                if !is_versioned {
                    to_add.push(item.path.as_str());
                }
            }
            Kind::Missing => {
                std::fs::remove_file(&absolute_path)
                    .with_context(|| format!("failed to delete {}", item.path))?;
            }
            Kind::Deleted => to_delete.push(item.path.as_str()),
        }
    }
    // Deleting a directory deletes what's inside it.
    let to_delete = topmost_paths(to_delete.into_iter());
    let run = |args: &[&str], paths: Vec<&str>| {
        let mut command = svn.command(args.iter().map(OsString::from));
        command
            .arg("--")
            .args(paths.into_iter().map(path_target))
            .envs(env.iter());
        async move {
            let output = command.output().await?;
            check_output(&output)
        }
    };
    if !to_add.is_empty() {
        run(&["add", "--parents", "--depth", "empty"], to_add).await?;
    }
    if !to_delete.is_empty() {
        run(&["delete"], to_delete).await?;
    }

    if pop {
        std::fs::remove_dir_all(&stash.directory).context("failed to delete the stash")?;
    }
    Ok(())
}

pub(super) fn drop(admin_dir: &Path, index: Option<usize>) -> Result<()> {
    let stash = stash_at(admin_dir, index)?;
    std::fs::remove_dir_all(&stash.directory).context("failed to delete the stash")
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn test_manifest_round_trip() {
        let manifest = Manifest {
            timestamp: 1_796_000_000,
            branch: Some("branches/release 1.2".to_string()),
            message: "Half-finished\nrefactoring".to_string(),
            items: vec![
                Item {
                    kind: Kind::Modified,
                    path: "src/main file.rs".to_string(),
                },
                Item {
                    kind: Kind::AddedDirectory,
                    path: "docs".to_string(),
                },
                Item {
                    kind: Kind::Missing,
                    path: "old.txt".to_string(),
                },
            ],
        };
        let parsed = Manifest::parse(&manifest.serialize()).unwrap();
        assert_eq!(parsed.message, "Half-finished refactoring");
        assert_eq!(parsed.branch, manifest.branch);
        assert_eq!(parsed.timestamp, manifest.timestamp);
        assert_eq!(parsed.items, manifest.items);
        assert!(Manifest::parse("something else").is_err());
    }

    #[test]
    fn test_stash_ids_are_not_revisions() {
        let oid = oid_for(1_796_000_000_000_000_000);
        assert_eq!(oid.svn_revision(), None);
        assert_ne!(oid, oid_for(1_796_000_000_000_000_001));
    }
}
