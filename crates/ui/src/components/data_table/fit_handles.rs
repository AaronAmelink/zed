use std::rc::Rc;

use gpui::{AppContext as _, Entity, MouseButton, ScrollHandle};

use super::ResizableColumnsState;
use crate::{
    ActiveTheme as _, AnyElement, App, Context, DraggedColumn, FluentBuilder as _,
    InteractiveElement, IntoElement, ParentElement, Pixels, StatefulInteractiveElement, Styled,
    Window, div, px,
};

const HIGHLIGHT_WIDTH: Pixels = px(2.);

/// The part of the table that a set of handles covers.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum HandleRegion {
    Header,
    Body,
}

impl HandleRegion {
    fn grab_half_width(self) -> Pixels {
        match self {
            HandleRegion::Header => px(10.),
            HandleRegion::Body => px(4.),
        }
    }

    fn name(self) -> &'static str {
        match self {
            HandleRegion::Header => "header",
            HandleRegion::Body => "body",
        }
    }
}

pub(super) type FitColumnCallback = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// Dividers that resize on drag and fit their column on double-click, highlighted over the whole
/// height of the table.
pub(super) fn render_fit_handles(
    columns_state: &Entity<ResizableColumnsState>,
    pinned_cols: usize,
    h_scroll_handle: Option<&ScrollHandle>,
    region: HandleRegion,
    on_fit: &FitColumnCallback,
    window: &Window,
    cx: &App,
) -> AnyElement {
    let state = columns_state.read(cx);
    let rem_size = window.rem_size();
    let columns = state.cols();
    let pinned_cols = pinned_cols.min(columns);
    let pinned_width = state.pinned_width(pinned_cols, rem_size);
    let half_width = region.grab_half_width();
    let dragged = state.dragged_divider.filter(|_| cx.has_active_drag());
    let hovered = state.hovered_divider.map(|(column, _)| column);

    let handles = (pinned_cols..columns)
        .filter(|&column| state.resize_behavior()[column].is_resizable())
        .map(|column| {
            let edge = state.pinned_width(column + 1, rem_size) - pinned_width;
            let is_highlighted = dragged.or(hovered) == Some(column);
            // Half of the last divider would be clipped.
            let line_offset = if column + 1 == columns {
                half_width - HIGHLIGHT_WIDTH
            } else {
                half_width - HIGHLIGHT_WIDTH / 2.
            };
            div()
                .id(("column-fit-handle", column))
                .debug_selector(move || format!("column-divider-{}-{column}", region.name()))
                .absolute()
                .top_0()
                .h_full()
                .left(edge - half_width)
                .w(half_width * 2.)
                .cursor_col_resize()
                .block_mouse_except_scroll()
                .on_hover({
                    let columns_state = columns_state.clone();
                    move |&is_hovered, window, cx| {
                        columns_state.update(cx, |state, cx| {
                            if is_hovered {
                                state.hovered_divider = Some((column, region.name()));
                            } else if state.hovered_divider == Some((column, region.name())) {
                                state.hovered_divider = None;
                            }
                            cx.notify();
                        });
                        window.refresh();
                    }
                })
                .on_drag(
                    DraggedColumn {
                        col_idx: column,
                        state_id: columns_state.entity_id(),
                    },
                    {
                        let columns_state = columns_state.clone();
                        move |_, offset, window, cx| {
                            columns_state.update(cx, |state, cx| {
                                state.width_at_drag_start =
                                    state.scrollable_width(0, window.rem_size());
                                state.dragged_divider = Some(column);
                                // The offset is measured after the pointer has already moved.
                                let moved = window.mouse_position().x - state.pressed_at;
                                state.grab_offset = offset.x - moved - half_width;
                                cx.notify();
                            });
                            cx.new(|_: &mut Context<gpui::Empty>| gpui::Empty)
                        }
                    },
                )
                .on_mouse_down(MouseButton::Left, {
                    let columns_state = columns_state.clone();
                    move |event, _, cx| {
                        columns_state.update(cx, |state, _| state.pressed_at = event.position.x);
                    }
                })
                .on_mouse_up(MouseButton::Left, end_drag(columns_state.clone()))
                .on_mouse_up_out(MouseButton::Left, end_drag(columns_state.clone()))
                .on_click({
                    let on_fit = on_fit.clone();
                    move |event, window, cx| {
                        if event.click_count() >= 2 {
                            on_fit(column, window, cx);
                        }
                        cx.stop_propagation();
                    }
                })
                .when(is_highlighted, |handle| {
                    handle.child(
                        div()
                            .debug_selector(move || {
                                format!("column-highlight-{}-{column}", region.name())
                            })
                            .absolute()
                            .top_0()
                            .h_full()
                            .left(line_offset)
                            .w(HIGHLIGHT_WIDTH)
                            .bg(cx.theme().colors().text_accent),
                    )
                })
        })
        .collect::<Vec<_>>();

    let inner = div()
        .relative()
        .w(state.scrollable_width(pinned_cols, rem_size) + state.drag_slack(rem_size))
        .h_full()
        .children(handles);

    div()
        .id(("column-fit-handles", region as usize))
        .absolute()
        .top_0()
        .bottom_0()
        .left(pinned_width)
        .right_0()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .child(inner)
        .when_some(h_scroll_handle, |overlay, handle| {
            overlay.track_scroll(handle)
        })
        .into_any_element()
}

fn end_drag<E>(
    columns_state: Entity<ResizableColumnsState>,
) -> impl Fn(&E, &mut Window, &mut App) + 'static {
    move |_, _, cx| {
        columns_state.update(cx, |state, cx| {
            if state.dragged_divider.take().is_some() {
                cx.notify();
            }
        });
    }
}
