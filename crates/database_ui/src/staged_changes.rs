//! Changes to the rows of a query result that have not been written to the database.
//!
//! Rows are addressed by data index: the rows of the result come first, and staged inserts
//! follow them in the order they were added.

use std::collections::{BTreeMap, BTreeSet};

use database_client::{DocumentId, RowChange};

/// The value of a cell. `None` is a database null.
pub type Value = Option<String>;

/// The cells that were set in a new row. The others get the database's default.
pub type InsertedValues = BTreeMap<usize, Value>;

/// Inserted rows move when an earlier one is removed, so history refers to them by id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowId {
    Existing(usize),
    Inserted(u64),
}

#[derive(Debug)]
struct InsertedRow {
    id: u64,
    values: InsertedValues,
}

#[derive(Debug)]
enum Operation {
    /// `None` returns the cell to how the result or an empty new row has it.
    SetCell {
        row: RowId,
        column: usize,
        value: Option<Value>,
    },
    SetDeleted {
        row: usize,
        is_deleted: bool,
    },
    AddInsert {
        position: usize,
        row: InsertedRow,
    },
    RemoveInsert {
        id: u64,
    },
}

#[derive(Debug, Default)]
pub struct StagedChanges {
    existing_rows: usize,
    edits: BTreeMap<usize, BTreeMap<usize, Value>>,
    deleted: BTreeSet<usize>,
    inserted: Vec<InsertedRow>,
    next_insert_id: u64,
    /// Each step holds the operations that revert it, in the order to perform them.
    undo_steps: Vec<Vec<Operation>>,
    redo_steps: Vec<Vec<Operation>>,
}

impl StagedChanges {
    pub fn new(existing_rows: usize) -> Self {
        Self {
            existing_rows,
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.edits.is_empty() && self.deleted.is_empty() && self.inserted.is_empty()
    }

    /// The number of rows that saving would update, delete or insert.
    pub fn change_count(&self) -> usize {
        let updated = self
            .edits
            .keys()
            .filter(|row| !self.deleted.contains(row))
            .count();
        updated + self.deleted.len() + self.inserted.len()
    }

    pub fn is_deleted(&self, row: usize) -> bool {
        self.deleted.contains(&row)
    }

    pub fn is_inserted(&self, row: usize) -> bool {
        row >= self.existing_rows && row - self.existing_rows < self.inserted.len()
    }

    /// The staged value of a cell, if it has one.
    pub fn value(&self, row: usize, column: usize) -> Option<&Value> {
        match self.row_id(row)? {
            RowId::Existing(row) => self.edits.get(&row)?.get(&column),
            RowId::Inserted(_) => self
                .inserted
                .get(row - self.existing_rows)?
                .values
                .get(&column),
        }
    }

    pub fn edited_cells(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.edits
            .iter()
            .flat_map(|(row, cells)| cells.keys().map(|column| (*row, *column)))
    }

    pub fn deleted_rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.deleted.iter().copied()
    }

    pub fn inserted_rows(&self) -> impl Iterator<Item = &InsertedValues> {
        self.inserted.iter().map(|row| &row.values)
    }

    /// Stages values as one step and returns whether that changed anything. A value of `None`
    /// returns the cell to how the result or an empty new row has it. `original` is what the
    /// result holds, or `None` for a new row.
    pub fn set_cells<'a>(
        &mut self,
        cells: impl IntoIterator<Item = (usize, usize, Option<Value>, Option<&'a Value>)>,
    ) -> bool {
        let operations = cells
            .into_iter()
            .filter_map(|(row, column, value, original)| {
                let id = self.row_id(row)?;
                let value = value.filter(|value| original != Some(value));
                (self.value(row, column) != value.as_ref()).then_some(Operation::SetCell {
                    row: id,
                    column,
                    value,
                })
            })
            .collect();
        self.apply(operations)
    }

    #[cfg(test)]
    fn set_cell(&mut self, row: usize, column: usize, value: Value, original: Option<&Value>) {
        self.set_cells([(row, column, Some(value), original)]);
    }

    /// Stages a new row and returns its data index.
    pub fn insert(&mut self, values: InsertedValues) -> usize {
        self.insert_rows(vec![values])
    }

    /// Stages new rows as one step and returns the data index of the first.
    pub fn insert_rows(&mut self, rows: Vec<InsertedValues>) -> usize {
        let first = self.inserted.len();
        let operations = rows
            .into_iter()
            .enumerate()
            .map(|(offset, values)| {
                let id = self.next_insert_id;
                self.next_insert_id += 1;
                Operation::AddInsert {
                    position: first + offset,
                    row: InsertedRow { id, values },
                }
            })
            .collect();
        self.apply(operations);
        self.existing_rows + first
    }

    /// Makes the last step part of the one before it.
    pub fn merge_last_steps(&mut self) {
        let Some(mut last) = self.undo_steps.pop() else {
            return;
        };
        match self.undo_steps.pop() {
            Some(previous) => {
                last.extend(previous);
                self.undo_steps.push(last);
            }
            None => self.undo_steps.push(last),
        }
    }

