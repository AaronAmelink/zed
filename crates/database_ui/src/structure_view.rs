//! A tab that shows the columns, indexes, keys, constraints and definition of a table.

use std::sync::Arc;

use database_client::{ConnectionColor, TableStructure};
use editor::Editor;
use gpui::{
    Action as _, App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable, Point,
    Render, ScrollHandle, SharedString, Task, WeakEntity, Window, point,
};
use gpui_tokio::Tokio;
use language::LanguageRegistry;
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{Workspace, item::Item, item::ItemEvent};

use crate::{
    NextStructureSection, PreviousStructureSection, Refresh, ScrollStructurePageDown,
    ScrollStructurePageUp, commands,
    connection_store::{ConnectionId, ConnectionStore},
    error_message,
    safeguards::tab_icon,
};

const PAGE_STEPS: isize = 10;

/// A line that the cursor can be on.
struct Stop {
    /// Where the line is among the children of the scrolled element.
    child: usize,
    section: usize,
    /// The table that opening the line leads to.
    target: Option<Vec<String>>,
}

pub struct StructureView {
    store: Entity<ConnectionStore>,
    workspace: WeakEntity<Workspace>,
    connection: ConnectionId,
    path: Vec<String>,
    color: Option<ConnectionColor>,
    /// `None` while loading.
    pub(crate) structure: Option<Result<TableStructure, SharedString>>,
    pub(crate) definition: Entity<Editor>,
    stops: Vec<Stop>,
    cursor: usize,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    load_task: Option<Task<()>>,
}

