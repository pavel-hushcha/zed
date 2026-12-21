//! What the Git panel does for Subversion working copies only.

use super::GitPanel;
use gpui::Context;

impl GitPanel {
    /// Runs `svn cleanup`, which a working copy needs after an interrupted operation.
    pub(crate) fn svn_cleanup(&mut self, cx: &mut Context<Self>) {
        let Some(active_repository) = self.active_repository.clone() else {
            return;
        };

        cx.spawn(async move |this, cx| {
            let result = active_repository
                .update(cx, |repo, _| repo.svn_cleanup())
                .await;
            this.update(cx, |this, cx| {
                if let Ok(Err(error)) = result {
                    this.show_error_toast("svn cleanup", error, cx);
                }
                cx.notify();
            })
        })
        .detach();
    }
}
