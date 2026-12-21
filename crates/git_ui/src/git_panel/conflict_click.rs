//! What a click on a file with a conflict opens.

use super::GitPanel;
use settings::GitPanelClickBehavior;

impl GitPanel {
    /// Whether every file a click acts on has a conflict.
    fn selection_is_conflicted(&self) -> bool {
        let entries = self.effective_status_entries();
        !entries.is_empty() && entries.iter().all(|entry| entry.status.is_conflicted())
    }

    /// A file diff does not mark conflicts up, the file itself does: the sides
    /// are highlighted there and each can be taken with a button. So a click
    /// that would open the diff of a conflicted file opens the file.
    pub(super) fn click_behavior_for_selection(
        &self,
        behavior: GitPanelClickBehavior,
    ) -> GitPanelClickBehavior {
        if matches!(behavior, GitPanelClickBehavior::FileDiff) && self.selection_is_conflicted() {
            GitPanelClickBehavior::ViewFile
        } else {
            behavior
        }
    }
}
