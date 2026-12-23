//! Asks for the values of the `:name` parameters of a statement.

use collections::HashMap;
use database_client::{Parameter, ParameterType, ParameterValue};
use editor::Editor;
use futures::channel::oneshot;
use gpui::{
    App, AsyncWindowContext, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Global, Render, SharedString, Subscription, WeakEntity, Window,
};
use ui::prelude::*;
use util::ResultExt as _;
use workspace::{ModalView, Workspace};
use zed_actions::editor::{MoveDown, MoveUp};

use crate::connection_store::ConnectionId;

/// What was last entered for each parameter, which is never written anywhere.
#[derive(Default)]
struct RememberedParameters(HashMap<(ConnectionId, String), (ParameterType, String)>);

impl Global for RememberedParameters {}

struct ParameterRow {
    name: String,
    parameter_type: ParameterType,
    editor: Entity<Editor>,
}

pub struct ParameterModal {
    connection: ConnectionId,
    rows: Vec<ParameterRow>,
    error: Option<SharedString>,
    focus_handle: FocusHandle,
    sender: Option<oneshot::Sender<Vec<Parameter>>>,
    _focus_subscription: Subscription,
}

impl ParameterModal {
    /// Returns `None` if the statement is not to be run.
    pub async fn ask(
        workspace: &WeakEntity<Workspace>,
        connection: ConnectionId,
        names: Vec<String>,
        cx: &mut AsyncWindowContext,
    ) -> Option<Vec<Parameter>> {
        let (sender, receiver) = oneshot::channel();
        workspace
            .update_in(cx, |workspace, window, cx| {
                // Opening a modal of the type that is already open would only close that one.
                if workspace.active_modal::<Self>(cx).is_some() {
                    return;
                }
                workspace.toggle_modal(window, cx, |window, cx| {
                    Self::new(connection, names, sender, window, cx)
                });
            })
            .log_err()?;
        receiver.await.ok()
    }

    fn new(
        connection: ConnectionId,
        names: Vec<String>,
        sender: oneshot::Sender<Vec<Parameter>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let rows = names
            .into_iter()
            .map(|name| {
                let (parameter_type, text) = cx
                    .try_global::<RememberedParameters>()
                    .and_then(|remembered| {
                        remembered
                            .0
                            .get(&(connection.clone(), name.clone()))
                            .cloned()
                    })
                    .unwrap_or_default();
                let editor = cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_use_modal_editing(false);
                    editor.set_text(text, window, cx);
                    editor.select_all(&editor::actions::SelectAll, window, cx);
                    editor
                });
                ParameterRow {
                    name,
                    parameter_type,
                    editor,
                }
            })
            .collect();
        let focus_handle = cx.focus_handle();
        let focus_subscription = cx.on_focus(&focus_handle, window, |this, window, cx| {
            if let Some(row) = this.rows.first() {
                row.editor.focus_handle(cx).focus(window, cx);
            }
        });
        Self {
            connection,
            rows,
            error: None,
            focus_handle,
            sender: Some(sender),
            _focus_subscription: focus_subscription,
        }
    }

    fn focused_row(&self, window: &Window, cx: &App) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| row.editor.focus_handle(cx).is_focused(window))
    }

    fn focus_row(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.rows.len();
        let step = if forward { 1 } else { count.saturating_sub(1) };
        let next = self
            .focused_row(window, cx)
            .map_or(0, |row| (row + step) % count.max(1));
        if let Some(row) = self.rows.get(next) {
            row.editor.focus_handle(cx).focus(window, cx);
        }
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_row(true, window, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_row(false, window, cx);
    }

    fn step_type(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let count = ParameterType::ALL.len();
        let step = if forward { 1 } else { count - 1 };
        let Some(row) = self.focused_row(window, cx) else {
            return;
        };
        let Some(row) = self.rows.get_mut(row) else {
            return;
        };
        let current = ParameterType::ALL
            .iter()
            .position(|parameter_type| *parameter_type == row.parameter_type)
            .unwrap_or(0);
        if let Some(parameter_type) = ParameterType::ALL.get((current + step) % count) {
            row.parameter_type = *parameter_type;
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        let mut parameters = Vec::with_capacity(self.rows.len());
        let mut entered = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            let text = row.editor.read(cx).text(cx);
            match ParameterValue::parse(row.parameter_type, &text) {
                Ok(value) => parameters.push(Parameter {
                    name: row.name.clone(),
                    value,
                }),
                Err(error) => {
                    self.error = Some(format!(":{}: {error}", row.name).into());
                    cx.notify();
                    return;
                }
            }
            entered.push((row.name.clone(), (row.parameter_type, text)));
        }
        let remembered = cx.default_global::<RememberedParameters>();
        for (name, value) in entered {
            remembered.0.insert((self.connection.clone(), name), value);
        }
        if let Some(sender) = self.sender.take()
            && sender.send(parameters).is_err()
        {
            log::debug!("the statement was abandoned before its values were entered");
        }
        cx.emit(DismissEvent);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    #[cfg(test)]
    pub(crate) fn names_and_types(&self) -> Vec<(String, ParameterType)> {
        self.rows
            .iter()
            .map(|row| (row.name.clone(), row.parameter_type))
            .collect()
    }

    fn render_row(&self, index: usize, row: &ParameterRow, cx: &mut Context<Self>) -> Div {
        let is_null = row.parameter_type == ParameterType::Null;
        h_flex()
            .gap_2()
            .child(
                div()
                    .w(rems(10.))
                    .child(Label::new(format!(":{}", row.name))),
            )
            .child(
                div()
                    .flex_1()
                    .px_1()
                    .border_1()
                    .rounded_sm()
                    .border_color(cx.theme().colors().border)
                    .when(is_null, |this| this.opacity(0.4))
                    .child(row.editor.clone()),
            )
            .children(ParameterType::ALL.into_iter().map(|parameter_type| {
                Button::new(
                    SharedString::from(format!("type-{index}-{}", parameter_type.label())),
                    parameter_type.label(),
                )
                .label_size(LabelSize::Small)
                .toggle_state(row.parameter_type == parameter_type)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(row) = this.rows.get_mut(index) {
                        row.parameter_type = parameter_type;
                        cx.notify();
                    }
                }))
            }))
    }
}

impl EventEmitter<DismissEvent> for ParameterModal {}

impl Focusable for ParameterModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for ParameterModal {}

impl Render for ParameterModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| self.render_row(index, row, cx))
            .collect::<Vec<_>>();
        v_flex()
            .key_context("DatabaseParameters")
            .track_focus(&self.focus_handle)
            .elevation_3(cx)
            .w(rems(48.))
            .p_2()
            .gap_2()
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                this.step_type(false, window, cx);
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                this.step_type(true, window, cx);
            }))
            .child(Label::new("Parameters"))
            .child(
                v_flex()
                    .id("parameter-rows")
                    .max_h(rems(24.))
                    .overflow_y_scroll()
                    .gap_1()
                    .children(rows),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
            })
            .child(
                Label::new("enter runs, tab moves between values, up and down change the type")
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
    }
}
