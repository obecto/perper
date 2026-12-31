//! Finding the files of a version that hold keys of a range.

use std::collections::BTreeMap;

use crate::codec::DurableKey;
use crate::files::DataFile;

/// Finds files by partition and key.
#[derive(Debug)]
pub(crate) struct FileIndex {
    /// The files with rows of a single partition.
    by_partition: BTreeMap<String, KeyTree>,
    /// The files with rows of several partitions.
    mixed: KeyTree,
}

impl FileIndex {
    pub(crate) fn new<K: DurableKey>(files: &[(DataFile<K>, i64)]) -> Self {
        let mut single: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        let mut mixed = Vec::new();
        for (position, (file, _)) in files.iter().enumerate() {
            if file.min_partition == file.max_partition {
                single
                    .entry(&file.min_partition)
                    .or_default()
                    .push(position);
            } else {
                mixed.push(position);
            }
        }
        let trees = single
            .into_iter()
            .map(|(name, positions)| (name.to_owned(), KeyTree::new(files, positions)));
        Self {
            by_partition: trees.collect(),
            mixed: KeyTree::new(files, mixed),
        }
    }

    /// The files whose keys can lie between two keys, both included, in their
    /// given order. Files that have only other partitions than the given ones
    /// are left out. The partitions are distinct.
    pub(crate) fn between<'a, K: DurableKey>(
        &self,
        files: &'a [(DataFile<K>, i64)],
        partitions: &[String],
        first: &K,
        last: &K,
    ) -> Vec<&'a DataFile<K>> {
        let single = partitions
            .iter()
            .filter_map(|name| self.by_partition.get(name));
        let mut found = Vec::new();
        for tree in single.chain([&self.mixed]) {
            tree.visit(files, (first, last), 0..tree.order.len(), &mut found);
        }
        found.sort_unstable();
        found
            .into_iter()
            .map(|position| &files[position].0)
            .collect()
    }
}

/// The order of files by their smallest key, as a balanced search tree that
/// knows the greatest key below every node.
///
/// The root of `order[low..high]` is its middle, and its children are the roots
/// of the two halves beside it.
#[derive(Debug)]
struct KeyTree {
    /// Positions of files.
    order: Vec<usize>,
    /// For every node, the file with the greatest key in its subtree.
    furthest: Vec<usize>,
}

impl KeyTree {
    fn new<K: DurableKey>(files: &[(DataFile<K>, i64)], positions: Vec<usize>) -> Self {
        let mut order = positions;
        order.sort_by(|a, b| files[*a].0.min_key.cmp(&files[*b].0.min_key));
        let mut furthest = order.clone();
        add_furthest(files, &order, &mut furthest);
        Self { order, furthest }
    }

    /// Adds the positions of the files of some nodes that can hold keys
    /// between two keys.
    fn visit<K: DurableKey>(
        &self,
        files: &[(DataFile<K>, i64)],
        (first, last): (&K, &K),
        nodes: std::ops::Range<usize>,
        found: &mut Vec<usize>,
    ) {
        if nodes.is_empty() {
            return;
        }
        let root = nodes.start + nodes.len() / 2;
        if files[self.furthest[root]].0.max_key < *first {
            return;
        }
        self.visit(files, (first, last), nodes.start..root, found);
        let file = &files[self.order[root]].0;
        if file.min_key > *last {
            return;
        }
        if file.max_key >= *first {
            found.push(self.order[root]);
        }
        self.visit(files, (first, last), root + 1..nodes.end, found);
    }
}

