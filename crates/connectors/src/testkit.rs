//! The test suite every connector must pass.
//!
//! Each connector's tests call [`run_suite`] with three instances: one that
//! reads a good source, one whose source is missing, and one whose source is
//! present but unreadable. The suite checks the behaviour the pipeline relies
//! on: the schema matches what `read` returns, reading twice gives the same
//! rows and fingerprint (so a retried run is safe), a missing source is a
//! clear, non-retryable error, and a broken source fails without panicking.

use crate::{Connector, ConnectorError};

/// Runs the shared checks. Panics with a description when one fails.
pub async fn run_suite(
    good: &dyn Connector,
    missing: &dyn Connector,
    broken: &dyn Connector,
    expected_rows: usize,
) {
    let schema = good.schema().await.expect("schema of a good source");
    assert!(!schema.is_empty(), "a good source has columns");

    let first = good.read(None).await.expect("read a good source");
    let columns: Vec<String> = first
        .frame
        .get_column_names()
        .iter()
        .map(|c| c.to_string())
        .collect();
    assert_eq!(
        columns, schema,
        "schema() matches the columns read() returns"
    );
    assert_eq!(first.frame.height(), expected_rows, "row count");
    assert_eq!(
        first.fingerprint.len(),
        64,
        "fingerprint is a SHA-256 hex digest"
    );

    let second = good.read(None).await.expect("read the same source again");
    assert_eq!(
        first.fingerprint, second.fingerprint,
        "re-reading an unchanged source gives the same fingerprint"
    );
    assert!(
        first.frame.equals_missing(&second.frame),
        "re-reading an unchanged source gives the same rows"
    );

    match missing.read(None).await {
        Err(e @ ConnectorError::NotFound) => {
            assert!(!e.is_retryable(), "a missing source is not retried");
        }
        other => panic!("a missing source must fail with NotFound, got {other:?}"),
    }

    match broken.read(None).await {
        Err(e) => assert!(!e.is_retryable(), "a broken source is not retried: {e}"),
        Ok(out) => panic!(
            "a broken source must fail, but read {} rows",
            out.frame.height()
        ),
    }
}
