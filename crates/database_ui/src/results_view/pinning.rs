//! Keeps one set of results per connection, to compare others with.

use std::sync::Arc;

use collections::HashMap;
use gpui::{App, AppContext as _, Context, EntityId, Global, WeakEntity, Window};
use util::ResultExt as _;
use workspace::item::ItemEvent;

use super::ResultsView;
use crate::{
    CompareWithPinned, PinResults, comparison::Snapshot, comparison_view::ComparisonView,
    connection_store::ConnectionId,
};

struct Pinned {
    results: WeakEntity<ResultsView>,
    /// The rows as they were when pinned.
    snapshot: Arc<Snapshot>,
}

#[derive(Default)]
struct PinnedResults(HashMap<ConnectionId, Pinned>);

impl Global for PinnedResults {}

impl ResultsView {
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            columns: self.columns.clone(),
            rows: self.rows.clone(),
            key: self.primary_key.clone(),
            is_partial: self.truncated,
        }
    }

    /// Whether the tab `id` is the pinned one of this connection.
    pub(super) fn is_pinned(&self, id: EntityId, cx: &App) -> bool {
        cx.try_global::<PinnedResults>().is_some_and(|pinned| {
            pinned
                .0
                .get(&self.connection.id)
                .is_some_and(|pinned| pinned.results.entity_id() == id)
        })
    }

    pub(super) fn pin_results(&mut self, _: &PinResults, _: &mut Window, cx: &mut Context<Self>) {
        let connection = self.connection.id.clone();
        if self.is_pinned(cx.entity_id(), cx) {
            cx.default_global::<PinnedResults>().0.remove(&connection);
            self.report("Unpinned", cx);
        } else {
            let pinned = Pinned {
                results: cx.weak_entity(),
                snapshot: Arc::new(self.snapshot()),
            };
            let previous = cx
                .default_global::<PinnedResults>()
                .0
                .insert(connection, pinned);
            if let Some(previous) = previous.and_then(|previous| previous.results.upgrade()) {
                previous.update(cx, |_, cx| {
                    cx.emit(ItemEvent::UpdateTab);
                    cx.notify();
                });
            }
            self.report("Pinned these results", cx);
        }
        cx.emit(ItemEvent::UpdateTab);
    }

    pub(super) fn compare_with_pinned(
        &mut self,
        _: &CompareWithPinned,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pinned) = cx
            .try_global::<PinnedResults>()
            .and_then(|pinned| pinned.0.get(&self.connection.id))
            .map(|pinned| pinned.snapshot.clone())
        else {
            self.report("Pin results of this connection first", cx);
            return;
        };
        let active = self.snapshot();
        let connection = self.connection.id.clone();
        let color = self.connection.safeguards.color;
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    let view = cx.new(|cx| {
                        ComparisonView::new(connection, color, pinned, active, window, cx)
                    });
                    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
                })
                .log_err();
        });
    }
}
