//! Tells how the rows of one result differ from those of another.

use std::collections::{HashSet, VecDeque};

use collections::HashMap;
use gpui::SharedString;

type Row = Vec<Option<SharedString>>;

/// The loaded rows of a result.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
    /// The columns of the primary key, or none if the result doesn't have it.
    pub key: Vec<usize>,
    /// Set if the result has rows that weren't loaded.
    pub is_partial: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowState {
    Added,
    Removed,
    Changed,
    Unchanged,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ComparedRow {
    pub state: RowState,
    pub cells: Vec<SharedString>,
    /// The columns whose values differ, which show both of them.
    pub changed: Vec<usize>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Comparison {
    /// The columns that both results have.
    pub columns: Vec<String>,
    pub rows: Vec<ComparedRow>,
    pub only_pinned: Vec<String>,
    pub only_active: Vec<String>,
    pub is_partial: bool,
}

impl Comparison {
    fn count(&self, state: RowState) -> usize {
        self.rows.iter().filter(|row| row.state == state).count()
    }

    pub fn summary(&self) -> String {
        let mut parts = vec![
            format!("{} added", self.count(RowState::Added)),
            format!("{} removed", self.count(RowState::Removed)),
            format!("{} changed", self.count(RowState::Changed)),
            format!("{} unchanged", self.count(RowState::Unchanged)),
        ];
        if self.columns.is_empty() {
            parts = vec!["no columns in common".to_string()];
        }
        if !self.only_pinned.is_empty() {
            parts.push(format!("only pinned has {}", self.only_pinned.join(", ")));
        }
        if !self.only_active.is_empty() {
            parts.push(format!("only active has {}", self.only_active.join(", ")));
        }
        if self.is_partial {
            parts.push("only the loaded rows were compared".to_string());
        }
        parts.join(" · ")
    }
}

/// The columns of both results with the same name, repeated names being matched in order.
fn common_columns(pinned: &Snapshot, active: &Snapshot) -> Vec<(usize, usize)> {
    let mut taken = HashSet::new();
    active
        .columns
        .iter()
        .enumerate()
        .filter_map(|(active_index, name)| {
            let pinned_index = pinned
                .columns
                .iter()
                .enumerate()
                .position(|(index, pinned)| pinned == name && !taken.contains(&index))?;
            taken.insert(pinned_index);
            Some((pinned_index, active_index))
        })
        .collect()
}

fn values<'row>(
    row: &'row Row,
    columns: impl Iterator<Item = usize> + 'row,
) -> Vec<Option<&'row SharedString>> {
    columns
        .map(|column| row.get(column).and_then(Option::as_ref))
        .collect()
}

/// The positions in `common` of the primary key, if both results have the same one.
fn shared_key(
    pinned: &Snapshot,
    active: &Snapshot,
    common: &[(usize, usize)],
) -> Option<Vec<usize>> {
    if active.key.is_empty() || active.key.len() != pinned.key.len() {
        return None;
    }
    active
        .key
        .iter()
        .map(|&key_column| {
            common.iter().position(|&(pinned_index, active_index)| {
                active_index == key_column && pinned.key.contains(&pinned_index)
            })
        })
        .collect()
}

/// The row of each key, or `None` if a key has a null or belongs to two rows.
fn rows_by_key<'row>(
    rows: &'row [Row],
    columns: &[usize],
) -> Option<HashMap<Vec<&'row SharedString>, usize>> {
    let mut by_key = HashMap::default();
    for (index, row) in rows.iter().enumerate() {
        let key = columns
            .iter()
            .map(|&column| row.get(column)?.as_ref())
            .collect::<Option<Vec<_>>>()?;
        if by_key.insert(key, index).is_some() {
            return None;
        }
    }
    Some(by_key)
}

