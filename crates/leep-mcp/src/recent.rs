//! A map that keeps the entries last written and forgets the oldest.

use std::borrow::Borrow;
use std::collections::VecDeque;

/// At most `MAX` entries, oldest first. Looked up by a scan: `MAX` is small
/// and a lookup stands beside a request to the server.
pub(crate) struct Recent<K, V, const MAX: usize>(VecDeque<(K, V)>);

impl<K, V, const MAX: usize> Default for Recent<K, V, MAX> {
    fn default() -> Self {
        Recent(VecDeque::new())
    }
}

impl<K: Eq, V, const MAX: usize> Recent<K, V, MAX> {
    pub(crate) fn get<Q: Eq + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        self.0.iter().find(|(k, _)| k.borrow() == key).map(|e| &e.1)
    }

    pub(crate) fn remove<Q: Eq + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        let at = self.0.iter().position(|(k, _)| k.borrow() == key)?;
        self.0.remove(at).map(|e| e.1)
    }

    /// `key` is now the newest entry.
    pub(crate) fn insert(&mut self, key: K, value: V) {
        self.remove(&key);
        self.0.push_back((key, value));
        if self.0.len() > MAX {
            self.0.pop_front();
        }
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.0.iter().map(|e| &e.1)
    }

    /// Forget the oldest entry.
    pub(crate) fn pop_oldest(&mut self) -> Option<(K, V)> {
        self.0.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_written_goes_first() {
        let mut m = Recent::<String, u8, 2>::default();
        m.insert("a".into(), 1);
        m.insert("b".into(), 2);
        m.insert("a".into(), 3);
        m.insert("c".into(), 4);
        assert_eq!(m.get("b"), None);
        assert_eq!((m.get("a"), m.get("c")), (Some(&3), Some(&4)));
        assert_eq!(m.values().copied().collect::<Vec<_>>(), [3, 4]);
        assert_eq!((m.remove("a"), m.remove("a")), (Some(3), None));
    }
}
