//! A pipeline's data contract: how rows are written, which columns it
//! expects with which types, and the checks every row must pass.
//!
//! The catalog validates a contract when a pipeline is registered and copies
//! it into each `run.requested` event, so every stage of a run works from the
//! same frozen version of it. The quality service turns the checks into
//! Polars expressions, and the lake writer creates tables from the types.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Most columns a contract may name.
pub const MAX_COLUMNS: usize = 200;
/// Most checks a contract may hold.
pub const MAX_CHECKS: usize = 100;
/// Most accepted values one check may list.
pub const MAX_ACCEPTED_VALUES: usize = 1000;
/// Longest accepted value.
pub const MAX_VALUE_LEN: usize = 200;

/// How a batch is written to its table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WriteMode {
    /// Add every row.
    Append,
    /// Replace rows with the same primary key, add the rest.
    Merge,
    /// Replace the whole table with the batch.
    Replace,
}

impl WriteMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Merge => "merge",
            Self::Replace => "replace",
        }
    }
}

impl fmt::Display for WriteMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WriteMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "append" => Ok(Self::Append),
            "merge" => Ok(Self::Merge),
            "replace" => Ok(Self::Replace),
            other => Err(format!(
                "unknown write mode {other:?}; use append, merge or replace"
            )),
        }
    }
}

/// The type a column is stored as. Values that do not convert are rejected
/// rows, not silent nulls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColumnType {
    String,
    Bigint,
    Double,
    Boolean,
    /// `YYYY-MM-DD`.
    Date,
    /// ISO 8601 date and time, stored in microseconds.
    Timestamp,
}

impl ColumnType {
    /// The DuckDB type name for the lake table.
    pub fn duckdb(self) -> &'static str {
        match self {
            Self::String => "VARCHAR",
            Self::Bigint => "BIGINT",
            Self::Double => "DOUBLE",
            Self::Boolean => "BOOLEAN",
            Self::Date => "DATE",
            Self::Timestamp => "TIMESTAMP",
        }
    }

    pub fn is_numeric(self) -> bool {
        matches!(self, Self::Bigint | Self::Double)
    }
}

/// One rule a row must pass. Each becomes a Polars expression that is true
/// for the rows that fail it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "check", rename_all = "snake_case", deny_unknown_fields)]
pub enum Check {
    /// The column has a value.
    NotNull { column: String },
    /// No other row in the batch has the same value.
    Unique { column: String },
    /// The value is one of a fixed list, compared as text.
    AcceptedValues { column: String, values: Vec<String> },
    /// A numeric column lies within bounds (inclusive).
    Range {
        column: String,
        #[serde(default)]
        min: Option<f64>,
        #[serde(default)]
        max: Option<f64>,
    },
    /// Text is at most this many characters.
    MaxLength { column: String, max: u32 },
}

impl Check {
    pub fn column(&self) -> &str {
        match self {
            Self::NotNull { column }
            | Self::Unique { column }
            | Self::AcceptedValues { column, .. }
            | Self::Range { column, .. }
            | Self::MaxLength { column, .. } => column,
        }
    }

    /// A short name for rejects and check results, such as `not_null(id)`.
    pub fn name(&self) -> String {
        let kind = match self {
            Self::NotNull { .. } => "not_null",
            Self::Unique { .. } => "unique",
            Self::AcceptedValues { .. } => "accepted_values",
            Self::Range { .. } => "range",
            Self::MaxLength { .. } => "max_length",
        };
        format!("{kind}({})", self.column())
    }
}

/// Columns, checks and the share of rows that may fail before the whole
/// batch is stopped.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Contract {
    /// Expected columns and their types. Each must be in the file; a file
    /// without one of them is rejected whole. Columns not listed are kept as
    /// text.
    #[serde(default)]
    pub columns: BTreeMap<String, ColumnType>,
    #[serde(default)]
    pub checks: Vec<Check>,
    /// From 0 (any failed row stops the batch, the default) to 1.
    #[serde(default)]
    pub max_reject_fraction: f64,
}

