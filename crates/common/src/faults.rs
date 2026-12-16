//! Crash points for the failure tests.
//!
//! The end-to-end tests stop a service at a chosen point in a run, such as
//! right after the lake writer commits but before it records the commit, then
//! start it again and check that the run finishes exactly once. A crash point
//! fires only when both `CDQ_ENABLE_TEST_FAULTS=true` and
//! `CDQ_TEST_CRASH_AT` names it; the process then exits at once, as a killed
//! process would. Never set these in production.

/// Exit code used when a crash point fires, so the tests can tell it apart.
pub const CRASH_EXIT_CODE: i32 = 86;

/// Exits the process if `point` is listed in `CDQ_TEST_CRASH_AT`.
pub fn crash_point(point: &str) {
    if !crate::config::env_flag("CDQ_ENABLE_TEST_FAULTS", false) {
        return;
    }
    if crate::config::env_list("CDQ_TEST_CRASH_AT")
        .iter()
        .any(|p| p == point)
    {
        tracing::error!(point, "test crash point reached; exiting");
        eprintln!("cdq: test crash point {point} reached; exiting");
        std::process::exit(CRASH_EXIT_CODE);
    }
}
