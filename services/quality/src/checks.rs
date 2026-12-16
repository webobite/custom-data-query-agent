//! Checking a batch against its pipeline's contract, with Polars expressions.
//!
//! The staged batch arrives with every column as text. For each column in the
//! contract, the text is converted to the column's type; a value that does
//! not convert is a `type(<column>)` failure, never a silent null. Then each
//! check becomes one Polars expression that is true when a row fails it.
//! A row that fails any check is rejected and keeps the list of failed
//! checks; the rest pass, typed, with only the contract's columns.
//!
//! A merge pipeline's primary key is always checked for nulls and repeats,
//! even when the contract does not list those checks, because a merge with a
//! null or repeated key cannot be applied safely.

use cdq_common::pipeline::{Check, ColumnMap, ColumnType, Contract, WriteMode, is_valid_ident};
use cdq_connectors::frames::ROW_COLUMN;
use polars::prelude::*;

/// Most rejected rows kept per batch with their values. All rejected rows
/// are still counted.
pub const MAX_KEPT_REJECTS: usize = 1000;

/// Formats tried, in order, for a timestamp column.
const TIMESTAMP_FORMATS: [&str; 3] = ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d"];
/// Text read as true or false for a boolean column (after lower-casing).
const TRUE_WORDS: [&str; 5] = ["true", "t", "yes", "y", "1"];
const FALSE_WORDS: [&str; 5] = ["false", "f", "no", "n", "0"];

/// A problem with the batch as a whole, which fails the run.
#[derive(Debug, thiserror::Error)]
pub enum BatchError {
    #[error("the file is missing columns the pipeline needs: {0}")]
    MissingColumns(String),
    #[error("column {0:?} is not a valid table column name; list the columns in the pipeline")]
    BadColumnName(String),
    #[error("could not check the batch: {0}")]
    Engine(String),
}

impl From<PolarsError> for BatchError {
    fn from(e: PolarsError) -> Self {
        Self::Engine(e.to_string().chars().take(300).collect())
    }
}

/// One rejected row, as kept in the rejects table.
#[derive(Debug, Clone, PartialEq)]
pub struct RejectedRow {
    pub source_row: i64,
    pub failed_checks: Vec<String>,
    /// The row as read, as text values.
    pub row: serde_json::Map<String, serde_json::Value>,
}

/// The result of checking one batch.
#[derive(Debug)]
pub struct Outcome {
    /// Rows that passed, typed, with the contract's columns in order.
    pub passed: DataFrame,
    pub rows_read: usize,
    pub rows_rejected: usize,
    /// Every check run, with how many rows failed it, in order.
    pub check_counts: Vec<(String, u64)>,
    /// The first [`MAX_KEPT_REJECTS`] rejected rows.
    pub rejects: Vec<RejectedRow>,
}

impl Outcome {
    /// Share of rows rejected (0 for an empty batch).
    pub fn reject_fraction(&self) -> f64 {
        if self.rows_read == 0 {
            0.0
        } else {
            self.rows_rejected as f64 / self.rows_read as f64
        }
    }

    /// A short summary such as `3 of 20 rows failed checks: not_null(id) 2, type(hours) 1`.
    pub fn summary(&self) -> String {
        let failing: Vec<String> = self
            .check_counts
            .iter()
            .filter(|(_, n)| *n > 0)
            .map(|(name, n)| format!("{name} {n}"))
            .collect();
        format!(
            "{} of {} rows failed checks: {}",
            self.rows_rejected,
            self.rows_read,
            failing.join(", ")
        )
    }
}

