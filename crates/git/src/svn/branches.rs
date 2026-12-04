//! Branches and tags of repositories that follow the conventional `trunk`, `branches`
//! and `tags` layout.
//!
//! Subversion has no branches of its own: a branch is a cheap server-side copy of a
//! directory, and working on it means switching the working copy to that directory. So
//! the checked-out location is named after its path in the repository (`trunk`,
//! `branches/release-1.2`, `tags/v1.0`), and creating, renaming and deleting branches
//! are commits made directly on the server.

use super::{SvnBinary, SvnCommit, parse_commit, parse_xml};
use anyhow::{Context as _, Result, bail};
use std::ffi::OsString;

const TRUNK: &str = "trunk";
const BRANCHES: &str = "branches";
const TAGS: &str = "tags";

/// Where a working copy is checked out from, in a repository with the conventional layout.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct BranchLocation {
    /// The directory that contains `trunk`, `branches` and `tags`. Empty when they're at
    /// the root of the repository.
    project: String,
    /// `trunk`, `branches/<name>` or `tags/<name>`.
    branch: String,
    /// The directory inside the branch that the working copy's root is checked out
    /// from. Empty when the whole branch is checked out.
    subpath: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ListedBranch {
    pub name: String,
    /// The last commit made inside the branch.
    pub commit: Option<SvnCommit>,
}

impl BranchLocation {
    /// Parses a repository-relative URL like `^/project/branches/release-1.2/src`.
    pub fn parse(relative_url: &str) -> Option<Self> {
        let path = relative_url.trim_start_matches('^').trim_matches('/');
        let components = path.split('/').collect::<Vec<_>>();
        for (index, component) in components.iter().enumerate() {
            let branch_len = match *component {
                TRUNK => 1,
                BRANCHES | TAGS if index + 1 < components.len() => 2,
                _ => continue,
            };
            return Some(Self {
                project: components[..index].join("/"),
                branch: components[index..index + branch_len].join("/"),
                subpath: components[index + branch_len..].join("/"),
            });
        }
        None
    }

    /// The name of the checked-out branch, which is its path in the repository.
    pub fn name(&self) -> String {
        join(&self.project, &self.branch)
    }

    /// Returns the full name of an existing branch, given the name it's listed under.
    pub fn existing_branch_name(&self, name: &str) -> Result<String> {
        let name = name.trim().trim_matches('/');
        validate_name(name)?;
        Ok(name.to_string())
    }

    /// Returns the full name for a new branch. A bare name like `feature` is put in
    /// `branches`, while `tags/v1.0` and `branches/feature` are kept as they are.
    pub fn new_branch_name(&self, name: &str) -> Result<String> {
        let mut name = name.trim().trim_matches('/');
        validate_name(name)?;
        if !self.project.is_empty()
            && let Some(rest) = name
                .strip_prefix(self.project.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
        {
            name = rest;
        }
        let branch = if name == TRUNK || is_in(name, BRANCHES) || is_in(name, TAGS) {
            name.to_string()
        } else {
            format!("{BRANCHES}/{name}")
        };
        Ok(join(&self.project, &branch))
    }

    /// The URL to switch the working copy to in order to check out `branch_name`,
    /// keeping the working copy at the same directory inside the branch.
    pub fn checkout_url(&self, branch_name: &str) -> String {
        join(&branch_url(branch_name), &self.subpath)
    }
}

/// The repository-relative URL of a branch's root directory.
pub(super) fn branch_url(branch_name: &str) -> String {
    format!("^/{branch_name}")
}

/// Whether a branch is a tag, which is made to mark a revision rather than to work on.
pub(super) fn is_tag(branch_name: &str) -> bool {
    BranchLocation::parse(branch_name)
        .is_some_and(|location| is_in(&location.branch, TAGS) && location.subpath.is_empty())
}

pub(super) fn is_trunk(branch_name: &str) -> bool {
    BranchLocation::parse(branch_name)
        .is_some_and(|location| location.branch == TRUNK && location.subpath.is_empty())
}

/// Formats a URL as a command-line target. Subversion treats everything after the last
/// `@` as a peg revision, so URLs containing one get an empty peg.
pub(super) fn url_target(url: &str) -> OsString {
    if url.contains('@') {
        format!("{url}@").into()
    } else {
        url.into()
    }
}

/// Lists the trunk, branches and tags next to the checked-out branch. This asks the
/// server.
pub(super) async fn list(svn: &SvnBinary, location: &BranchLocation) -> Result<Vec<ListedBranch>> {
    let list_directory = async |directory: &str| {
        let url = if directory.is_empty() {
            "^/".to_string()
        } else {
            branch_url(directory)
        };
        let output = svn
            .run_with_args(
                [OsString::from("list"), "--xml".into(), "--".into()],
                [url_target(&url)],
            )
            .await?;
        parse_list(&output)
    };

    let top_level = list_directory(&location.project)
        .await
        .context("failed to list branches")?;
    let mut branches = Vec::new();
    if let Some(trunk) = top_level.iter().find(|entry| entry.name == TRUNK) {
        branches.push(ListedBranch {
            name: join(&location.project, TRUNK),
            commit: trunk.commit.clone(),
        });
    }
    for directory in [BRANCHES, TAGS] {
        if !top_level.iter().any(|entry| entry.name == directory) {
            continue;
        }
        let directory = join(&location.project, directory);
        for entry in list_directory(&directory).await? {
            branches.push(ListedBranch {
                name: join(&directory, &entry.name),
                commit: entry.commit,
            });
        }
    }
    Ok(branches)
}

fn parse_list(xml: &str) -> Result<Vec<ListedBranch>> {
    let document = parse_xml(xml)?;
    Ok(document
        .children_named("lists")
        .flat_map(|lists| lists.children_named("list"))
        .flat_map(|list| list.children_named("entry"))
        .filter(|entry| entry.attribute("kind") == Some("dir"))
        .filter_map(|entry| {
            let name = entry.child("name")?.text.trim().to_string();
            (!name.is_empty()).then(|| ListedBranch {
                name,
                commit: entry.child("commit").and_then(parse_commit),
            })
        })
        .collect())
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("The branch name is empty");
    }
    if name.starts_with('^')
        || name.contains('\\')
        || name.contains("://")
        || name
            .split('/')
            .any(|component| matches!(component, "" | "." | ".."))
        || name.chars().any(|character| character.is_control())
    {
        bail!("{name:?} isn't a valid Subversion branch name");
    }
    Ok(())
}

