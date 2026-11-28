// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Oxagen, Inc. Commercial licensing: licensing@oxagen.sh

//! What happened when a turn could not write its audit record.
//!
//! Three writes close an execution: agent uses, MCP usage, and the outcome
//! row. All three are best effort. A turn that ran is not less run because
//! the store would not take a row. Saying why is not optional.
//!
//! A failed write keeps its [`StoreError`]. So the warning can name the
//! SQLite result code, the database file, and whether a retry ran. A write
//! turned away for a held lock is asked for again first, through
//! [`stella_store::retry_busy`]. A write that is still lost is counted, so a
//! run can say how much of its record is missing.
//!
//! The count is one [`AtomicU32`] for the whole process, because that is the
//! shape of the thing it counts. A session's turns share one store across
//! threads. A child turn of the self-driving loop reports its own count in
//! the turn summary, and the loop adds it to this one.
//!
//! Tool-call, reflection, usage-hub and telemetry writes at the end of a
//! turn share the retry. They are reported on the outcome, beside this
//! count. The count is audit-record holes.

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use colored::Colorize;
use stella_store::StoreError;

/// Audit writes given up on since this process started.
static DROPPED: AtomicU32 = AtomicU32::new(0);

/// One audit write that never reached the store.
#[derive(Debug)]
pub(crate) struct DroppedWrite {
    /// The record that was lost, named the way the warning shows it.
    what: &'static str,
    /// What the last attempt was refused with.
    error: StoreError,
    /// Attempts spent, retries included.
    attempts: u32,
}

impl DroppedWrite {
    /// A loss that has no SQLite result code. The report says so.
    pub(crate) fn without_code(what: &'static str, message: impl Into<String>) -> Self {
        Self {
            what,
            error: StoreError::Other(message.into()),
            attempts: 1,
        }
    }

    /// Whether SQLite named a result code for this loss.
    pub(crate) fn has_sqlite_code(&self) -> bool {
        self.error.sqlite_code().is_some()
    }

    /// One line to act on: the result code, whether the write was asked for
    /// again, and what SQLite said.
    ///
    /// The code leads because it says where to look. `DatabaseBusy` points at
    /// whatever else is writing the file. `ReadOnly` points at its file mode.
    /// `Full` points at the disk.
    fn diagnosis(&self) -> String {
        let code = self
            .error
            .sqlite_code()
            .map_or_else(|| "no SQLite code".to_owned(), |code| format!("{code:?}"));
        let tries = if self.attempts > 1 {
            format!("after {} attempts", self.attempts)
        } else {
            "not retried".to_owned()
        };
        format!(
            "{what}: {code}, {tries} — {error}",
            what = self.what,
            error = self.error
        )
    }
}

/// Run one store write. Ask again while the database is busy. Do not count
/// the loss: the caller decides which tally the write belongs to.
pub(crate) fn retry_store_write(
    what: &'static str,
    write: impl FnMut() -> Result<(), StoreError>,
) -> Option<DroppedWrite> {
    let retry = stella_store::retry_busy(write);
    match retry.outcome {
        Ok(()) => None,
        Err(error) => Some(DroppedWrite {
            what,
            error,
            attempts: retry.attempts,
        }),
    }
}

/// Run one audit write. Ask again while the database is busy, and count the
/// write if it is still turned away.
///
/// The count is kept here, not at the call sites, so the number and the
/// warning cannot drift apart. A write is counted once, when it is given up
/// on, whoever is closing the execution.
pub(crate) fn audit_write(
    what: &'static str,
    write: impl FnMut() -> Result<(), StoreError>,
) -> Option<DroppedWrite> {
    let dropped = retry_store_write(what, write);
    if dropped.is_some() {
        add(1);
    }
    dropped
}

/// Audit writes this process has given up on.
pub(crate) fn dropped_audit_writes() -> u32 {
    DROPPED.load(Ordering::Relaxed)
}

/// Read the count and set it back to zero. A caller adding it to a durable
/// tally can then never count the same dropped write twice.
pub(crate) fn take_dropped_audit_writes() -> u32 {
    DROPPED.swap(0, Ordering::Relaxed)
}

/// Add what a child turn said it dropped.
///
/// The self-driving loop runs its turns in child processes. The drops it
/// cares about happen where its own count cannot see them. The child prints
/// its count in the turn summary, and the loop adds it here. That keeps one
/// number true for both.
pub(crate) fn note_child_dropped_audit_writes(count: u32) {
    add(count);
}

fn add(count: u32) {
    let _ = DROPPED.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
        Some(current.saturating_add(count))
    });
}

/// The sentence under the warning mark: a store write failed and `what` is
/// now incomplete.
pub(crate) fn store_write_failed_line(what: &str) -> String {
    format!("store write failed — {what} for this execution is incomplete")
}

/// What [`warn_dropped_audit_writes`] says was lost.
pub(crate) const AUDIT_RECORD: &str = "the audit record (agent uses / MCP usage / outcome)";

/// The audit-drop warning, without the mark. [`warn_dropped_audit_writes`]
/// prints this.
pub(crate) fn audit_drop_warning(db_path: Option<&Path>, dropped: &[DroppedWrite]) -> String {
    if dropped.is_empty() {
        return String::new();
    }
    format!(
        "{}\n{}",
        store_write_failed_line(AUDIT_RECORD),
        dropped_write_report(db_path, dropped)
    )
}

/// The plain warning: a store write failed and `what` is now incomplete.
///
/// The first line of [`warn_dropped_audit_writes`] and of
/// [`warn_store_write_with_detail`]. The lines under it name the result code
/// when the caller still has the error.
pub(crate) fn warn_store_write_failed(what: &str) {
    eprintln!("  {} {}", "⚠".yellow(), store_write_failed_line(what));
}

