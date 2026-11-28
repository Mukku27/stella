//! The end of one turn's durable record, in one place.
//!
//! A turn boundary has always had two writes, and they were spelled out
//! separately at every driver: close the `executions` row (what ran, what it
//! cost), then mark the workspace state the turn ended at so the per-turn
//! diff projection has something to key off (#1870).
//!
//! Spelling them separately is how they came apart. `mark_turn_end` ended up
//! with exactly **one** production caller — the Command Deck's
//! `run_deck_session`, reached only from a real TTY or `stella resume` — while
//! every headless driver closed its execution row and stopped there. The
//! observatory's read side was universal from day one, so `stella run`, CI,
//! benchmarks and fleet workers all showed a permanently empty turn drill,
//! with nothing to distinguish "this turn changed nothing" from "this surface
//! never records diffs at all" (#2177). A dashboard that is silently partial
//! is worse than one that is visibly empty.
//!
//! [`close_turn`] is the fix in shape as well as in behaviour: a driver that
//! ends a turn calls one function, and cannot end it half-recorded.
//!
//! It lives beside `agent.rs` rather than inside it because `agent.rs` sits
//! close to the 1500-line ratchet (AGENTS.md § "God files — plan around them,
//! never into them") — new logic lands in a sibling.

use std::path::Path;
use std::sync::Arc;

use colored::Colorize;
use stella_store::Store;
use stella_tools::ToolRegistry;

use super::audit_writes::{
    DroppedWrite, audit_drop_warning, dropped_write_report, warn_dropped_audit_writes,
};
use super::persistence::ExecutionEndOutcome;
use super::record_execution_end;
use crate::config::Config;

/// How one turn ended, as the `executions` row records it.
pub(crate) struct TurnOutcomeRecord<'a> {
    /// `executions.outcome` — `completed`, `aborted`, `goal_unmet`, …
    pub(crate) label: &'a str,
    /// Everything this turn spent, reflection included.
    pub(crate) cost_usd: f64,
    /// Whether every event of the turn made it to the durable journal.
    pub(crate) persistence_complete: bool,
}

/// Close one turn: settle its execution row, then mark the workspace state it
/// ended at.
///
/// `execution` is `None` for a claim-mode trial (no store at all) and
/// `session_id` is `None` for a driver with no registry record; each half
/// degrades on its own, and neither can silently skip the other.
///
/// Best-effort throughout, matching every other store write on a turn's exit
/// path: a turn that ended is not made less ended by an unwritable row. The
/// execution half warns, because an operator who loses their audit record
/// should hear about it; the turn mark stays silent, because it is a
/// convenience projection and the deck has always treated it that way.
///
/// An **aborted** turn is marked too: the deck's own boundary has never
/// conditioned the mark on the outcome.
///
/// The returned text is the warning, without the mark printed in front of
/// each sentence. It is empty when the audit writes landed, the record is
/// complete, and every projection write landed.
pub(crate) fn close_turn(
    cfg: &Config,
    store: &Option<Arc<Store>>,
    execution: &Option<(Arc<Store>, i64)>,
    registry: &ToolRegistry,
    session_id: Option<&str>,
    outcome: TurnOutcomeRecord<'_>,
) -> String {
    let warning = if let Some((execution_store, id)) = execution {
        let end = record_execution_end(
            execution_store,
            *id,
            registry,
            outcome.label,
            outcome.cost_usd,
            outcome.persistence_complete,
        );
        let path = execution_store.db_path();
        let warning =
            execution_end_warning(outcome.label, outcome.persistence_complete, &end, path);
        // The audit lines go through the shared printer, which names the
        // SQLite code. The rest of `warning` is what that printer does not
        // cover: a short record with no refused audit write, and projection
        // writes.
        if !end.dropped.is_empty() {
            warn_dropped_audit_writes(path, &end.dropped);
            let audit = audit_drop_warning(path, &end.dropped);
            let rest = warning
                .strip_prefix(audit.as_str())
                .unwrap_or(warning.as_str());
            emit_warning(rest);
        } else {
            emit_warning(&warning);
        }
        warning
    } else {
        String::new()
    };
    if let Some(session_id) = session_id {
        cfg.durability
            .mark_turn_end(store, session_id, execution.as_ref().map(|(_, id)| *id));
    }
    warning
}

/// Why the audit record is short when no audit write was refused, plus any
/// projection write that did not land.
fn execution_end_warning(
    label: &str,
    persistence_complete: bool,
    end: &ExecutionEndOutcome,
    db_path: Option<&Path>,
) -> String {
    let mut warning = String::new();
    if !end.dropped.is_empty() {
        warning.push_str(&audit_drop_warning(db_path, &end.dropped));
    } else if !end.fully_recorded() {
        warning.push_str(&short_record_lines(label, persistence_complete));
    }
    warning.push_str(&projection_lines(db_path, &end.projections));
    warning
}

/// A cancelled turn's provider usage is unknown. A lossy journal did not hold
/// every event. Neither of those is a store write that failed.
fn short_record_lines(label: &str, persistence_complete: bool) -> String {
    let mut lines = String::new();
    if !persistence_complete {
        lines.push_str("the journal did not hold every event of this turn\n");
    }
    if label == "cancelled" {
        lines.push_str("a cancelled turn's provider usage is unknown\n");
    }
    lines
}