fn is_in(name: &str, directory: &str) -> bool {
    name.strip_prefix(directory)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|rest| !rest.is_empty())
}

fn join(parent: &str, child: &str) -> String {
    match (parent.is_empty(), child.is_empty()) {
        (true, _) => child.to_string(),
        (_, true) => parent.to_string(),
        _ => format!("{parent}/{child}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn location(project: &str, branch: &str, subpath: &str) -> Option<BranchLocation> {
        Some(BranchLocation {
            project: project.to_string(),
            branch: branch.to_string(),
            subpath: subpath.to_string(),
        })
    }

    #[test]
    fn test_parse_branch_location() {
        assert_eq!(BranchLocation::parse("^/trunk"), location("", "trunk", ""));
        assert_eq!(
            BranchLocation::parse("^/project/trunk/src/lib"),
            location("project", "trunk", "src/lib")
        );
        assert_eq!(
            BranchLocation::parse("^/a/b/branches/release-1.2"),
            location("a/b", "branches/release-1.2", "")
        );
        assert_eq!(
            BranchLocation::parse("^/tags/v1.0/docs"),
            location("", "tags/v1.0", "docs")
        );
        // `branches` itself isn't a branch, and neither is a repository without the layout.
        assert_eq!(BranchLocation::parse("^/branches"), None);
        assert_eq!(BranchLocation::parse("^/"), None);
        assert_eq!(BranchLocation::parse("^/src/lib"), None);
    }

    #[test]
    fn test_branch_names() {
        let location = BranchLocation::parse("^/project/branches/old/src").unwrap();
        assert_eq!(location.name(), "project/branches/old");
        assert_eq!(
            location.new_branch_name("feature").unwrap(),
            "project/branches/feature"
        );
        assert_eq!(
            location.new_branch_name("team/feature").unwrap(),
            "project/branches/team/feature"
        );
        assert_eq!(
            location.new_branch_name("tags/v1.0").unwrap(),
            "project/tags/v1.0"
        );
        assert_eq!(
            location
                .new_branch_name("project/branches/feature")
                .unwrap(),
            "project/branches/feature"
        );
        assert!(location.new_branch_name("../feature").is_err());
        assert!(location.new_branch_name("").is_err());
        assert_eq!(
            location.checkout_url("project/trunk"),
            "^/project/trunk/src"
        );
        assert_eq!(
            BranchLocation::parse("^/trunk")
                .unwrap()
                .checkout_url("branches/feature"),
            "^/branches/feature"
        );

        assert!(is_tag("project/tags/v1.0"));
        assert!(!is_tag("project/branches/v1.0"));
        assert!(is_trunk("project/trunk"));
        assert!(!is_trunk("project/branches/trunk-fix"));
        assert_eq!(
            url_target("^/branches/a@b"),
            OsString::from("^/branches/a@b@")
        );
    }

    #[test]
    fn test_parse_list() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<lists>
<list path="file:///repository/branches">
<entry kind="dir">
<name>feature</name>
<commit revision="3">
<author>mikayla</author>
<date>2026-12-04T07:01:38.685950Z</date>
</commit>
</entry>
<entry kind="file">
<name>README</name>
<size>3</size>
<commit revision="2"><author>max</author><date>2026-12-04T07:01:38.685950Z</date></commit>
</entry>
</list>
</lists>"#;
        let branches = parse_list(xml).unwrap();
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].name, "feature");
        let commit = branches[0].commit.as_ref().unwrap();
        assert_eq!(commit.revision, 3);
        assert_eq!(commit.author, "mikayla");
    }
}
