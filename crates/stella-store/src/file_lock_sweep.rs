// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Oxagen, Inc. Commercial licensing: licensing@oxagen.sh

//! Age sweep for cooperative file claims.
//!
//! A row past the cutoff is deleted when its holder has no pid or that pid
//! is dead. A live pid is kept. `acquired_at` is left as stored. Moving it
//! on re-acquire would hide a dead process that reused the holder string.

use rusqlite::{TransactionBehavior, params};

use crate::{Result, Store};

pub(super) fn prune_stale_file_locks(store: &Store, max_age_secs: u64) -> Result<usize> {
    // Immediate, so a second process cannot take the path mid-check.
    let mut conn = store.lock();
    conn.transaction_with_behavior(TransactionBehavior::Immediate, |tx| {
        let aged = claims_older_than(&tx, max_age_secs)?;
        let mut deleted = 0;
        for (path, holder) in aged {
            if holder_is_live(&holder) {
                continue;
            }
            deleted += tx.execute("DELETE FROM file_locks WHERE path = ?", params![path])?;
        }
        tx.commit()?;
        Ok(deleted)
    })
}

fn claims_older_than(
    tx: &rusqlite::Transaction<'_>,
    max_age_secs: u64,
) -> Result<Vec<(String, String)>> {
    let mut stmt =
        tx.prepare("SELECT path, holder FROM file_locks WHERE acquired_at < datetime('now', ?)")?;
    let rows = stmt.query_map(params![format!("-{max_age_secs} seconds")], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut claims = Vec::new();
    for row in rows {
        claims.push(row?);
    }
    Ok(claims)
}

/// `true` when `holder` names a pid that is still running.
fn holder_is_live(holder: &str) -> bool {
    crate::holder_pid(holder).is_some_and(crate::sessions::pid_alive)
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use crate::Store;

    fn insert_aged(store: &Store, path: &str, holder: &str, age: &str) {
        store
            .lock()
            .execute(
                "INSERT INTO file_locks (path, holder, acquired_at) \
                 VALUES (?, ?, datetime('now', ?))",
                params![path, holder, age],
            )
            .unwrap();
    }

    #[test]
    fn live_pid_older_than_the_cutoff_is_kept() {
        let store = Store::in_memory().unwrap();
        let holder = format!("ses-1-{}/lead", std::process::id());
        insert_aged(&store, "src/live.rs", &holder, "-7 hours");

        assert_eq!(store.prune_stale_file_locks(6 * 3600).unwrap(), 0);
        assert_eq!(
            store.file_lock_holder("src/live.rs").unwrap().as_deref(),
            Some(holder.as_str())
        );
        assert!(
            !store
                .acquire_file_lock("src/live.rs", "other-holder")
                .unwrap()
        );
    }

    #[test]
    fn dead_pid_older_than_the_cutoff_is_deleted() {
        let store = Store::in_memory().unwrap();
        // 4294967294 does not fit `pid_t`, so it reads as dead.
        insert_aged(&store, "src/dead.rs", "fleet-1-4294967294/t9", "-7 hours");

        assert_eq!(store.prune_stale_file_locks(6 * 3600).unwrap(), 1);
        assert!(
            store
                .acquire_file_lock("src/dead.rs", "next-holder")
                .unwrap()
        );
    }

    #[test]
    fn unparsable_holder_older_than_the_cutoff_is_deleted() {
        let store = Store::in_memory().unwrap();
        insert_aged(&store, "src/stale.rs", "dead", "-2 hours");

        assert_eq!(store.prune_stale_file_locks(3600).unwrap(), 1);
        assert_eq!(store.file_lock_holder("src/stale.rs").unwrap(), None);
    }

    #[test]
    fn fresh_live_pid_is_kept() {
        let store = Store::in_memory().unwrap();
        let holder = format!("ses-1-{}/lead", std::process::id());
        assert!(store.acquire_file_lock("src/fresh.rs", &holder).unwrap());

        assert_eq!(store.prune_stale_file_locks(6 * 3600).unwrap(), 0);
        assert_eq!(
            store.file_lock_holder("src/fresh.rs").unwrap().as_deref(),
            Some(holder.as_str())
        );
    }
}