impl Contract {
    /// Checks names, limits and that each check fits its column's type.
    /// Primary key columns must be in `columns` when columns are given.
    pub fn validate(&self, primary_key: &[String]) -> Result<(), String> {
        if self.columns.len() > MAX_COLUMNS {
            return Err(format!("at most {MAX_COLUMNS} columns"));
        }
        if self.checks.len() > MAX_CHECKS {
            return Err(format!("at most {MAX_CHECKS} checks"));
        }
        if !(0.0..=1.0).contains(&self.max_reject_fraction) {
            return Err("max_reject_fraction must be between 0 and 1".into());
        }
        for name in self.columns.keys() {
            if !is_valid_ident(name) {
                return Err(format!(
                    "column {name:?} must be a lower-case name of letters, digits and underscores"
                ));
            }
        }
        for key in primary_key {
            if !self.columns.is_empty() && !self.columns.contains_key(key) {
                return Err(format!(
                    "primary key column {key:?} must be listed in columns"
                ));
            }
        }
        for check in &self.checks {
            let column = check.column();
            if !is_valid_ident(column) {
                return Err(format!(
                    "check column {column:?} must be a lower-case name of letters, digits and underscores"
                ));
            }
            let ty = self.columns.get(column).copied();
            if !self.columns.is_empty() && ty.is_none() {
                return Err(format!(
                    "{} names a column that is not in columns",
                    check.name()
                ));
            }
            match check {
                Check::Range { min, max, .. } => {
                    if !ty.is_some_and(ColumnType::is_numeric) {
                        return Err(format!(
                            "{} needs the column typed as bigint or double",
                            check.name()
                        ));
                    }
                    if min.is_none() && max.is_none() {
                        return Err(format!("{} needs min or max", check.name()));
                    }
                    if [min, max].into_iter().flatten().any(|v| !v.is_finite()) {
                        return Err(format!("{} bounds must be finite numbers", check.name()));
                    }
                    if let (Some(a), Some(b)) = (min, max)
                        && a > b
                    {
                        return Err(format!("{} has min above max", check.name()));
                    }
                }
                Check::AcceptedValues { values, .. } => {
                    if values.is_empty() || values.len() > MAX_ACCEPTED_VALUES {
                        return Err(format!(
                            "{} needs 1 to {MAX_ACCEPTED_VALUES} values",
                            check.name()
                        ));
                    }
                    if values.iter().any(|v| v.chars().count() > MAX_VALUE_LEN) {
                        return Err(format!(
                            "{} values are at most {MAX_VALUE_LEN} characters",
                            check.name()
                        ));
                    }
                }
                Check::NotNull { .. } | Check::Unique { .. } | Check::MaxLength { .. } => {}
            }
        }
        Ok(())
    }

    /// Parses and validates a contract from its stored JSON parts.
    pub fn from_parts(
        columns_json: &str,
        checks_json: &str,
        max_reject_fraction: f64,
        primary_key: &[String],
    ) -> Result<Self, String> {
        let columns = if columns_json.trim().is_empty() {
            BTreeMap::new()
        } else {
            serde_json::from_str(columns_json).map_err(|e| format!("columns: {e}"))?
        };
        let checks = if checks_json.trim().is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(checks_json).map_err(|e| format!("checks: {e}"))?
        };
        let contract = Self {
            columns,
            checks,
            max_reject_fraction,
        };
        contract.validate(primary_key)?;
        Ok(contract)
    }
}

/// Most entries in a pipeline's column map.
pub const MAX_COLUMN_MAP: usize = 64;

/// Phase 4: renames applied to a batch's columns before its checks, source
/// column name to table column name, for example `{"hours_worked":"hours"}`.
/// A repair agent proposes one when a source renames a column.
pub type ColumnMap = BTreeMap<String, String>;