/// The warning text for one refused write: the summary line, then the result
/// code, the retries and the file.
pub(crate) fn store_write_with_detail(
    what: &str,
    db_path: Option<&Path>,
    dropped: &DroppedWrite,
) -> String {
    format!(
        "{}\n{}",
        store_write_failed_line(what),
        dropped_write_report(db_path, std::slice::from_ref(dropped))
    )
}

/// Print [`store_write_with_detail`]. The first line takes the warning mark.
pub(crate) fn warn_store_write_with_detail(
    what: &str,
    db_path: Option<&Path>,
    dropped: &DroppedWrite,
) {
    let text = store_write_with_detail(what, db_path, dropped);
    match text.split_once('\n') {
        Some((first, rest)) => {
            eprintln!("  {} {first}", "⚠".yellow());
            eprint!("{rest}");
        }
        None => eprintln!("  {} {text}", "⚠".yellow()),
    }
}

/// Warn about audit writes that were lost, naming each one and the file.
pub(crate) fn warn_dropped_audit_writes(db_path: Option<&Path>, dropped: &[DroppedWrite]) {
    if dropped.is_empty() {
        return;
    }
    warn_store_write_failed(AUDIT_RECORD);
    eprint!("{}", dropped_write_report(db_path, dropped));
}

/// The indented lines under the warning: one per lost write, then the file
/// they were meant for.
///
/// It reads only what was lost, so both answers to "which file" can be tested
/// without a database.
///
/// Reachable from the deck and the fleet, which have no stderr to print to:
/// their close-outs send the same text through their own surfaces rather than
/// telling a watching person that the record is incomplete and stopping there.
pub(crate) fn dropped_write_report(db_path: Option<&Path>, dropped: &[DroppedWrite]) -> String {
    let mut report = String::new();
    for write in dropped {
        report.push_str(&format!("      {}\n", write.diagnosis()));
    }
    let store = db_path.map_or_else(
        || "in memory, so there is no file to inspect".to_owned(),
        |path| path.display().to_string(),
    );
    report.push_str(&format!("      store: {store}\n"));
    report
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{DroppedWrite, dropped_write_report};
    use stella_store::{Store, StoreError};

    /// A real turned-away write, so the code in the report is SQLite's own
    /// and not one a test made up.
    fn refused_write() -> StoreError {
        let store = Store::in_memory().expect("store");
        let id = store
            .begin_execution("run", "p", "anthropic", "claude")
            .expect("execution");
        let calls = [stella_store::McpUsageRow {
            server: "github".into(),
            tool: "search_issues".into(),
            reason: String::new(),
            called_at_ms: 1,
        }];
        store.record_mcp_usage(id, &calls).expect("first write");
        store
            .record_mcp_usage(id, &calls)
            .expect_err("the seq is already taken")
    }

    /// **The witness.** A turned-away audit write is kept, counted, and
    /// reported with the SQLite result code.
    ///
    /// The failure is a real one. The MCP usage table refuses a second row at
    /// a `seq` it already holds, which is the clash `record_mcp_usage` names.
    #[test]
    fn a_refused_audit_write_is_counted_and_carries_its_code() {
        let store = Store::in_memory().expect("store");
        let id = store
            .begin_execution("run", "p", "anthropic", "claude")
            .expect("execution");
        let root = tempfile::tempdir().expect("root");
        let registry = stella_tools::ToolRegistry::new(root.path().to_path_buf());
        stella_store::mcp_usage::push_usage(
            &registry.mcp_usage_ledger(),
            stella_store::mcp_usage::McpUsageRecord::new("github", "search_issues", "", 1),
        );
        store
            .record_mcp_usage(
                id,
                &[stella_store::McpUsageRow {
                    server: "github".into(),
                    tool: "search_issues".into(),
                    reason: String::new(),
                    called_at_ms: 1,
                }],
            )
            .expect("occupy the seq the closeout will write");

        let before = super::dropped_audit_writes();
        let end = crate::agent::record_execution_end(&store, id, &registry, "completed", 0.0, true);

        // The counter is process-wide. Another closeout in this process can
        // add to it between the two reads, so the per-call evidence is
        // `end.dropped`, and the counter only has to move.
        assert!(super::dropped_audit_writes() > before);
        assert_eq!(end.dropped.len(), 1);
        assert!(!end.write_ok, "the closeout knows the write was refused");
        let report = dropped_write_report(store.db_path(), &end.dropped);
        assert!(report.contains("MCP usage"), "{report}");
        assert!(report.contains("ConstraintViolation"), "{report}");
    }

    #[test]
    fn the_report_names_the_code_the_file_and_whether_a_retry_ran() {
        let dropped = [DroppedWrite {
            what: "MCP usage",
            error: refused_write(),
            attempts: 3,
        }];

        let report = dropped_write_report(Some(Path::new("/w/.stella/private/store.db")), &dropped);

        assert!(report.contains("MCP usage"), "{report}");
        assert!(report.contains("ConstraintViolation"), "{report}");
        assert!(report.contains("after 3 attempts"), "{report}");
        assert!(
            report.contains("store: /w/.stella/private/store.db"),
            "{report}"
        );
    }

    /// A write that was tried once says so, so nobody reads one try as a
    /// lock that was waited out.
    #[test]
    fn a_write_that_was_not_retried_says_so() {
        let dropped = [DroppedWrite {
            what: "the outcome",
            error: refused_write(),
            attempts: 1,
        }];

        let report = dropped_write_report(None, &dropped);

        assert!(report.contains("not retried"), "{report}");
        assert!(report.contains("in memory"), "{report}");
    }
}
