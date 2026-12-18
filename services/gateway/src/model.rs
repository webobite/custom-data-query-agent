//! The JSON request shape for `/query`, checked as strictly as the Python
//! server's Pydantic models: unknown fields are refused, nulls count as "not
//! given", text is trimmed and length-checked, numbers and limits are bounded,
//! and sort fields come from a fixed list.

use cdq_contracts::query::v1 as pb;
use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::Value;

use crate::error::FieldError;

pub const MAX_LIMIT: i64 = 100;
pub const DEFAULT_LIMIT: i64 = 20;
pub const MAX_OFFSET: i64 = 100_000;
const MAX_TEXT: usize = 100;
const MAX_VALUES: usize = 20;
const MAX_HOURS: f64 = 1_000_000.0;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum TextFilter {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filters {
    pub name: Option<TextFilter>,
    pub department: Option<TextFilter>,
    pub role: Option<TextFilter>,
    pub status: Option<TextFilter>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NumberRange {
    pub gt: Option<f64>,
    pub gte: Option<f64>,
    pub lt: Option<f64>,
    pub lte: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DateRange {
    pub after: Option<String>,
    pub before: Option<String>,
    pub gte: Option<String>,
    pub lte: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ranges {
    pub project_hours: Option<NumberRange>,
    pub join_date: Option<DateRange>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortField {
    Id,
    Name,
    Department,
    Role,
    Status,
    ProjectHours,
    JoinDate,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortOrder {
    #[default]
    Asc,
    Desc,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sort {
    pub field: SortField,
    #[serde(default)]
    pub order: SortOrder,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryRequest {
    #[serde(default)]
    pub filters: Filters,
    #[serde(default)]
    pub ranges: Ranges,
    pub search: Option<String>,
    pub sort: Option<Sort>,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
}

fn default_limit() -> i64 {
    DEFAULT_LIMIT
}

/// Removes object keys whose value is null, at every level. Models often
/// write explicit nulls; they mean "not given".
pub fn drop_nulls(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            map.values_mut().for_each(drop_nulls);
        }
        Value::Array(items) => items.iter_mut().for_each(drop_nulls),
        _ => {}
    }
}

/// Parses a JSON body into `T`, reporting where it failed.
pub fn parse_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Vec<FieldError>> {
    let mut value: Value = if body.iter().all(u8::is_ascii_whitespace) {
        Value::Object(serde_json::Map::new())
    } else {
        serde_json::from_slice(body)
            .map_err(|_| vec![FieldError::new(&[], "The body is not valid JSON")])?
    };
    drop_nulls(&mut value);
    serde_path_to_error::deserialize(value).map_err(|err| {
        let path = err.path().to_string();
        let loc: Vec<&str> = if path == "." {
            vec![]
        } else {
            path.split('.').collect()
        };
        vec![FieldError::new(&loc, err.into_inner().to_string())]
    })
}

impl QueryRequest {
    /// Checks every rule and builds the internal request.
    pub fn into_proto(self) -> Result<pb::RunQueryRequest, Vec<FieldError>> {
        let mut errors = Vec::new();

        if !(1..=MAX_LIMIT).contains(&self.limit) {
            errors.push(FieldError::new(
                &["limit"],
                format!("Input should be between 1 and {MAX_LIMIT}"),
            ));
        }
        if !(0..=MAX_OFFSET).contains(&self.offset) {
            errors.push(FieldError::new(
                &["offset"],
                format!("Input should be between 0 and {MAX_OFFSET}"),
            ));
        }

        let f = self.filters;
        let filters = pb::Filters {
            name: text(&mut errors, "name", f.name),
            department: text(&mut errors, "department", f.department),
            role: text(&mut errors, "role", f.role),
            status: text(&mut errors, "status", f.status),
        };

        let project_hours = self.ranges.project_hours.map(|h| pb::NumberRange {
            gt: hours(&mut errors, "gt", h.gt),
            gte: hours(&mut errors, "gte", h.gte),
            lt: hours(&mut errors, "lt", h.lt),
            lte: hours(&mut errors, "lte", h.lte),
        });
        let join_date = self.ranges.join_date.map(|d| pb::DateRange {
            after: date(&mut errors, "after", d.after),
            before: date(&mut errors, "before", d.before),
            gte: date(&mut errors, "gte", d.gte),
            lte: date(&mut errors, "lte", d.lte),
        });

        let search = self.search.and_then(|s| {
            short_text(&s).or_else(|| {
                errors.push(FieldError::new(
                    &["search"],
                    format!("Text must be 1 to {MAX_TEXT} characters"),
                ));
                None
            })
        });

        let sort = self.sort.map(|s| pb::Sort {
            field: match s.field {
                SortField::Id => pb::SortField::Id,
                SortField::Name => pb::SortField::Name,
                SortField::Department => pb::SortField::Department,
                SortField::Role => pb::SortField::Role,
                SortField::Status => pb::SortField::Status,
                SortField::ProjectHours => pb::SortField::ProjectHours,
                SortField::JoinDate => pb::SortField::JoinDate,
            } as i32,
            order: match s.order {
                SortOrder::Asc => pb::SortOrder::Asc,
                SortOrder::Desc => pb::SortOrder::Desc,
            } as i32,
        });

        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(pb::RunQueryRequest {
            filters: Some(filters),
            ranges: Some(pb::Ranges {
                project_hours,
                join_date,
            }),
            search,
            sort,
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            limit: self.limit as u32,
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            offset: self.offset as u32,
        })
    }
}

fn short_text(s: &str) -> Option<String> {
    let t = s.trim();
    let n = t.chars().count();
    (1..=MAX_TEXT).contains(&n).then(|| t.to_string())
}

fn text(
    errors: &mut Vec<FieldError>,
    field: &str,
    f: Option<TextFilter>,
) -> Option<pb::TextFilter> {
    let raw = match f? {
        TextFilter::One(s) => vec![s],
        TextFilter::Many(v) => v,
    };
    if raw.is_empty() || raw.len() > MAX_VALUES {
        errors.push(FieldError::new(
            &["filters", field],
            format!("Give 1 to {MAX_VALUES} values"),
        ));
        return None;
    }
    let mut values = Vec::with_capacity(raw.len());
    for v in raw {
        match short_text(&v) {
            Some(t) => values.push(t),
            None => {
                errors.push(FieldError::new(
                    &["filters", field],
                    format!("Text must be 1 to {MAX_TEXT} characters"),
                ));
                return None;
            }
        }
    }
    Some(pb::TextFilter { values })
}

fn hours(errors: &mut Vec<FieldError>, op: &str, v: Option<f64>) -> Option<f64> {
    let x = v?;
    if x.is_finite() && x.abs() <= MAX_HOURS {
        Some(x)
    } else {
        errors.push(FieldError::new(
            &["ranges", "project_hours", op],
            format!("Input should be a number between -{MAX_HOURS} and {MAX_HOURS}"),
        ));
        None
    }
}

fn date(errors: &mut Vec<FieldError>, op: &str, v: Option<String>) -> Option<String> {
    let s = v?;
    match NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
        Ok(d) => Some(d.format("%Y-%m-%d").to_string()),
        Err(_) => {
            errors.push(FieldError::new(
                &["ranges", "join_date", op],
                "Input should be a valid date in YYYY-MM-DD format",
            ));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: &str) -> Result<pb::RunQueryRequest, Vec<FieldError>> {
        parse_json::<QueryRequest>(body.as_bytes())?.into_proto()
    }

    #[test]
    fn empty_body_uses_defaults() {
        let q = parse("{}").unwrap();
        assert_eq!(q.limit, 20);
        assert_eq!(q.offset, 0);
    }

    #[test]
    fn nulls_mean_not_given() {
        let q = parse(r#"{"filters": {"name": null}, "limit": null, "sort": null}"#).unwrap();
        assert_eq!(q.limit, 20);
        assert!(q.sort.is_none());
    }

    #[test]
    fn unknown_fields_are_refused() {
        assert!(parse(r#"{"query": "DROP TABLE x"}"#).is_err());
        assert!(parse(r#"{"filters": {"__class__": "x"}}"#).is_err());
        let err = parse(r#"{"filters": {"__class__": "x"}}"#).unwrap_err();
        assert_eq!(err[0].loc, vec!["body", "filters", "__class__"]);
    }

    #[test]
    fn limits_are_bounded() {
        for l in ["0", "-1", "101", "10000000"] {
            assert!(parse(&format!(r#"{{"limit": {l}}}"#)).is_err(), "{l}");
        }
    }

    #[test]
    fn sort_field_is_whitelisted() {
        assert!(parse(r#"{"sort": {"field": "password"}}"#).is_err());
        let q = parse(r#"{"sort": {"field": "project_hours", "order": "desc"}}"#).unwrap();
        assert_eq!(q.sort.unwrap().order, pb::SortOrder::Desc as i32);
    }

    #[test]
    fn text_is_trimmed_and_bounded() {
        let q = parse(r#"{"filters": {"department": ["  HR ", "Sales"]}}"#).unwrap();
        assert_eq!(
            q.filters.unwrap().department.unwrap().values,
            vec!["HR", "Sales"]
        );
        assert!(parse(r#"{"filters": {"name": "   "}}"#).is_err());
        let long = "x".repeat(101);
        assert!(parse(&format!(r#"{{"search": "{long}"}}"#)).is_err());
    }

    #[test]
    fn dates_and_numbers_are_checked() {
        assert!(parse(r#"{"ranges": {"join_date": {"after": "2023-02-30"}}}"#).is_err());
        assert!(parse(r#"{"ranges": {"project_hours": {"gt": 1e9}}}"#).is_err());
        assert!(parse(r#"{"ranges": {"project_hours": {"gt": 50}}}"#).is_ok());
    }

    #[test]
    fn invalid_json_is_a_validation_error() {
        assert!(parse("{not json").is_err());
    }
}

/// The longest question, in characters.
pub const MAX_QUESTION: usize = 500;
/// The longest SQL, in characters.
pub const MAX_SQL: usize = 4_000;

/// The body of `POST /v1/ask`: a question, or SQL (such as the SQL an
/// earlier answer returned, to page through it).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskRequest {
    pub question: Option<String>,
    pub sql: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub offset: i64,
}

impl AskRequest {
    pub fn into_proto(self) -> Result<cdq_contracts::ask::v1::AskRequest, Vec<FieldError>> {
        let mut errors = Vec::new();
        if !(1..=MAX_LIMIT).contains(&self.limit) {
            errors.push(FieldError::new(
                &["limit"],
                format!("Input should be between 1 and {MAX_LIMIT}"),
            ));
        }
        if !(0..=MAX_OFFSET).contains(&self.offset) {
            errors.push(FieldError::new(
                &["offset"],
                format!("Input should be between 0 and {MAX_OFFSET}"),
            ));
        }
        let question = self.question.map(|q| q.trim().to_string());
        let sql = self.sql.map(|s| s.trim().to_string());
        match (&question, &sql) {
            (Some(q), None) => {
                if q.is_empty() || q.chars().count() > MAX_QUESTION {
                    errors.push(FieldError::new(
                        &["question"],
                        format!("Ask a question of 1 to {MAX_QUESTION} characters"),
                    ));
                }
            }
            (None, Some(s)) => {
                if s.is_empty() || s.chars().count() > MAX_SQL {
                    errors.push(FieldError::new(
                        &["sql"],
                        format!("Send SQL of 1 to {MAX_SQL} characters"),
                    ));
                }
            }
            _ => errors.push(FieldError::new(&[], "Send exactly one of question or sql")),
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(cdq_contracts::ask::v1::AskRequest {
            question,
            sql,
            limit: u32::try_from(self.limit).unwrap_or(1),
            offset: u32::try_from(self.offset).unwrap_or(0),
        })
    }
}