/// For every active row the pinned row that it is, matched by primary key.
fn matches_by_key(
    pinned: &Snapshot,
    active: &Snapshot,
    common: &[(usize, usize)],
) -> Option<Vec<Option<usize>>> {
    let key = shared_key(pinned, active, common)?;
    let key_columns = key
        .iter()
        .filter_map(|&position| common.get(position).copied())
        .collect::<Vec<_>>();
    let pinned_columns = key_columns.iter().map(|pair| pair.0).collect::<Vec<_>>();
    let active_columns = key_columns.iter().map(|pair| pair.1).collect::<Vec<_>>();
    let pinned_rows = rows_by_key(&pinned.rows, &pinned_columns)?;
    rows_by_key(&active.rows, &active_columns)?;
    Some(
        active
            .rows
            .iter()
            .map(|row| {
                let key = active_columns
                    .iter()
                    .map(|&column| row.get(column)?.as_ref())
                    .collect::<Option<Vec<_>>>()?;
                pinned_rows.get(&key).copied()
            })
            .collect(),
    )
}

/// For every active row an equal pinned row that no other one has taken.
fn matches_by_row(
    pinned: &Snapshot,
    active: &Snapshot,
    common: &[(usize, usize)],
) -> Vec<Option<usize>> {
    let mut unmatched: HashMap<_, VecDeque<usize>> = HashMap::default();
    for (index, row) in pinned.rows.iter().enumerate() {
        unmatched
            .entry(values(row, common.iter().map(|pair| pair.0)))
            .or_default()
            .push_back(index);
    }
    active
        .rows
        .iter()
        .map(|row| {
            unmatched
                .get_mut(&values(row, common.iter().map(|pair| pair.1)))?
                .pop_front()
        })
        .collect()
}

fn shown(value: Option<&SharedString>) -> SharedString {
    value.cloned().unwrap_or_else(|| "NULL".into())
}

/// The active rows in their order, followed by those that only the pinned result has.
pub fn compare(pinned: &Snapshot, active: &Snapshot) -> Comparison {
    let common = common_columns(pinned, active);
    let names_without = |columns: &[String], shared: HashSet<usize>| {
        columns
            .iter()
            .enumerate()
            .filter(|(index, _)| !shared.contains(index))
            .map(|(_, name)| name.clone())
            .collect::<Vec<_>>()
    };
    let mut comparison = Comparison {
        columns: common
            .iter()
            .filter_map(|&(_, index)| active.columns.get(index).cloned())
            .collect(),
        rows: Vec::new(),
        only_pinned: names_without(&pinned.columns, common.iter().map(|pair| pair.0).collect()),
        only_active: names_without(&active.columns, common.iter().map(|pair| pair.1).collect()),
        is_partial: pinned.is_partial || active.is_partial,
    };
    if common.is_empty() {
        return comparison;
    }

    let matches = matches_by_key(pinned, active, &common)
        .unwrap_or_else(|| matches_by_row(pinned, active, &common));
    let matched = matches.iter().flatten().copied().collect::<HashSet<_>>();
    for (row, pinned_index) in active.rows.iter().zip(matches) {
        let new_values = values(row, common.iter().map(|pair| pair.1));
        let compared = match pinned_index.and_then(|index| pinned.rows.get(index)) {
            Some(old_row) => {
                let old_values = values(old_row, common.iter().map(|pair| pair.0));
                let mut changed = Vec::new();
                let cells = old_values
                    .into_iter()
                    .zip(new_values)
                    .enumerate()
                    .map(|(column, (old, new))| {
                        if old == new {
                            shown(new)
                        } else {
                            changed.push(column);
                            format!("{} → {}", shown(old), shown(new)).into()
                        }
                    })
                    .collect();
                let state = if changed.is_empty() {
                    RowState::Unchanged
                } else {
                    RowState::Changed
                };
                ComparedRow {
                    state,
                    cells,
                    changed,
                }
            }
            None => ComparedRow {
                state: RowState::Added,
                cells: new_values.into_iter().map(shown).collect(),
                changed: Vec::new(),
            },
        };
        comparison.rows.push(compared);
    }
    let removed = pinned
        .rows
        .iter()
        .enumerate()
        .filter(|(index, _)| !matched.contains(index))
        .map(|(_, row)| ComparedRow {
            state: RowState::Removed,
            cells: values(row, common.iter().map(|pair| pair.0))
                .into_iter()
                .map(shown)
                .collect(),
            changed: Vec::new(),
        });
    comparison.rows.extend(removed);
    comparison
}

#[cfg(test)]
mod tests;
