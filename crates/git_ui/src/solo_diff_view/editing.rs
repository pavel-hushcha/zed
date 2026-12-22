//! Editing a file in its diff.

use super::SoloDiffView;
use editor::{EditorEvent, SplittableEditor};
use gpui::{Context, Entity};

impl SoloDiffView {
    /// Passes on what the editor reports about edits and saves. The workspace
    /// goes by these events to save an edited item after a delay and to redraw
    /// its tab; without them the view is only saved when asked to.
    pub(super) fn forward_edit_events(editor: &Entity<SplittableEditor>, cx: &mut Context<Self>) {
        cx.subscribe(editor, |_, _, event: &EditorEvent, cx| {
            if matches!(
                event,
                EditorEvent::BufferEdited | EditorEvent::DirtyChanged | EditorEvent::Saved
            ) {
                cx.emit(event.clone());
            }
        })
        .detach();
    }
}