impl StructureView {
    pub(crate) fn new(
        store: Entity<ConnectionStore>,
        workspace: WeakEntity<Workspace>,
        connection: ConnectionId,
        path: Vec<String>,
        languages: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let definition = cx.new(|cx| {
            let mut editor = Editor::auto_height_unbounded(1, window, cx);
            editor.set_use_modal_editing(true);
            editor.set_read_only(true);
            editor
        });
        // SQL highlighting comes from an extension that may not be installed.
        cx.spawn({
            let definition = definition.clone();
            async move |_, cx| {
                if let Ok(language) = languages.language_for_name("SQL").await {
                    definition.update(cx, |editor, cx| {
                        if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                            buffer.update(cx, |buffer, cx| buffer.set_language(Some(language), cx));
                        }
                    });
                }
            }
        })
        .detach();
        let color = store
            .read(cx)
            .connection(&connection)
            .and_then(|connection| connection.config.color);
        let mut view = Self {
            store,
            workspace,
            connection,
            path,
            color,
            structure: None,
            definition,
            stops: Vec::new(),
            cursor: 0,
            scroll_handle: ScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            load_task: None,
        };
        view.load(window, cx);
        view
    }

    pub(crate) fn shows(&self, connection: &ConnectionId, path: &[String]) -> bool {
        self.connection == *connection && self.path == path
    }

    pub(crate) fn connection_id(&self) -> &ConnectionId {
        &self.connection
    }

    fn title(&self) -> SharedString {
        format!(
            "{} structure",
            self.path.last().map_or("", |name| name.as_str())
        )
        .into()
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.structure = None;
        self.stops.clear();
        let client = ConnectionStore::client(
            &self.store,
            &self.connection,
            self.workspace.clone(),
            window,
            cx,
        );
        let path = self.path.clone();
        self.load_task = Some(cx.spawn_in(window, async move |this, cx| {
            let structure = match client.await {
                Ok(client) => {
                    Tokio::spawn_result(cx, async move { client.table_structure(&path).await })
                        .await
                }
                Err(error) => Err(error),
            };
            this.update_in(cx, |this, window, cx| this.show(structure, window, cx))
                .log_err();
        }));
        cx.notify();
    }

    fn show(
        &mut self,
        structure: anyhow::Result<TableStructure>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_task = None;
        let structure = structure.map_err(|error| SharedString::from(error_message(&error)));
        if let Ok(structure) = &structure {
            let text = match &structure.definition {
                Some(Ok(definition)) => definition.text.clone(),
                _ => String::new(),
            };
            self.definition
                .update(cx, |editor, cx| editor.set_text(text, window, cx));
            self.stops = stops(structure);
        }
        self.cursor = self.cursor.min(self.stops.len().saturating_sub(1));
        self.structure = Some(structure);
        cx.notify();
    }

    fn refresh(&mut self, _: &Refresh, window: &mut Window, cx: &mut Context<Self>) {
        if self.load_task.is_none() {
            self.load(window, cx);
        }
    }

    fn go_to(&mut self, cursor: usize, cx: &mut Context<Self>) {
        let Some(stop) = self.stops.get(cursor) else {
            return;
        };
        self.cursor = cursor;
        // The first line also brings the headings above it into view.
        if cursor == 0 {
            self.scroll_handle.set_offset(Point::default());
        } else {
            self.scroll_handle.scroll_to_item(stop.child);
        }
        cx.notify();
    }

    /// Moves the cursor, and once it is at either end scrolls on, through a long definition.
    fn step(&mut self, steps: isize, window: &mut Window, cx: &mut Context<Self>) {
        let cursor = self
            .cursor
            .saturating_add_signed(steps)
            .min(self.stops.len().saturating_sub(1));
        if cursor != self.cursor {
            self.go_to(cursor, cx);
            return;
        }
        let offset = self.scroll_handle.offset();
        let distance = window.line_height() * steps as f32;
        let vertical = (offset.y - distance)
            .min(px(0.))
            .max(-self.scroll_handle.max_offset().y);
        self.scroll_handle.set_offset(point(offset.x, vertical));
        cx.notify();
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.step(1, window, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.step(-1, window, cx);
    }

    fn page_down(
        &mut self,
        _: &ScrollStructurePageDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.step(PAGE_STEPS, window, cx);
    }

    fn page_up(&mut self, _: &ScrollStructurePageUp, window: &mut Window, cx: &mut Context<Self>) {
        self.step(-PAGE_STEPS, window, cx);
    }

    fn select_first(&mut self, _: &menu::SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to(0, cx);
    }

    fn select_last(&mut self, _: &menu::SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to(self.stops.len().saturating_sub(1), cx);
        self.scroll_handle.scroll_to_bottom();
    }

    /// Goes to the first line of the next or previous section, wrapping around.
    fn move_section(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(current) = self.stops.get(self.cursor).map(|stop| stop.section) else {
            return;
        };
        let Some(count) = self.stops.last().map(|stop| stop.section + 1) else {
            return;
        };
        let step = if forward { 1 } else { count - 1 };
        let section = (current + step) % count;
        if let Some(cursor) = self.stops.iter().position(|stop| stop.section == section) {
            self.go_to(cursor, cx);
        }
    }

    fn next_section(&mut self, _: &NextStructureSection, _: &mut Window, cx: &mut Context<Self>) {
        self.move_section(true, cx);
    }

    fn previous_section(
        &mut self,
        _: &PreviousStructureSection,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_section(false, cx);
    }

    fn open_target(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self
            .stops
            .get(self.cursor)
            .and_then(|stop| stop.target.clone())
        else {
            return;
        };
        let connection = self.connection.clone();
        let workspace = self.workspace.clone();
        // The workspace may be dispatching this action.
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    commands::open_structure(connection, path, workspace, window, cx);
                })
                .log_err();
        });
    }

    /// The path of the table that opening the line at the cursor leads to.
    #[cfg(test)]
    pub(crate) fn cursor_target(&self) -> Option<&[String]> {
        self.stops.get(self.cursor)?.target.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn cursor_section(&self) -> Option<usize> {
        self.stops.get(self.cursor).map(|stop| stop.section)
    }

    fn render_line(&self, child: usize, cells: Vec<Label>, cx: &mut Context<Self>) -> AnyElement {
        let cursor = self
            .stops
            .binary_search_by_key(&child, |stop| stop.child)
            .ok();
        let is_selected = cursor == Some(self.cursor);
        let is_link = cursor
            .and_then(|cursor| self.stops.get(cursor))
            .is_some_and(|stop| stop.target.is_some());
        h_flex()
            .id(("structure-line", child))
            .flex_none()
            .w_full()
            .gap_2()
            .px_2()
            .when(is_selected, |line| {
                line.bg(cx.theme().colors().element_selected)
            })
            .when(is_link, |line| line.cursor_pointer())
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(cursor) = cursor {
                    this.cursor = cursor;
                    this.open_target(&menu::Confirm, window, cx);
                    cx.notify();
                }
            }))
            .children(
                cells
                    .into_iter()
                    .map(|cell| div().flex_1().min_w_0().child(cell.size(LabelSize::Small))),
            )
            .into_any_element()
    }

    /// The children of the scrolled element, in the order that [`stops`] counts them.
    fn render_structure(
        &self,
        structure: &TableStructure,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let title = |text: &'static str| {
            div()
                .flex_none()
                .px_2()
                .pt_2()
                .child(Label::new(text))
                .into_any_element()
        };
        let muted = |text: SharedString| {
            div()
                .flex_none()
                .px_2()
                .child(Label::new(text).size(LabelSize::Small).color(Color::Muted))
                .into_any_element()
        };
        let mut children = Vec::new();
        if let Some(note) = structure.note {
            children.push(muted(note.into()));
        }
        for section in &structure.sections {
            children.push(title(section.title));
            children.push(muted(section.headers.join(" · ").into()));
            match &section.rows {
                Ok(rows) if rows.is_empty() => {
                    children.push(self.render_line(children.len(), vec![Label::new("None")], cx));
                }
                Ok(rows) => {
                    for row in rows {
                        let cells = row.cells.iter().cloned().map(Label::new).collect();
                        children.push(self.render_line(children.len(), cells, cx));
                    }
                }
                Err(error) => {
                    let message = Label::new(error.clone()).color(Color::Error);
                    children.push(self.render_line(children.len(), vec![message], cx));
                }
            }
        }
        match &structure.definition {
            None => {}
            Some(Err(error)) => {
                children.push(title("Definition"));
                children.push(
                    div()
                        .flex_none()
                        .px_2()
                        .child(
                            Label::new(error.clone())
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        )
                        .into_any_element(),
                );
            }
            Some(Ok(definition)) => {
                children.push(self.render_line(
                    children.len(),
                    vec![Label::new(definition.heading)],
                    cx,
                ));
                if let Some(omissions) = definition.omissions {
                    children.push(muted(omissions.into()));
                }
                let text = definition.text.clone();
                children.push(
                    h_flex()
                        .flex_none()
                        .px_2()
                        .child(
                            Button::new("copy-definition", "Copy")
                                .label_size(LabelSize::Small)
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                                }),
                        )
                        .into_any_element(),
                );
                children.push(
                    div()
                        .flex_none()
                        .p_2()
                        .child(self.definition.clone())
                        .into_any_element(),
                );
            }
        }
        children
    }
}

