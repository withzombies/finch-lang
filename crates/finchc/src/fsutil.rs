//! Names for files that one build writes and renames or removes. A folder for
//! such files is a [`crate::live::ScopedDir`].

use std::sync::atomic::{AtomicU64, Ordering};

/// `prefix` followed by the process and a number that this process uses once.
pub fn unique_name(prefix: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{}-{sequence}", std::process::id())
}
