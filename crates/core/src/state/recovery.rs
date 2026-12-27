use crate::error::StoreError;
use crate::state::StateStore;

/// Marks any previously `running` sessions as `interrupted` during startup so the CLI
/// and resume engine accurately reflect prior crashes or cable disconnects.
pub fn mark_stale_running_sessions(store: &StateStore) -> Result<usize, StoreError> {
    let now = jiff::Timestamp::now().as_second();
    store.with_conn(|conn| {
        let count = conn.execute(
            "UPDATE sync_sessions
             SET status = 'interrupted',
                 last_heartbeat = ?1,
                 error_summary = COALESCE(error_summary, 'process exited or disconnected before completion')
             WHERE status = 'running'",
            rusqlite::params![now],
        )?;
        Ok(count)
    })
}