/// Every row of every section, or the line that says there is none, and the definition.
fn stops(structure: &TableStructure) -> Vec<Stop> {
    let mut stops = Vec::new();
    let mut child = usize::from(structure.note.is_some());
    for (section, contents) in structure.sections.iter().enumerate() {
        child += 2;
        match &contents.rows {
            Ok(rows) if !rows.is_empty() => {
                for row in rows {
                    stops.push(Stop {
                        child,
                        section,
                        target: row.target.clone(),
                    });
                    child += 1;
                }
            }
            // An error takes a line too, which tab has to be able to reach.
            _ => {
                stops.push(Stop {
                    child,
                    section,
                    target: None,
                });
                child += 1;
            }
        }
    }
    if matches!(structure.definition, Some(Ok(_))) {
        stops.push(Stop {
            child,
            section: structure.sections.len(),
            target: None,
        });
    }
    stops
}

impl Render for StructureView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let children = match &self.structure {
            None => vec![Label::new("Loading…").into_any_element()],
            Some(Err(error)) => vec![
                Label::new(error.clone())
                    .color(Color::Error)
                    .into_any_element(),
            ],
            Some(Ok(structure)) => self.render_structure(structure, cx),
        };
        v_flex()
            .key_context("DatabaseTableStructure")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .on_action(cx.listener(Self::refresh))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::next_section))
            .on_action(cx.listener(Self::previous_section))
            .on_action(cx.listener(Self::open_target))
            .child(
                h_flex()
                    .flex_none()
                    .justify_between()
                    .px_2()
                    .py_0p5()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(Label::new(self.path.join(".")).size(LabelSize::Small))
                    .child(
                        IconButton::new("refresh-structure", IconName::ArrowCircle)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Refresh"))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Refresh.boxed_clone(), cx);
                            }),
                    ),
            )
            .child(
                v_flex()
                    .id("table-structure")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .pb_2()
                    .children(children),
            )
    }
}

impl Focusable for StructureView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ItemEvent> for StructureView {}

impl Item for StructureView {
    type Event = ItemEvent;

    fn to_item_events(event: &ItemEvent, f: &mut dyn FnMut(ItemEvent)) {
        f(*event);
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.title()
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        Some(tab_icon(IconName::ListTree, self.color, cx))
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(format!("{} on {}", self.path.join("."), self.connection.name).into())
    }
}
