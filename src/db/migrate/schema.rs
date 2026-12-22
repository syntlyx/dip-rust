//! Schema types that both servers are read into.

/// A foreign key, read from either server.
#[derive(Debug, PartialEq)]
pub(super) struct ForeignKey {
    pub(super) name: String,
    pub(super) columns: Vec<String>,
    pub(super) ref_table: String,
    pub(super) ref_columns: Vec<String>,
    /// As MySQL's `UPDATE_RULE` / `DELETE_RULE` spell them: CASCADE,
    /// SET NULL, SET DEFAULT, RESTRICT or NO ACTION. PostgreSQL's one-letter
    /// codes are translated on the way in (`pg_fk_rule`).
    pub(super) on_update: String,
    pub(super) on_delete: String,
}

/// A single column of a foreign key: one row of MySQL's `KEY_COLUMN_USAGE`,
/// or of the `pg_constraint` query in `pg_get_fks`.
pub(super) struct FkColumn {
    pub(super) constraint: String,
    pub(super) column: String,
    pub(super) ref_table: String,
    pub(super) ref_column: String,
    pub(super) on_update: String,
    pub(super) on_delete: String,
}

/// `KEY_COLUMN_USAGE` has one row per column, so a key over two columns comes
/// as two rows with one name. Taken row by row they became two single-column
/// constraints, neither of which is the key. `rows` come in key order.
pub(super) fn group_fk_columns(rows: impl Iterator<Item = FkColumn>) -> Vec<ForeignKey> {
    let mut fks: Vec<ForeignKey> = vec![];
    for row in rows {
        match fks.iter_mut().find(|fk| fk.name == row.constraint) {
            Some(fk) => {
                fk.columns.push(row.column);
                fk.ref_columns.push(row.ref_column);
            }
            None => fks.push(ForeignKey {
                name: row.constraint,
                columns: vec![row.column],
                ref_table: row.ref_table,
                ref_columns: vec![row.ref_column],
                on_update: row.on_update,
                on_delete: row.on_delete,
            }),
        }
    }
    fks
}
