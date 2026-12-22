//! Asks which format to export rows in.

use database_client::{DatabaseKind, ExportFormat, SqlDialect};
use futures::channel::oneshot;
use gpui::{
    App, AsyncWindowContext, Context, DismissEvent, EventEmitter, FocusHandle, Focusable, Render,
    SharedString, WeakEntity, Window,
};
use ui::{ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

pub struct ExportFormatPicker {
    title: SharedString,
    formats: Vec<ExportFormat>,
    selected_index: usize,
    focus_handle: FocusHandle,
    sender: Option<oneshot::Sender<ExportFormat>>,
}

pub fn label(format: ExportFormat) -> &'static str {
    match format {
        ExportFormat::Csv => "CSV",
        ExportFormat::Json => "JSON",
        ExportFormat::Inserts => "INSERT statements",
    }
}

pub fn file_extension(format: ExportFormat) -> &'static str {
    match format {
        ExportFormat::Csv => "csv",
        ExportFormat::Json => "json",
        ExportFormat::Inserts => "sql",
    }
}

impl ExportFormatPicker {
    /// Returns `None` if the picker is dismissed.
    pub async fn ask(
        workspace: &WeakEntity<Workspace>,
        title: SharedString,
        kind: DatabaseKind,
        cx: &mut AsyncWindowContext,
    ) -> Option<ExportFormat> {
        let mut formats = vec![ExportFormat::Csv, ExportFormat::Json];
        if SqlDialect::for_kind(kind).is_some() {
            formats.push(ExportFormat::Inserts);
        }
        let (sender, receiver) = oneshot::channel();
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.toggle_modal(window, cx, |_, cx| Self {
                    title,
                    formats,
                    selected_index: 0,
                    focus_handle: cx.focus_handle(),
                    sender: Some(sender),
                });
            })
            .log_err()?;
        receiver.await.ok()
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected_index = index.min(self.formats.len().saturating_sub(1));
        cx.notify();
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select(self.selected_index.saturating_sub(1), cx);
    }

    fn select_next(&mut self, _: &menu::SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected_index + 1, cx);
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(format) = self.formats.get(self.selected_index).copied()
            && let Some(sender) = self.sender.take()
            && sender.send(format).is_err()
        {
            log::debug!("the results were closed before they were exported");
        }
        cx.emit(DismissEvent);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

impl EventEmitter<DismissEvent> for ExportFormatPicker {}

impl Focusable for ExportFormatPicker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for ExportFormatPicker {}

impl Render for ExportFormatPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("DatabaseExportFormat")
            .track_focus(&self.focus_handle)
            .elevation_3(cx)
            .w(rems(20.))
            .p_2()
            .gap_1()
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .child(Label::new(self.title.clone()))
            .children(self.formats.iter().enumerate().map(|(index, format)| {
                ListItem::new(index)
                    .spacing(ListItemSpacing::Sparse)
                    .toggle_state(index == self.selected_index)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select(index, cx);
                        this.confirm(&menu::Confirm, window, cx);
                    }))
                    .child(Label::new(label(*format)))
            }))
    }
}
