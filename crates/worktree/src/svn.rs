//! What a worktree does for the Subversion working copies in it.

use fs::Fs;
use gpui::{AppContext as _, AsyncApp};
use std::path::{Path, PathBuf};

/// Runs `svn delete` on `abs_path` after it was removed, when it's versioned in a
/// Subversion working copy, so that it's committed as a deletion rather than showing up
/// as missing.
pub(crate) async fn record_deletion(fs: &dyn Fs, abs_path: PathBuf, cx: &AsyncApp) {
    if fs.is_fake() {
        return;
    }
    let result = cx
        .background_spawn({
            let abs_path = abs_path.clone();
            async move { git::svn::delete_versioned_path(&abs_path).await }
        })
        .await;
    if let Err(error) = result {
        log::warn!("svn delete of {abs_path:?} failed: {error:#}");
    }
}

/// Cancels the `svn delete` of `abs_path` after something was put back there, such as when
/// it's restored from the trash, or a buffer whose file was deleted is saved.
pub(crate) async fn cancel_deletion(fs: &dyn Fs, abs_path: PathBuf, cx: &AsyncApp) {
    if fs.is_fake() {
        return;
    }
    let result = cx
        .background_spawn({
            let abs_path = abs_path.clone();
            async move { git::svn::restore_deleted_path(&abs_path).await }
        })
        .await;
    if let Err(error) = result {
        log::error!("cancelling the svn delete of {abs_path:?} failed: {error:#}");
    }
}

/// Whether a change inside an administrative directory is of no interest: `None` when
/// `admin_dir` is not the `.svn` of a Subversion working copy.
pub(crate) fn is_ignored_in_admin_dir(admin_dir: &Path, path_in_admin_dir: &Path) -> Option<bool> {
    git::svn::is_svn_admin_dir(admin_dir).then(|| {
        path_in_admin_dir != Path::new("") && path_in_admin_dir != Path::new(git::svn::WC_DB)
    })
}