/// Columns to load and their types: the contract's, or every column as text
/// when the contract lists none.
fn target_columns(
    raw: &DataFrame,
    contract: &Contract,
) -> Result<Vec<(String, ColumnType)>, BatchError> {
    let present: Vec<String> = raw
        .get_column_names()
        .iter()
        .map(|c| c.to_string())
        .filter(|c| c != ROW_COLUMN)
        .collect();
    if contract.columns.is_empty() {
        for c in &present {
            if !is_valid_ident(c) {
                return Err(BatchError::BadColumnName(c.clone()));
            }
        }
        return Ok(present
            .into_iter()
            .map(|c| (c, ColumnType::String))
            .collect());
    }
    let missing: Vec<&str> = contract
        .columns
        .keys()
        .filter(|c| !present.contains(c))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(BatchError::MissingColumns(missing.join(", ")));
    }
    // Keep the file's column order, then any the file lacks (none, here).
    Ok(present
        .into_iter()
        .filter_map(|c| contract.columns.get(&c).map(|t| (c, *t)))
        .collect())
}

/// Converts a text column to `ty`. Values that do not convert become null.
fn typed(name: &str, ty: ColumnType) -> Expr {
    let text = col(name)
        .cast(DataType::String)
        .str()
        .strip_chars(lit(NULL));
    let text = when(text.clone().eq(lit("")))
        .then(lit(NULL).cast(DataType::String))
        .otherwise(text);
    match ty {
        ColumnType::String => col(name).cast(DataType::String),
        ColumnType::Bigint => text.cast(DataType::Int64),
        ColumnType::Double => text.cast(DataType::Float64),
        ColumnType::Boolean => {
            let lower = text.str().to_lowercase();
            let truthy = lit(Series::new("t".into(), TRUE_WORDS)).implode(false);
            let falsy = lit(Series::new("f".into(), FALSE_WORDS)).implode(false);
            when(lower.clone().is_in(truthy, false))
                .then(lit(true))
                .when(lower.is_in(falsy, false))
                .then(lit(false))
                .otherwise(lit(NULL).cast(DataType::Boolean))
        }
        ColumnType::Date => text.str().to_date(StrptimeOptions {
            format: Some("%Y-%m-%d".into()),
            strict: false,
            exact: true,
            cache: true,
        }),
        ColumnType::Timestamp => coalesce(
            &TIMESTAMP_FORMATS
                .iter()
                .map(|f| {
                    text.clone().str().to_datetime(
                        Some(TimeUnit::Microseconds),
                        None,
                        StrptimeOptions {
                            format: Some((*f).into()),
                            strict: false,
                            exact: true,
                            cache: true,
                        },
                        lit("raise"),
                    )
                })
                .collect::<Vec<_>>(),
        ),
    }
    .alias(name)
}

/// One expression per check that is true where a row fails it.
fn failures(
    columns: &[(String, ColumnType)],
    contract: &Contract,
    write_mode: WriteMode,
    primary_key: &[String],
) -> Vec<(String, Expr)> {
    let mut out: Vec<(String, Expr)> = Vec::new();
    // Text that did not convert to the column's type.
    for (name, ty) in columns {
        if *ty != ColumnType::String {
            out.push((
                format!("type({name})"),
                col(format!("__raw_{name}"))
                    .is_not_null()
                    .and(
                        col(format!("__raw_{name}"))
                            .cast(DataType::String)
                            .str()
                            .strip_chars(lit(NULL))
                            .neq(lit("")),
                    )
                    .and(col(name.as_str()).is_null()),
            ));
        }
    }
    let mut checks = contract.checks.clone();
    if write_mode == WriteMode::Merge {
        for key in primary_key {
            let nn = Check::NotNull {
                column: key.clone(),
            };
            if !checks.contains(&nn) {
                checks.push(nn);
            }
        }
        if let [key] = primary_key {
            let u = Check::Unique {
                column: key.clone(),
            };
            if !checks.contains(&u) {
                checks.push(u);
            }
        }
    }
    for check in &checks {
        let c = col(check.column());
        let fail = match check {
            Check::NotNull { .. } => c.is_null(),
            Check::Unique { .. } => c.clone().is_not_null().and(c.is_duplicated()),
            Check::AcceptedValues { values, .. } => {
                let allowed = lit(Series::new("v".into(), values.clone())).implode(false);
                c.clone()
                    .is_not_null()
                    .and(c.cast(DataType::String).is_in(allowed, false).not())
            }
            Check::Range { min, max, .. } => {
                let v = c.cast(DataType::Float64);
                let mut fail = lit(false);
                if let Some(min) = min {
                    fail = fail.or(v.clone().lt(lit(*min)));
                }
                if let Some(max) = max {
                    fail = fail.or(v.gt(lit(*max)));
                }
                fail.fill_null(lit(false))
            }
            Check::MaxLength { max, .. } => c
                .cast(DataType::String)
                .str()
                .len_chars()
                .gt(lit(*max))
                .fill_null(lit(false)),
        };
        out.push((check.name(), fail.fill_null(lit(false))));
    }
    // A composite merge key must not repeat either.
    if write_mode == WriteMode::Merge && primary_key.len() > 1 {
        let key = concat_str(
            primary_key
                .iter()
                .map(|k| col(k.as_str()).cast(DataType::String))
                .collect::<Vec<_>>(),
            "\u{1f}",
            false,
        );
        out.push((
            format!("unique({})", primary_key.join(",")),
            key.clone().is_not_null().and(key.is_duplicated()),
        ));
    }
    out
}

