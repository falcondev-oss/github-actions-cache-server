//! A string-keyed map split into shards, each behind its own lock, so concurrent requests on
//! many cores don't all bounce one lock's cache line.

use std::collections::HashMap;
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// The top bits of a key's hash pick its shard.
const SHARD_BITS: u32 = 4;
const SHARDS: usize = 1 << SHARD_BITS;
/// Bytes of a key's end that pick its shard: the random part of tokens and object names.
const SHARD_KEY_BYTES: usize = 32;

#[derive(Debug)]
pub(crate) struct Sharded<V>(Box<[RwLock<HashMap<String, V>>; SHARDS]>);

impl<V> Default for Sharded<V> {
    fn default() -> Self {
        Self(Box::new(std::array::from_fn(|_| RwLock::default())))
    }
}

impl<V> Sharded<V> {
    /// Up to `total` entries across all shards.
    pub(crate) const fn capacity_per_shard(total: usize) -> usize {
        total.div_ceil(SHARDS)
    }

    fn shard(&self, key: &str) -> &RwLock<HashMap<String, V>> {
        // FNV-1a over the end of the key; cheap, and the keys end in random bytes.
        let bytes = key.as_bytes();
        let tail = bytes
            .get(bytes.len().saturating_sub(SHARD_KEY_BYTES)..)
            .unwrap_or_default();
        let hash = tail.iter().fold(0xCBF2_9CE4_8422_2325_u64, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3)
        });
        let index = usize::try_from(hash >> (u64::BITS - SHARD_BITS)).unwrap_or_default();
        let [first, ..] = &*self.0;
        self.0.get(index).unwrap_or(first)
    }

    /// The shard of `key`, for reading. The maps hold no invariant a panicking holder could break.
    pub(crate) fn read(&self, key: &str) -> RwLockReadGuard<'_, HashMap<String, V>> {
        self.shard(key)
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The shard of `key`, for writing.
    pub(crate) fn write(&self, key: &str) -> RwLockWriteGuard<'_, HashMap<String, V>> {
        self.shard(key)
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps the entries of every shard that `keep` accepts.
    pub(crate) fn retain(&self, mut keep: impl FnMut(&String, &mut V) -> bool) {
        for shard in &*self.0 {
            shard
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(&mut keep);
        }
    }
}