    /// Deletes the rows, dropping those that are new. If all of them are already staged for
    /// deletion, they are restored instead.
    pub fn toggle_deleted(&mut self, rows: &[usize]) {
        let is_restore = rows.iter().all(|row| self.is_deleted(*row));
        let operations = rows
            .iter()
            .filter_map(|row| match self.row_id(*row)? {
                RowId::Existing(row) => {
                    (self.is_deleted(row) == is_restore).then_some(Operation::SetDeleted {
                        row,
                        is_deleted: !is_restore,
                    })
                }
                RowId::Inserted(id) => Some(Operation::RemoveInsert { id }),
            })
            .collect::<Vec<_>>();
        self.apply(operations);
    }

    /// Reverts the last staged change. Returns whether there was one.
    pub fn undo(&mut self) -> bool {
        let Some(step) = self.undo_steps.pop() else {
            return false;
        };
        let inverse = self.perform(step);
        self.redo_steps.push(inverse);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(step) = self.redo_steps.pop() else {
            return false;
        };
        let inverse = self.perform(step);
        self.undo_steps.push(inverse);
        true
    }

    /// The changes to save, each with the data index of its row. `original_row` returns a row
    /// as the result holds it.
    pub fn row_changes(
        &self,
        original_row: impl Fn(usize) -> (Vec<Value>, Option<DocumentId>),
    ) -> Vec<(usize, RowChange)> {
        let deletes = self.deleted.iter().map(|&index| {
            let (row, document_id) = original_row(index);
            (index, RowChange::Delete { row, document_id })
        });
        let updates = self
            .edits
            .iter()
            .filter(|(index, _)| !self.deleted.contains(index))
            .map(|(&index, cells)| {
                let (row, document_id) = original_row(index);
                let values = cells
                    .iter()
                    .map(|(column, value)| (*column, value.clone()))
                    .collect();
                let change = RowChange::Update {
                    row,
                    document_id,
                    values,
                };
                (index, change)
            });
        let inserts = self
            .inserted
            .iter()
            .enumerate()
            .map(|(position, inserted)| {
                let values = inserted
                    .values
                    .iter()
                    .map(|(column, value)| (*column, value.clone()))
                    .collect();
                (self.existing_rows + position, RowChange::Insert { values })
            });
        deletes.chain(updates).chain(inserts).collect()
    }

    fn row_id(&self, row: usize) -> Option<RowId> {
        if row < self.existing_rows {
            Some(RowId::Existing(row))
        } else {
            self.inserted
                .get(row - self.existing_rows)
                .map(|inserted| RowId::Inserted(inserted.id))
        }
    }

    fn apply(&mut self, operations: Vec<Operation>) -> bool {
        if operations.is_empty() {
            return false;
        }
        let inverse = self.perform(operations);
        self.undo_steps.push(inverse);
        self.redo_steps.clear();
        true
    }

    /// Performs the operations and returns those that revert them.
    fn perform(&mut self, operations: Vec<Operation>) -> Vec<Operation> {
        let mut inverse = operations
            .into_iter()
            .filter_map(|operation| self.perform_one(operation))
            .collect::<Vec<_>>();
        inverse.reverse();
        inverse
    }

