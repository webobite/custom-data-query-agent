//! Small helpers shared by the catalog's handlers.

use std::str::FromStr;

use chrono::{DateTime, Utc};
use tonic::Status;
use uuid::Uuid;

pub fn timestamp(t: DateTime<Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: t.timestamp(),
        nanos: i32::try_from(t.timestamp_subsec_nanos()).unwrap_or(0),
    }
}

#[allow(clippy::result_large_err)]
pub fn parse_id(field: &str, value: &str) -> Result<Uuid, Status> {
    Uuid::parse_str(value.trim())
        .map_err(|_| Status::invalid_argument(format!("{field} is not a valid id")))
}

/// A page size: 1 to 200, with 0 meaning 50.
pub fn page_limit(limit: i32) -> i64 {
    if limit <= 0 {
        50
    } else {
        i64::from(limit.min(200))
    }
}

/// Checks a cron expression (five fields, or six with seconds first; UTC).
#[allow(clippy::result_large_err)]
pub fn check_schedule(schedule: &str) -> Result<(), Status> {
    if schedule.len() > 100 {
        return Err(Status::invalid_argument("schedule is too long"));
    }
    croner::Cron::from_str(schedule).map(drop).map_err(|e| {
        Status::invalid_argument(format!("schedule is not a valid cron expression: {e}"))
    })
}

/// Names: 1 to 100 characters of letters, digits, spaces, dashes, dots and underscores.
#[allow(clippy::result_large_err)]
pub fn check_name(field: &str, value: &str) -> Result<String, Status> {
    let v = value.trim();
    let ok = !v.is_empty()
        && v.chars().count() <= 100
        && v.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'));
    if ok {
        Ok(v.to_string())
    } else {
        Err(Status::invalid_argument(format!(
            "{field} must be 1 to 100 letters, digits, spaces, dashes, dots or underscores"
        )))
    }
}

/// Table and column names: a lower-case SQL identifier of at most 63 bytes.
#[allow(clippy::result_large_err)]
pub fn check_ident(field: &str, value: &str) -> Result<String, Status> {
    let v = value.trim();
    let mut bytes = v.bytes();
    let ok = v.len() <= 63
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if ok {
        Ok(v.to_string())
    } else {
        Err(Status::invalid_argument(format!(
            "{field} must be a lower-case name of letters, digits and underscores"
        )))
    }
}

/// Who asked: the request's own field, or the key's subject when empty.
pub fn requested_by(field: &str, subject: &str) -> String {
    let field = field.trim();
    if field.is_empty() {
        subject.to_string()
    } else {
        field
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect()
    }
}

pub fn db_error(err: sqlx::Error) -> Status {
    if let sqlx::Error::Database(db) = &err {
        if db.is_unique_violation() {
            return Status::already_exists("a record with that name already exists");
        }
        if db.is_foreign_key_violation() {
            return Status::not_found("a referenced record was not found");
        }
        if db.is_check_violation() {
            return Status::invalid_argument("a value is out of range");
        }
    }
    tracing::error!(error = %err, "database error");
    Status::internal("database error")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers() {
        assert!(check_ident("t", "employees").is_ok());
        assert!(check_ident("t", "_x1").is_ok());
        assert!(check_ident("t", "1x").is_err());
        assert!(check_ident("t", "Employees").is_err());
        assert!(check_ident("t", "a;drop").is_err());
        assert!(check_ident("t", "").is_err());
    }

    #[test]
    fn schedules() {
        assert!(check_schedule("0 2 * * *").is_ok());
        assert!(check_schedule("*/5 * * * * *").is_ok());
        assert!(check_schedule("not a cron").is_err());
    }

    #[test]
    fn names() {
        assert!(check_name("n", "Daily employees load").is_ok());
        assert!(check_name("n", "  ").is_err());
        assert!(check_name("n", "a/b").is_err());
    }

    #[test]
    fn page_limits() {
        assert_eq!(page_limit(0), 50);
        assert_eq!(page_limit(10), 10);
        assert_eq!(page_limit(5000), 200);
    }
}
