use super::*;
use RowState::{Added, Changed, Removed, Unchanged};

fn snapshot(columns: &[&str], key: &[usize], rows: &[&[&str]]) -> Snapshot {
    Snapshot {
        columns: columns.iter().map(|name| name.to_string()).collect(),
        rows: rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|value| (*value != "null").then(|| SharedString::from(value.to_string())))
                    .collect()
            })
            .collect(),
        key: key.to_vec(),
        is_partial: false,
    }
}

fn rows(comparison: &Comparison) -> Vec<(RowState, String)> {
    comparison
        .rows
        .iter()
        .map(|row| (row.state, row.cells.join("|")))
        .collect()
}

fn expected(rows: &[(RowState, &str)]) -> Vec<(RowState, String)> {
    rows.iter()
        .map(|(state, cells)| (*state, cells.to_string()))
        .collect()
}

#[test]
fn test_matches_by_primary_key() {
    let pinned = snapshot(
        &["id", "name"],
        &[0],
        &[&["1", "Ada"], &["2", "Bob"], &["3", "null"]],
    );
    let active = snapshot(
        &["id", "name"],
        &[0],
        &[&["3", "Cy"], &["1", "Ada"], &["4", "Dee"]],
    );
    let comparison = compare(&pinned, &active);
    assert_eq!(
        rows(&comparison),
        expected(&[
            (Changed, "3|NULL → Cy"),
            (Unchanged, "1|Ada"),
            (Added, "4|Dee"),
            (Removed, "2|Bob"),
        ])
    );
    assert_eq!(comparison.rows[0].changed, [1]);
    assert_eq!(
        comparison.summary(),
        "1 added · 1 removed · 1 changed · 1 unchanged"
    );
}

#[test]
fn test_falls_back_to_whole_rows() {
    let cases: [(&[usize], &[usize], &[&[&str]]); 4] = [
        // No key on one side.
        (&[], &[0], &[&["1", "Eve"]]),
        (&[0], &[], &[&["1", "Eve"]]),
        // A duplicate and a null key.
        (&[0], &[0], &[&["1", "Eve"], &["1", "Eve"]]),
        (&[0], &[0], &[&["null", "Eve"]]),
    ];
    for (pinned_key, active_key, active_rows) in cases {
        let pinned = snapshot(&["id", "name"], pinned_key, &[&["1", "Ada"]]);
        let active = snapshot(&["id", "name"], active_key, active_rows);
        let comparison = compare(&pinned, &active);
        assert!(
            comparison
                .rows
                .iter()
                .all(|row| row.state == Added || row.state == Removed),
            "{comparison:?}"
        );
        assert_eq!(comparison.rows.len(), active_rows.len() + 1);
    }

    let pinned = snapshot(&["a"], &[], &[&["x"], &["x"], &["null"]]);
    let active = snapshot(&["a"], &[], &[&["x"], &["null"], &["NULL"]]);
    assert_eq!(
        rows(&compare(&pinned, &active)),
        expected(&[
            (Unchanged, "x"),
            (Unchanged, "NULL"),
            (Added, "NULL"),
            (Removed, "x"),
        ])
    );
}

#[test]
fn test_composite_keys_need_every_part() {
    let pinned = snapshot(&["a", "b", "v"], &[0, 1], &[&["1", "1", "x"]]);
    let active = snapshot(&["b", "a", "v"], &[1, 0], &[&["1", "1", "y"]]);
    assert_eq!(
        rows(&compare(&pinned, &active)),
        expected(&[(Changed, "1|1|x → y")])
    );
}

#[test]
fn test_compares_common_columns_and_names_the_others() {
    let pinned = snapshot(&["id", "old", "name"], &[0], &[&["1", "o", "Ada"]]);
    let mut active = snapshot(&["id", "name", "new"], &[0], &[&["1", "Ada", "n"]]);
    active.is_partial = true;
    let comparison = compare(&pinned, &active);
    assert_eq!(rows(&comparison), expected(&[(Unchanged, "1|Ada")]));
    assert_eq!(
        comparison.summary(),
        "0 added · 0 removed · 0 changed · 1 unchanged · only pinned has old · only active has new · \
         only the loaded rows were compared"
    );

    let unrelated = compare(&pinned, &snapshot(&["z"], &[], &[&["1"]]));
    assert!(unrelated.rows.is_empty());
    assert!(unrelated.summary().starts_with("no columns in common"));
}
