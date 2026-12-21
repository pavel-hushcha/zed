//! The path of a file diff, shown above it as a button that opens the file.

// Taken from the view's own imports, which nothing else there uses any more.
use super::{HighlightStyle, SoloDiffView, file_status_label_color};
use crate::git_panel_settings::GitPanelSettings;
use editor::actions::OpenExcerpts;
use gpui::{AnyElement, App, Context, Focusable as _, StyledText, Window};
use settings::{Settings as _, StatusStyle};
use ui::{ButtonLike, Tooltip, prelude::*};
use util::paths::PathStyle;

pub(super) fn font(cx: &App) -> gpui::Font {
    theme_settings::ThemeSettings::get_global(cx)
        .buffer_font
        .clone()
}

impl SoloDiffView {
    /// Opens the file itself, at the place of the cursor in the diff.
    pub(super) fn open_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .read(cx)
            .rhs_editor()
            .clone()
            .update(cx, |editor, cx| {
                editor.open_excerpts(&OpenExcerpts, window, cx);
            });
    }

    pub(super) fn render_path_button(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text: SharedString = self
            .repo_path
            .as_ref()
            .display(PathStyle::local())
            .into_owned()
            .into();

        let buffer_font = &theme_settings::ThemeSettings::get_global(cx).buffer_font;
        let mut text_style = window.text_style();
        text_style.font_family = buffer_font.family.clone();
        text_style.font_features = buffer_font.features.clone();
        text_style.font_style = buffer_font.style;
        text_style.font_weight = buffer_font.weight;
        text_style.color = Color::Muted.color(cx);

        // When the git panel is set to convey status via label color rather
        // than an icon, tint the whole path like multibuffer headers do.
        let mut highlights = Vec::new();
        if GitPanelSettings::get_global(cx).status_style == StatusStyle::LabelColor
            && let Some(status) = self
                .repository
                .read(cx)
                .status_for_path(&self.repo_path)
                .map(|entry| entry.status)
        {
            highlights.push((
                0..text.len(),
                HighlightStyle::color(file_status_label_color(Some(status)).color(cx)),
            ));
        }

        let focus_handle = self.editor.read(cx).rhs_editor().focus_handle(cx);
        ButtonLike::new("solo-diff-open-file")
            .child(StyledText::new(text).with_default_highlights(&text_style, highlights))
            .tooltip(move |_window, cx| {
                Tooltip::for_action_in("Open File", &OpenExcerpts, &focus_handle, cx)
            })
            .on_click(cx.listener(|this, _, window, cx| this.open_file(window, cx)))
            .into_any_element()
    }
}