/// Parses and validates a column map from its stored JSON (empty text or
/// `{}` for none). Source names are any text of 1 to 128 characters without
/// control characters; table names must be valid column names, and no two
/// source columns may map to the same table column.
pub fn parse_column_map(json: &str) -> Result<ColumnMap, String> {
    if json.trim().is_empty() {
        return Ok(ColumnMap::new());
    }
    let map: ColumnMap = serde_json::from_str(json)
        .map_err(|e| format!("column_map must be a JSON object of names: {e}"))?;
    if map.len() > MAX_COLUMN_MAP {
        return Err(format!("column_map has at most {MAX_COLUMN_MAP} entries"));
    }
    let mut targets = std::collections::BTreeSet::new();
    for (from, to) in &map {
        let len = from.chars().count();
        if len == 0 || len > 128 || from.chars().any(char::is_control) {
            return Err("column_map source names are 1 to 128 characters".into());
        }
        if !is_valid_ident(to) {
            return Err(format!(
                "column_map target {to:?} must be a lower-case name of letters, digits and underscores"
            ));
        }
        if from == to {
            return Err(format!("column_map maps {from:?} to itself"));
        }
        if !targets.insert(to.as_str()) {
            return Err(format!("column_map maps two columns to {to:?}"));
        }
    }
    Ok(map)
}

/// Table and column names: a lower-case SQL identifier of at most 63 bytes.
pub fn is_valid_ident(value: &str) -> bool {
    let mut bytes = value.bytes();
    value.len() <= 63
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contract(json: &str) -> Result<Contract, String> {
        let c: Contract = serde_json::from_str(json).map_err(|e| e.to_string())?;
        c.validate(&["id".into()])?;
        Ok(c)
    }

    #[test]
    fn parses_a_full_contract() {
        let c = contract(
            r#"{"columns":{"id":"bigint","status":"string","hours":"double"},
                "checks":[{"check":"not_null","column":"id"},
                          {"check":"accepted_values","column":"status","values":["active"]},
                          {"check":"range","column":"hours","min":0}],
                "max_reject_fraction":0.1}"#,
        )
        .unwrap();
        assert_eq!(c.checks.len(), 3);
        assert_eq!(c.checks[1].name(), "accepted_values(status)");
    }

    #[test]
    fn refuses_bad_contracts() {
        assert!(contract(r#"{"columns":{"Id":"bigint"}}"#).is_err());
        assert!(
            contract(r#"{"columns":{"x":"bigint"}}"#).is_err(),
            "pk not listed"
        );
        assert!(
            contract(
                r#"{"columns":{"id":"string"},"checks":[{"check":"range","column":"id","min":1}]}"#
            )
            .is_err()
        );
        assert!(
            contract(r#"{"columns":{"id":"bigint"},"checks":[{"check":"range","column":"id"}]}"#)
                .is_err()
        );
        assert!(
            contract(r#"{"columns":{"id":"bigint"},"checks":[{"check":"not_null","column":"x"}]}"#)
                .is_err()
        );
        assert!(
            contract(r#"{"columns":{"id":"bigint"},"checks":[{"check":"regex","column":"id"}]}"#)
                .is_err()
        );
        assert!(contract(r#"{"columns":{"id":"bigint"},"max_reject_fraction":2}"#).is_err());
        assert!(contract(r#"{"columns":{"id":"varchar"}}"#).is_err());
        assert!(contract(r#"{"columns":{"id":"bigint"},"checks":[{"check":"not_null","column":"id","extra":1}]}"#).is_err());
    }

    #[test]
    fn column_maps_are_checked() {
        assert!(parse_column_map("").unwrap().is_empty());
        assert_eq!(
            parse_column_map(r#"{"Hours Worked":"hours"}"#).unwrap()["Hours Worked"],
            "hours"
        );
        assert!(parse_column_map(r#"{"a":"Bad"}"#).is_err());
        assert!(parse_column_map(r#"{"a":"x","b":"x"}"#).is_err());
        assert!(parse_column_map(r#"{"x":"x"}"#).is_err());
        assert!(parse_column_map(r#"["x"]"#).is_err());
    }

    #[test]
    fn write_modes_round_trip() {
        for m in [WriteMode::Append, WriteMode::Merge, WriteMode::Replace] {
            assert_eq!(m.as_str().parse::<WriteMode>().unwrap(), m);
        }
        assert!("upsert".parse::<WriteMode>().is_err());
    }
}
