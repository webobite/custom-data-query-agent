//! The test suite every connector must pass.
//!
//! Each connector's tests call [`run_suite`] with three instances: one that
//! reads a good source, one whose source is missing, and one whose source is
//! present but unreadable. The suite checks the behaviour the pipeline relies
//! on: the schema matches what `read` returns, reading twice gives the same
//! rows and fingerprint (so a retried run is safe), a missing source is a
//! clear, non-retryable error, and a broken source fails without panicking.
//!
//! Connectors with a cursor also call [`run_cursor_suite`], which checks
//! incremental reads: a full read returns the largest cursor, reading from it
//! again returns nothing and keeps the cursor, rows added later are the only
//! rows the next read returns, and a range read returns just the range.

use std::future::Future;

use crate::{Connector, ConnectorError, CursorRange};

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

/// Runs the incremental-read checks on a connector whose source has a
/// cursor. `add_rows` adds `added` rows past the current cursor; `range`
/// should select `in_range` of the rows present before they were added.
pub async fn run_cursor_suite(
    conn: &dyn Connector,
    initial_rows: usize,
    add_rows: impl Future<Output = ()>,
    added: usize,
    range: CursorRange,
    in_range: usize,
) {
    assert!(conn.has_cursor(), "the source has a cursor");

    let first = conn.read(None).await.expect("first full read");
    assert_eq!(
        first.frame.height(),
        initial_rows,
        "first read gets every row"
    );
    let cursor = first
        .cursor
        .clone()
        .expect("a read with a cursor column returns a cursor");

    let again = conn
        .read(Some(&cursor))
        .await
        .expect("read from the returned cursor");
    assert_eq!(again.frame.height(), 0, "nothing is new since the cursor");
    assert_eq!(
        again.cursor.as_deref(),
        Some(cursor.as_str()),
        "a read with nothing new keeps the cursor"
    );

    let ranged = conn.read_range(&range).await.expect("range read");
    assert_eq!(ranged.frame.height(), in_range, "range read gets the range");

    add_rows.await;
    let next = conn
        .read(Some(&cursor))
        .await
        .expect("read after rows were added");
    assert_eq!(next.frame.height(), added, "only the new rows are read");
    let moved = next.cursor.expect("cursor after new rows");
    assert_ne!(moved, cursor, "the cursor moves past the new rows");

    let settled = conn
        .read(Some(&moved))
        .await
        .expect("read from the new cursor");
    assert_eq!(settled.frame.height(), 0, "nothing past the new cursor");

    let full = conn.read(None).await.expect("full read");
    assert_eq!(
        full.frame.height(),
        initial_rows + added,
        "a read without a cursor still reads everything"
    );
}
