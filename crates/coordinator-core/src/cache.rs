//! Pure snapshot of a cached value for template rendering without Tokio or clock handles.

use time::OffsetDateTime;

/// A borrowed cached value together with when it was fetched and its age in whole seconds.
#[derive(Debug, Clone, Copy)]
pub struct CachedEntryRef<'a, V> {
    pub value: &'a V,
    pub fetched_at: OffsetDateTime,
    pub age_secs: u64,
}

/// Read-only view of a [`RefreshCache`](https://docs.rs) entry.
#[derive(Debug, Clone, Copy)]
pub struct CacheSnapshot<'a, V> {
    pub latest: Option<CachedEntryRef<'a, V>>,
    pub refreshing: bool,
}

impl<'a, V> CacheSnapshot<'a, V> {
    pub fn value(&self) -> Option<&'a V> {
        self.latest.as_ref().map(|entry| entry.value)
    }
}
