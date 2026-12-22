//! Marks connections and asks before statements that could do damage.

use database_client::{ConnectionColor, DatabaseKind, is_write, risky_operation};
use gpui::{App, Div};
use ui::prelude::*;

use crate::connection_store::connection_color;

/// How a connection asks to be marked and protected.
#[derive(Clone, Copy, Debug, Default)]
pub struct Safeguards {
    pub color: Option<ConnectionColor>,
    pub confirm_writes: bool,
}

/// Why running `statement` needs to be confirmed, if it does.
pub fn confirmation_reason(
    kind: DatabaseKind,
    read_only: bool,
    confirm_writes: bool,
    statement: &str,
) -> Option<String> {
    if read_only {
        return None;
    }
    risky_operation(kind, statement)
        .map(|risk| format!("Risk: {risk}"))
        .or_else(|| {
            (confirm_writes && is_write(kind, statement))
                .then(|| "This statement may change data.".to_string())
        })
}

pub fn color_stripe(color: Option<ConnectionColor>, cx: &App) -> Option<Div> {
    let color = connection_color(color?, cx);
    Some(div().flex_none().w_1().h_4().bg(color))
}

pub fn tab_icon(name: IconName, color: Option<ConnectionColor>, cx: &App) -> Icon {
    let icon = Icon::new(name);
    match color {
        Some(color) => icon.color(Color::Custom(connection_color(color, cx))),
        None => icon,
    }
}
