//! The hasher of str0m's internal per-stream maps (send and receive streams, stats, payloaders,
//! sequence-number lookups).
//!
//! By default it is `std`'s `RandomState`, a new one per map, exactly as `HashMap::new()`. A
//! simulation or test that must run the same in every process asks for keys derived from a seed
//! with [`set_map_hash_seed`]: the maps' iteration order, and with it the pacer's and pollers'
//! tie-breaks between streams, then follows the seed.

use std::cell::Cell;
use std::collections::hash_map::{DefaultHasher, RandomState};
use std::hash::{BuildHasher, Hasher};

thread_local! {
    static SEED: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Makes the internal per-stream maps created from now on, on this thread, hash with keys
/// derived from `seed`; `None` restores `std`'s random keys (the default).
///
/// For reproducible simulations and tests only. Never set it for a production `Rtc`: the receive
/// maps are keyed by the remote peer's SSRCs, and keys a peer can predict let it pick colliding
/// ones.
pub fn set_map_hash_seed(seed: Option<u64>) {
    SEED.with(|s| s.set(seed));
}

/// `std`'s `HashMap` with [`MapHasher`].
pub(crate) type HashMap<K, V> = std::collections::HashMap<K, V, MapHasher>;

/// `RandomState` (the default), or keys derived from the seed set on the creating thread.
#[derive(Clone, Debug)]
pub(crate) enum MapHasher {
    Random(RandomState),
    Seeded(u64),
}

impl Default for MapHasher {
    fn default() -> Self {
        match SEED.with(Cell::get) {
            Some(seed) => MapHasher::Seeded(seed),
            None => MapHasher::Random(RandomState::new()),
        }
    }
}

impl BuildHasher for MapHasher {
    type Hasher = DefaultHasher;

    fn build_hasher(&self) -> DefaultHasher {
        match self {
            MapHasher::Random(r) => r.build_hasher(),
            MapHasher::Seeded(seed) => {
                let mut h = DefaultHasher::new();
                h.write_u64(*seed);
                h
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn order(seed: Option<u64>) -> Vec<u32> {
        set_map_hash_seed(seed);
        let mut m: HashMap<u32, ()> = HashMap::default();
        for k in 0..64 {
            m.insert(k * 7919, ());
        }
        set_map_hash_seed(None);
        m.keys().copied().collect()
    }

    #[test]
    fn a_seed_fixes_the_order_and_none_is_random_state() {
        assert_eq!(order(Some(44)), order(Some(44)));
        assert_ne!(order(Some(44)), order(Some(45)));
        assert!(matches!(MapHasher::default(), MapHasher::Random(_)));
    }
}