/// Fills in the subtree of `order` and returns the file with its greatest key.
fn add_furthest<K: DurableKey>(
    files: &[(DataFile<K>, i64)],
    order: &[usize],
    furthest: &mut [usize],
) -> Option<usize> {
    let root = order.len() / 2;
    let own = *order.get(root)?;
    let left = add_furthest(files, &order[..root], &mut furthest[..root]);
    let right = add_furthest(files, &order[root + 1..], &mut furthest[root + 1..]);
    let children = left.into_iter().chain(right);
    let greatest = children.fold(own, |greatest, child| {
        if files[child].0.max_key > files[greatest].0.max_key {
            child
        } else {
            greatest
        }
    });
    furthest[root] = greatest;
    Some(greatest)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn file(number: usize, min_key: i64, max_key: i64) -> (DataFile<i64>, i64) {
        let file = DataFile {
            path: number.to_string(),
            physical: None,
            size_bytes: 1,
            sha256: None,
            rows: 1,
            min_key,
            max_key,
            min_partition: "p".into(),
            max_partition: "p".into(),
        };
        (file, 0)
    }

    /// What a search without an index finds.
    fn by_walking<'a>(
        files: &'a [(DataFile<i64>, i64)],
        partitions: &[String],
        first: i64,
        last: i64,
    ) -> Vec<&'a DataFile<i64>> {
        let all = files.iter().map(|(file, _)| file);
        let is_mixed = |file: &DataFile<i64>| file.min_partition != file.max_partition;
        all.filter(|file| file.min_key <= last && file.max_key >= first)
            .filter(|file| is_mixed(file) || partitions.contains(&file.min_partition))
            .collect()
    }

    #[test]
    fn the_index_finds_the_same_files_in_the_same_order() {
        let mut state = 7_u64;
        let mut below = |limit: i64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            i64::try_from(state >> 33).unwrap() % limit
        };
        for count in (0..40).chain([500]) {
            let mut files: Vec<_> = (0..count)
                .map(|number| {
                    let start = below(100);
                    let length = if number % 11 == 0 { 100 } else { 8 };
                    file(number, start, start + below(length))
                })
                .collect();
            if count > 5 {
                files[1] = file(1, i64::MIN, i64::MIN);
                files[3] = file(3, i64::MAX, i64::MAX);
                files[4] = file(4, i64::MIN, i64::MAX);
            }
            // Files of one partition and of several take turns.
            let of = |number: usize| [("p", "p"), ("q", "q"), ("p", "r"), ("r", "r")][number % 4];
            for (number, (file, _)) in files.iter_mut().enumerate() {
                let (min, max) = of(number * 7 / 3);
                file.min_partition = min.into();
                file.max_partition = max.into();
            }
            let index = FileIndex::new(&files);
            let edges = [
                (i64::MIN, i64::MAX),
                (i64::MIN, i64::MIN),
                (i64::MAX, i64::MAX),
            ];
            let short = (-2..210).flat_map(|first| [0, 1, 30].map(|more| (first, first + more)));
            for (first, last) in edges.into_iter().chain(short) {
                for names in [&[][..], &["p"], &["q"], &["absent"], &["p", "q", "r"]] {
                    let names: Vec<String> = names.iter().map(|name| (*name).into()).collect();
                    assert_eq!(
                        index.between(&files, &names, &first, &last),
                        by_walking(&files, &names, first, last),
                        "{count} files, {names:?}, {first} to {last}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_short_range_among_many_files_is_found_quickly() {
        const FILES: i64 = 63_000;
        // One file spans everything, which must not make the search a walk.
        let files: Vec<_> = (0..FILES)
            .map(|number| match number {
                0 => file(0, 0, FILES * 10),
                _ => file(number as usize, number * 10, number * 10 + 12),
            })
            .collect();
        let wanted = ["p".to_owned()];
        let began = Instant::now();
        let index = FileIndex::new(&files);
        let built = began.elapsed();
        let ranges: Vec<_> = (0..FILES)
            .step_by(630)
            .map(|start| start * 10 + 5)
            .collect();
        let shortest = |search: &dyn Fn(i64) -> usize| {
            let run = || {
                let began = Instant::now();
                let found: usize = ranges.iter().map(|first| search(*first)).sum();
                (began.elapsed(), found)
            };
            (0..5).map(|_| run()).min().unwrap()
        };
        let indexed =
            shortest(&|first| index.between(&files, &wanted, &first, &(first + 20)).len());
        let walked = shortest(&|first| by_walking(&files, &wanted, first, first + 20).len());
        println!("built in {built:?}, 100 searches: {indexed:?} instead of {walked:?}");
        assert_eq!(indexed.1, walked.1);
        assert!(indexed.0 * 20 < walked.0, "{indexed:?}, {walked:?}");
    }

    /// Files of other partitions with the same keys cost nothing.
    #[test]
    fn a_partition_among_many_is_found_without_the_others() {
        let files: Vec<_> = (0..5000)
            .map(|number| {
                let (mut file, version) = file(number, 0, 100);
                file.min_partition = format!("p{number:04}");
                file.max_partition.clone_from(&file.min_partition);
                (file, version)
            })
            .collect();
        let index = FileIndex::new(&files);
        assert_eq!(index.by_partition.len(), 5000);
        assert!(
            index
                .by_partition
                .values()
                .all(|tree| tree.order.len() == 1)
        );
        let found = index.between(&files, &["p0042".to_owned()], &5, &6);
        assert_eq!(found, [&files[42].0]);
    }
}
