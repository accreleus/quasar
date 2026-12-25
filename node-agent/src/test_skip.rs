//! A test that returns early counts as passed, so one that cannot run here says so (#1785).
//! `scripts/verify/ci-count.sh` gathers these lines into the run's summary. Std only: other
//! test binaries include this file by path.

/// Names the calling test and why it did not run, past libtest's capture (which shows
/// nobody what a passing test printed). One write, so parallel tests do not mix lines.
pub(crate) fn self_skip(why: &str) {
    use std::io::Write as _;
    let thread = std::thread::current();
    let line = format!("SELF-SKIP {}: {why}\n", thread.name().unwrap_or("?"));
    let _ = std::io::stderr().write_all(line.as_bytes());
}
