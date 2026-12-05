//! Read-only WAL connection leasing guard for [`ReadPool`].

use rusqlite::Connection;
use std::sync::MutexGuard;

use crate::{ReadPool, lock};

impl ReadPool {
    pub(crate) fn lease(&self) -> Option<MutexGuard<'_, Connection>> {
        let n = self.slots.len();
        if n == 0 {
            return None;
        }
        let start = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % n;
        for k in 0..n {
            let Some(slot) = self.slots.get((start + k) % n) else {
                continue;
            };
            match slot.try_lock() {
                Ok(guard) => return Some(guard),
                Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
        }
        self.slots.get(start).map(lock)
    }
}

/// A connection leased for ONE read-only `ObjectStore` call.
///
/// A pooled lease runs inside one deferred read transaction, so every statement of the call sees
/// the SAME WAL snapshot: a `head_refs_synced` check and the `head_*` queries it guards can never
/// lease (`:memory:`, or `BEGIN` failed) uses autocommit, serialized by the writer mutex.
pub(crate) struct ReadConn<'a> {
    pub(crate) guard: MutexGuard<'a, Connection>,
    pub(crate) in_read_tx: bool,
}

impl std::ops::Deref for ReadConn<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.guard
    }
}

impl Drop for ReadConn<'_> {
    fn drop(&mut self) {
        if self.in_read_tx {
            // A read-only transaction has nothing to persist. If ending it fails, the next lease
            // of this slot sees `!is_autocommit()` and rolls it back before reuse.
            let _ = self.guard.execute_batch("ROLLBACK");
        }
    }
}