    fn perform_one(&mut self, operation: Operation) -> Option<Operation> {
        match operation {
            Operation::SetCell { row, column, value } => {
                let previous = match row {
                    RowId::Existing(index) => {
                        let cells = self.edits.entry(index).or_default();
                        let previous = match value {
                            Some(value) => cells.insert(column, value),
                            None => cells.remove(&column),
                        };
                        if cells.is_empty() {
                            self.edits.remove(&index);
                        }
                        previous
                    }
                    RowId::Inserted(id) => {
                        let inserted = self.inserted.iter_mut().find(|row| row.id == id)?;
                        match value {
                            Some(value) => inserted.values.insert(column, value),
                            None => inserted.values.remove(&column),
                        }
                    }
                };
                Some(Operation::SetCell {
                    row,
                    column,
                    value: previous,
                })
            }
            Operation::SetDeleted { row, is_deleted } => {
                if is_deleted {
                    self.deleted.insert(row);
                } else {
                    self.deleted.remove(&row);
                }
                Some(Operation::SetDeleted {
                    row,
                    is_deleted: !is_deleted,
                })
            }
            Operation::AddInsert { position, row } => {
                let id = row.id;
                self.inserted.insert(position.min(self.inserted.len()), row);
                Some(Operation::RemoveInsert { id })
            }
            Operation::RemoveInsert { id } => {
                let position = self.inserted.iter().position(|row| row.id == id)?;
                let row = self.inserted.remove(position);
                Some(Operation::AddInsert { position, row })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Value {
        Some(text.to_string())
    }

    fn changes(staged: &StagedChanges) -> Vec<(usize, RowChange)> {
        staged.row_changes(|row| (vec![Some(row.to_string())], None))
    }

    #[test]
    fn test_setting_the_original_value_unstages_a_cell() {
        let mut staged = StagedChanges::new(2);
        staged.set_cell(0, 1, text("b"), Some(&text("a")));
        assert_eq!(staged.value(0, 1), Some(&text("b")));
        assert_eq!(staged.change_count(), 1);

        staged.set_cell(0, 1, text("a"), Some(&text("a")));
        assert!(staged.is_empty());
        assert!(staged.undo());
        assert_eq!(staged.value(0, 1), Some(&text("b")));

        staged.set_cell(1, 0, None, Some(&None));
        assert_eq!(staged.change_count(), 1);
    }

    #[test]
    fn test_undo_and_redo() {
        let mut staged = StagedChanges::new(2);
        staged.set_cell(0, 0, text("first"), Some(&None));
        staged.set_cell(0, 0, text("second"), Some(&None));
        let inserted = staged.insert(InsertedValues::new());
        assert_eq!(inserted, 2);
        staged.set_cell(inserted, 1, None, None);
        staged.toggle_deleted(&[1]);
        assert_eq!(staged.change_count(), 3);

        assert!(staged.undo());
        assert!(!staged.is_deleted(1));
        assert!(staged.undo());
        assert_eq!(staged.value(inserted, 1), None);
        assert!(staged.undo());
        assert!(!staged.is_inserted(inserted));
        assert!(staged.undo());
        assert_eq!(staged.value(0, 0), Some(&text("first")));
        assert!(staged.undo());
        assert!(staged.is_empty());
        assert!(!staged.undo());

        while staged.redo() {}
        assert!(staged.is_deleted(1));
        assert_eq!(staged.value(0, 0), Some(&text("second")));
        assert_eq!(staged.value(inserted, 1), Some(&None));

        staged.undo();
        staged.set_cell(0, 0, text("third"), Some(&None));
        assert!(!staged.redo());
    }

    #[test]
    fn test_removing_an_inserted_row_keeps_history_on_the_right_row() {
        let mut staged = StagedChanges::new(1);
        let first = staged.insert(InsertedValues::from([(0, text("first"))]));
        let second = staged.insert(InsertedValues::from([(0, text("second"))]));
        staged.set_cell(second, 0, text("changed"), None);

        staged.toggle_deleted(&[first]);
        assert_eq!(staged.value(first, 0), Some(&text("changed")));
        assert!(!staged.is_inserted(second));

        staged.undo();
        assert_eq!(staged.value(first, 0), Some(&text("first")));
        staged.undo();
        assert_eq!(staged.value(second, 0), Some(&text("second")));

        staged.toggle_deleted(&[first, second]);
        assert!(staged.is_empty());
        staged.undo();
        assert_eq!(
            staged.inserted_rows().collect::<Vec<_>>(),
            [
                &InsertedValues::from([(0, text("first"))]),
                &InsertedValues::from([(0, text("second"))]),
            ]
        );
    }

    #[test]
    fn test_toggling_deletion() {
        let mut staged = StagedChanges::new(3);
        staged.toggle_deleted(&[0]);
        staged.toggle_deleted(&[0, 1]);
        assert_eq!(staged.deleted_rows().collect::<Vec<_>>(), [0, 1]);
        staged.toggle_deleted(&[0, 1]);
        assert!(staged.is_empty());
        staged.undo();
        assert_eq!(staged.deleted_rows().collect::<Vec<_>>(), [0, 1]);
    }

    #[test]
    fn test_row_changes() {
        let mut staged = StagedChanges::new(3);
        staged.set_cell(2, 0, text("x"), Some(&text("2")));
        staged.set_cell(1, 0, text("y"), Some(&text("1")));
        staged.toggle_deleted(&[1]);
        staged.insert(InsertedValues::new());
        assert_eq!(staged.change_count(), 3);
        assert_eq!(
            changes(&staged),
            [
                (
                    1,
                    RowChange::Delete {
                        row: vec![text("1")],
                        document_id: None
                    }
                ),
                (
                    2,
                    RowChange::Update {
                        row: vec![text("2")],
                        document_id: None,
                        values: vec![(0, text("x"))]
                    }
                ),
                (3, RowChange::Insert { values: Vec::new() }),
            ]
        );
    }

    #[test]
    fn test_commands_are_one_step() {
        let mut staged = StagedChanges::new(1);
        let row = staged.insert_rows(vec![InsertedValues::new(), InsertedValues::new()]);
        assert_eq!(row, 1);
        assert!(staged.set_cells([(2, 0, Some(text("a")), None)]));
        staged.merge_last_steps();
        assert!(!staged.set_cells([(2, 0, Some(text("a")), None)]));
        assert!(staged.undo());
        assert!(staged.is_empty());
        assert!(staged.redo());
        assert_eq!(staged.inserted_rows().count(), 2);
        assert_eq!(staged.value(2, 0), Some(&text("a")));
        assert!(staged.set_cells([(2, 0, None, None)]));
        assert_eq!(staged.value(2, 0), None);
    }
}
