use std::collections::HashMap;

pub(crate) mod command;
pub(crate) mod convert;
pub(crate) mod ctx;
pub(crate) mod dispatch;
#[cfg(test)]
pub(crate) mod fake_picker;
pub(crate) mod pair;
pub(crate) mod setup;

/// Drops map entries that no longer match, then releases the capacity `retain`
/// left idle: once half the table sits empty it shrinks to the live length.
pub(crate) fn shrink_map<K, V, F, S>(map: &mut HashMap<K, V, S>, keep: F)
where
    K: Eq + std::hash::Hash,
    S: std::hash::BuildHasher,
    F: Fn(&K, &V) -> bool,
{
    map.retain(|k, v| keep(k, v));
    if map.len() * 2 <= map.capacity() {
        map.shrink_to_fit();
    }
}

/// Drops vector items that no longer match, then releases the capacity `retain`
/// left idle: once half of it sits empty the vec is truncated and shrunk to the
/// live length. No `Clone` needed, so it also serves vecs of non-cloneable
/// handles.
pub(crate) fn shrink_vec<T, F>(vec: &mut Vec<T>, keep: F)
where
    F: Fn(&T) -> bool,
{
    vec.retain(keep);
    if vec.len() * 2 <= vec.capacity() {
        let live = vec.len();
        vec.truncate(live);
        vec.shrink_to(live);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrink_map_releases_capacity_when_half_idle() {
        let mut map: HashMap<String, u64> = HashMap::new();
        for i in 0..2000 {
            map.insert(format!("k{i}"), i);
        }
        let before = map.capacity();
        shrink_map(&mut map, |_, v| *v < 10);
        assert_eq!(map.len(), 10);
        assert!(
            map.capacity() * 2 < before,
            "capacity {} after vs {before} before",
            map.capacity()
        );
    }

    #[test]
    fn shrink_vec_releases_capacity_when_half_idle() {
        let mut vec: Vec<u64> = Vec::new();
        for i in 0..1000 {
            vec.push(i);
        }
        let before = vec.capacity();
        shrink_vec(&mut vec, |v| *v < 10);
        assert_eq!(vec.len(), 10);
        assert!(vec.capacity() < before);
    }

    #[test]
    fn shrink_vec_keeps_capacity_while_mostly_live() {
        let mut vec: Vec<u64> = Vec::new();
        for i in 0..100 {
            vec.push(i);
        }
        let before = vec.capacity();
        shrink_vec(&mut vec, |v| *v != 0);
        assert_eq!(vec.capacity(), before);
    }
}