/// The batch's column names, without the row-number column.
pub fn column_names(raw: &DataFrame) -> Vec<String> {
    raw.get_column_names()
        .iter()
        .map(|c| c.to_string())
        .filter(|c| c != ROW_COLUMN)
        .collect()
}

/// Renames source columns to table columns (Phase 4). A source column that
/// is missing, or whose table name is already present, is left alone.
pub fn apply_column_map(raw: &mut DataFrame, map: &ColumnMap) -> PolarsResult<()> {
    for (from, to) in map {
        let names = column_names(raw);
        if names.iter().any(|c| c == from) && !names.iter().any(|c| c == to) {
            raw.rename(from, to.as_str().into())?;
        }
    }
    Ok(())
}

/// Checks `raw` (all text, with the row-number column) against the contract.
pub fn evaluate(
    raw: &DataFrame,
    contract: &Contract,
    write_mode: WriteMode,
    primary_key: &[String],
) -> Result<Outcome, BatchError> {
    let columns = target_columns(raw, contract)?;
    let failures = failures(&columns, contract, write_mode, primary_key);
    let rows_read = raw.height();

    let mut exprs: Vec<Expr> = vec![col(ROW_COLUMN)];
    for (name, _) in &columns {
        exprs.push(col(name.as_str()).alias(format!("__raw_{name}")));
    }
    for (name, ty) in &columns {
        exprs.push(typed(name, *ty));
    }
    let staged = raw.clone().lazy().select(exprs);
    let flags: Vec<Expr> = failures
        .iter()
        .enumerate()
        .map(|(i, (_, f))| f.clone().alias(format!("__fail_{i}")))
        .collect();
    let any_fail = if failures.is_empty() {
        lit(false)
    } else {
        any_horizontal(
            (0..failures.len())
                .map(|i| col(format!("__fail_{i}")))
                .collect::<Vec<_>>(),
        )?
    };
    let checked = staged
        .with_columns(flags)
        .with_column(any_fail.alias("__rejected"))
        .collect()?;

    let rejected_mask = checked.column("__rejected")?.bool()?.clone();
    let rows_rejected = rejected_mask.sum().unwrap_or(0) as usize;

    let mut check_counts = Vec::with_capacity(failures.len());
    for (i, (name, _)) in failures.iter().enumerate() {
        let n = checked
            .column(&format!("__fail_{i}"))?
            .bool()?
            .sum()
            .unwrap_or(0);
        check_counts.push((name.clone(), u64::from(n)));
    }

    let passed = checked
        .filter(&!&rejected_mask)?
        .select(columns.iter().map(|(n, _)| n.as_str()))?;

    // Keep the first rejected rows with their text values and failed checks.
    let rejected_rows = checked.filter(&rejected_mask)?.head(Some(MAX_KEPT_REJECTS));
    let mut rejects = Vec::with_capacity(rejected_rows.height());
    let row_numbers = rejected_rows.column(ROW_COLUMN)?.cast(&DataType::Int64)?;
    let row_numbers = row_numbers.i64()?;
    let raw_text: Vec<(String, Column)> = columns
        .iter()
        .map(|(n, _)| {
            Ok((
                n.clone(),
                rejected_rows
                    .column(&format!("__raw_{n}"))?
                    .cast(&DataType::String)?,
            ))
        })
        .collect::<PolarsResult<_>>()?;
    let flag_columns: Vec<BooleanChunked> = (0..failures.len())
        .map(|i| {
            Ok(rejected_rows
                .column(&format!("__fail_{i}"))?
                .bool()?
                .clone())
        })
        .collect::<PolarsResult<_>>()?;
    for row in 0..rejected_rows.height() {
        let failed_checks = failures
            .iter()
            .zip(&flag_columns)
            .filter(|(_, flags)| flags.get(row) == Some(true))
            .map(|((name, _), _)| name.clone())
            .collect();
        let mut values = serde_json::Map::new();
        for (name, column) in &raw_text {
            let v = column.str()?.get(row);
            values.insert(
                name.clone(),
                v.map_or(serde_json::Value::Null, |s| {
                    serde_json::Value::String(s.chars().take(1000).collect())
                }),
            );
        }
        rejects.push(RejectedRow {
            source_row: row_numbers.get(row).unwrap_or(0),
            failed_checks,
            row: values,
        });
    }

    Ok(Outcome {
        passed,
        rows_read,
        rows_rejected,
        check_counts,
        rejects,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdq_connectors::frames::with_row_numbers;

    fn contract(json: &str, pk: &[&str]) -> Contract {
        let pk: Vec<String> = pk.iter().map(|s| s.to_string()).collect();
        let c: Contract = serde_json::from_str(json).unwrap();
        c.validate(&pk).unwrap();
        c
    }

    fn raw(columns: Vec<Column>) -> DataFrame {
        with_row_numbers(DataFrame::new_infer_height(columns).unwrap()).unwrap()
    }

    fn s(name: &str, values: &[Option<&str>]) -> Column {
        Column::new(
            name.into(),
            values
                .iter()
                .map(|v| v.map(str::to_string))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn good_rows_pass_typed() {
        let c = contract(
            r#"{"columns":{"id":"bigint","hours":"double","joined":"date","active":"boolean","seen":"timestamp","name":"string"}}"#,
            &["id"],
        );
        let df = raw(vec![
            s("id", &[Some("1"), Some(" 2 ")]),
            s("hours", &[Some("1.5"), Some("40")]),
            s("joined", &[Some("2023-01-15"), Some("2022-11-05")]),
            s("active", &[Some("true"), Some("No")]),
            s(
                "seen",
                &[Some("2024-01-01 10:00:00"), Some("2024-01-02T03:04:05.123")],
            ),
            s("name", &[Some("A"), None]),
            s("extra", &[Some("x"), Some("y")]),
        ]);
        let out = evaluate(&df, &c, WriteMode::Merge, &["id".into()]).unwrap();
        assert_eq!(out.rows_rejected, 0, "{:?}", out.rejects);
        assert_eq!(out.passed.height(), 2);
        assert_eq!(out.passed.width(), 6, "extra columns are dropped");
        assert_eq!(out.passed.column("id").unwrap().dtype(), &DataType::Int64);
        assert_eq!(
            out.passed.column("joined").unwrap().dtype(),
            &DataType::Date
        );
        assert_eq!(
            out.passed.column("active").unwrap().bool().unwrap().get(1),
            Some(false)
        );
        assert_eq!(out.passed.column("seen").unwrap().null_count(), 0);
    }

    #[test]
    fn bad_values_are_rejected_with_reasons() {
        let c = contract(
            r#"{"columns":{"id":"bigint","hours":"double","status":"string"},
                "checks":[{"check":"range","column":"hours","min":0,"max":100},
                          {"check":"accepted_values","column":"status","values":["active","on_leave"]},
                          {"check":"max_length","column":"status","max":8}]}"#,
            &["id"],
        );
        let df = raw(vec![
            s("id", &[Some("1"), Some("2"), Some("2"), None, Some("x")]),
            s(
                "hours",
                &[Some("10"), Some("200"), Some("5"), Some("1"), Some("2")],
            ),
            s(
                "status",
                &[
                    Some("active"),
                    Some("active"),
                    Some("gone"),
                    Some("active"),
                    Some("active"),
                ],
            ),
        ]);
        let out = evaluate(&df, &c, WriteMode::Merge, &["id".into()]).unwrap();
        assert_eq!(out.rows_read, 5);
        assert_eq!(out.passed.height(), 1);
        assert_eq!(out.rows_rejected, 4);
        let by_row: Vec<(i64, Vec<String>)> = out
            .rejects
            .iter()
            .map(|r| (r.source_row, r.failed_checks.clone()))
            .collect();
        assert_eq!(
            by_row[0],
            (2, vec!["range(hours)".into(), "unique(id)".into()])
        );
        assert_eq!(
            by_row[1],
            (
                3,
                vec!["accepted_values(status)".into(), "unique(id)".into()]
            )
        );
        assert_eq!(by_row[2], (4, vec!["not_null(id)".into()]));
        assert_eq!(
            by_row[3],
            (5, vec!["type(id)".into(), "not_null(id)".into()])
        );
        assert_eq!(out.rejects[3].row["id"], serde_json::json!("x"));
        assert!(
            out.summary()
                .starts_with("4 of 5 rows failed checks: type(id) 1")
        );
        assert!((out.reject_fraction() - 0.8).abs() < 1e-9);
    }

    #[test]
    fn missing_columns_fail_the_batch() {
        let c = contract(r#"{"columns":{"id":"bigint","name":"string"}}"#, &["id"]);
        let df = raw(vec![s("id", &[Some("1")])]);
        assert!(matches!(
            evaluate(&df, &c, WriteMode::Append, &[]),
            Err(BatchError::MissingColumns(m)) if m == "name"
        ));
    }

    #[test]
    fn no_columns_loads_everything_as_text() {
        let c = Contract::default();
        let df = raw(vec![s("a", &[Some("1")]), s("b", &[None])]);
        let out = evaluate(&df, &c, WriteMode::Append, &[]).unwrap();
        assert_eq!(out.passed.width(), 2);
        let bad = raw(vec![s("Full Name", &[Some("x")])]);
        assert!(matches!(
            evaluate(&bad, &c, WriteMode::Append, &[]),
            Err(BatchError::BadColumnName(_))
        ));
    }

    #[test]
    fn composite_keys_must_not_repeat() {
        let c = contract(r#"{"columns":{"a":"bigint","b":"string"}}"#, &["a", "b"]);
        let df = raw(vec![
            s("a", &[Some("1"), Some("1"), Some("1")]),
            s("b", &[Some("x"), Some("y"), Some("x")]),
        ]);
        let out = evaluate(&df, &c, WriteMode::Merge, &["a".into(), "b".into()]).unwrap();
        assert_eq!(out.rows_rejected, 2);
        assert_eq!(
            out.rejects[0].failed_checks,
            vec!["unique(a,b)".to_string()]
        );
    }

    #[test]
    fn empty_batch_passes() {
        let c = contract(r#"{"columns":{"id":"bigint"}}"#, &[]);
        let df = raw(vec![s("id", &[])]);
        let out = evaluate(&df, &c, WriteMode::Append, &[]).unwrap();
        assert_eq!(out.rows_read, 0);
        assert_eq!(out.reject_fraction(), 0.0);
    }
}