/// Projection losses. A row SQLite refused keeps the store-write sentence and
/// its result code. A loss with no code, such as the usage hub's bool or a
/// telemetry string, is reported with its own message.
fn projection_lines(db_path: Option<&Path>, projections: &[DroppedWrite]) -> String {
    if projections.is_empty() {
        return String::new();
    }
    let mut lines = String::new();
    if projections.iter().any(|write| write.has_sqlite_code()) {
        lines.push_str(
            "store write failed — a turn-end projection for this execution is incomplete\n",
        );
    }
    lines.push_str(&dropped_write_report(db_path, projections));
    lines
}

fn emit_warning(text: &str) {
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        if line.starts_with(' ') {
            eprintln!("{line}");
        } else {
            eprintln!("  {} {line}", "⚠".yellow());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use stella_protocol::AgentEvent;
    use stella_store::Store;
    use stella_tools::ToolRegistry;

    use super::{TurnOutcomeRecord, close_turn};

    fn config() -> crate::config::Config {
        crate::config::Config::for_tests(crate::config::PROVIDERS[0].clone(), "m".into())
    }

    fn close_on(store: Arc<Store>, id: i64, label: &str, persistence_complete: bool) -> String {
        let root = tempfile::tempdir().expect("root");
        let registry = ToolRegistry::new(root.path().to_path_buf());
        close_turn(
            &config(),
            &None,
            &Some((store, id)),
            &registry,
            None,
            TurnOutcomeRecord {
                label,
                cost_usd: 0.0,
                persistence_complete,
            },
        )
    }

    fn close_memory(label: &str, persistence_complete: bool) -> String {
        let store = Arc::new(Store::in_memory().expect("store"));
        let id = store
            .begin_execution("run", "prompt", "anthropic", "claude")
            .expect("execution");
        close_on(store, id, label, persistence_complete)
    }

    /// A cancelled turn whose writes landed. The provider total is unknown,
    /// and the warning has to say that instead of claiming a store write failed.
    #[test]
    fn a_cancelled_turn_whose_writes_landed_does_not_say_a_store_write_failed() {
        let warning = close_memory("cancelled", true);
        assert!(!warning.contains("store write failed"), "{warning}");
        assert!(warning.contains("cancelled"), "{warning}");
        assert!(warning.contains("usage"), "{warning}");
    }

    /// A completed turn whose journal missed an event. The warning names the
    /// journal. It does not claim a store write failed.
    #[test]
    fn a_lossy_journal_names_the_journal() {
        let warning = close_memory("completed", false);
        assert!(!warning.contains("store write failed"), "{warning}");
        assert!(warning.contains("journal"), "{warning}");
        assert!(warning.contains("event"), "{warning}");
    }

    /// A refused audit write still names the SQLite code.
    #[test]
    fn a_refused_audit_write_still_names_its_code() {
        let store = Arc::new(Store::in_memory().expect("store"));
        let id = store
            .begin_execution("run", "p", "anthropic", "claude")
            .expect("execution");
        let root = tempfile::tempdir().expect("root");
        let registry = ToolRegistry::new(root.path().to_path_buf());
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
            .expect("occupy the seq");
        let warning = close_turn(
            &config(),
            &None,
            &Some((store, id)),
            &registry,
            None,
            TurnOutcomeRecord {
                label: "completed",
                cost_usd: 0.0,
                persistence_complete: true,
            },
        );
        assert!(warning.contains("store write failed"), "{warning}");
        assert!(warning.contains("MCP usage"), "{warning}");
        assert!(warning.contains("ConstraintViolation"), "{warning}");
    }

    /// A tool-call projection that SQLite refuses is reported with that error,
    /// and it is not counted as an audit-record hole.
    #[test]
    fn a_refused_tool_call_projection_is_reported_with_its_error() {
        let root = tempfile::tempdir().expect("workspace");
        let store = Arc::new(Store::open(root.path()).expect("store"));
        let id = store
            .begin_execution("run", "prompt", "anthropic", "claude")
            .expect("execution");
        assert!(crate::agent::persist_event(
            &store,
            id,
            0,
            &AgentEvent::ToolStart {
                call: stella_protocol::ToolCall {
                    call_id: "c1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({"path": "a.rs"}),
                },
                sub_agent_id: None,
                task_id: None,
            },
            "anthropic",
        ));
        let path = store.db_path().expect("file store").to_path_buf();
        let conn = rusqlite::Connection::open(&path).expect("second connection");
        conn.execute_batch("DROP TABLE tool_calls;")
            .expect("drop the projection table");
        drop(conn);

        let before = crate::agent::audit_writes::dropped_audit_writes();
        let warning = close_on(Arc::clone(&store), id, "completed", true);
        assert_eq!(
            crate::agent::audit_writes::dropped_audit_writes(),
            before,
            "a projection miss is not an audit-record hole"
        );
        assert!(warning.contains("tool calls"), "{warning}");
        assert!(warning.contains("store write failed"), "{warning}");
        // A second connection dropping the table surfaces either the missing
        // table or a schema change on the store's cached statement.
        assert!(
            warning.contains("no such table")
                || warning.contains("SchemaChanged")
                || warning.contains("schema has changed"),
            "{warning}"
        );
    }
}
