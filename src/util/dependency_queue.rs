//! A graph-like structure used to represent a set of dependencies and in what
//! order they should be built.
//!
//! This structure is used to store the dependency graph and dynamically update
//! it to figure out when a dependency should be built.
//!
//! Dependencies in this queue are represented as a (node, edge) pair. This is
//! used to model nodes which produce multiple outputs at different times but
//! some nodes may only require one of the outputs and can start before the
//! whole node is finished.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::hash::Hash;

use cargo_util::collections::{HashMap, HashSet};

/// A node that is ready to dequeue.
///
/// Ordering is dirty tier first, then critical-path weight, then the
/// caller-provided tiebreak (lower first). The insertion id is only a final
/// deterministic fallback when two nodes share all three components.
/// `BinaryHeap` pops the greatest element, so the tiebreak/id comparisons
/// are reversed relative to scheduling order.
#[derive(Debug, Eq, PartialEq)]
struct ReadyEntry {
    dirty: bool,
    weight: usize,
    tiebreak: usize,
    id: usize,
}

impl Ord for ReadyEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dirty
            .cmp(&other.dirty)
            .then_with(|| self.weight.cmp(&other.weight))
            .then_with(|| other.tiebreak.cmp(&self.tiebreak))
            .then_with(|| other.id.cmp(&self.id))
    }
}

impl PartialOrd for ReadyEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug)]
pub struct DependencyQueue<N: Hash + Eq, E: Hash + Eq, V> {
    /// A list of all known keys to build.
    ///
    /// The value of the hash map is list of dependencies which still need to be
    /// built before the package can be built. Note that the set is dynamically
    /// updated as more dependencies are built.
    dep_map: HashMap<N, (HashSet<(N, E)>, V)>,

    /// A reverse mapping of a package to all packages that depend on that
    /// package.
    ///
    /// This map is statically known and does not get updated throughout the
    /// lifecycle of the `DependencyQueue`.
    ///
    /// This is sort of like a `HashMap<(N, E), HashSet<N>>` map, but more
    /// easily indexable with just an `N`
    reverse_dep_map: HashMap<N, HashMap<E, HashSet<N>>>,

    /// The relative priority of this package as `(dirty tier, critical-path
    /// weight, tiebreak)`, ordered so higher values schedule sooner.
    priority: HashMap<N, (bool, usize, usize)>,

    /// An expected cost for building this package. Used to determine priority.
    cost: HashMap<N, usize>,

    /// Primary scheduling tier for each node: dirty nodes dequeue before
    /// fresh nodes regardless of their critical-path weights.
    dirty: HashMap<N, bool>,

    /// Deterministic tiebreak for each node. Lower values dequeue first;
    /// callers should pass a stable, unique value (the job queue passes
    /// `UnitIndex`).
    tiebreak: HashMap<N, usize>,

    /// Insertion sequence IDs, used as the heap's node identity and as the
    /// fallback ordering after `tiebreak`.
    ids: HashMap<N, usize>,

    /// Keys by insertion ID. This is how a heap entry (which contains only
    /// the integer ID) recovers its key on dequeue without scanning or
    /// cloning a key per comparison. Entries are taken on dequeue.
    keys: Vec<Option<N>>,

    /// Nodes whose dependencies have all finished, ordered by
    /// `(dirty, weight, tiebreak, id)`. Pushed when a node's dependency
    /// set empties (initially-ready nodes are seeded by `queue_finished`,
    /// once weights exist; later ones by `finish`).
    ready: BinaryHeap<ReadyEntry>,
}

impl<N: Hash + Eq, E: Hash + Eq, V> Default for DependencyQueue<N, E, V> {
    fn default() -> DependencyQueue<N, E, V> {
        DependencyQueue::new()
    }
}

impl<N: Hash + Eq, E: Hash + Eq, V> DependencyQueue<N, E, V> {
    /// Creates a new dependency queue with 0 packages.
    pub fn new() -> DependencyQueue<N, E, V> {
        DependencyQueue {
            dep_map: HashMap::default(),
            reverse_dep_map: HashMap::default(),
            priority: HashMap::default(),
            cost: HashMap::default(),
            dirty: HashMap::default(),
            tiebreak: HashMap::default(),
            ids: HashMap::default(),
            keys: Vec::new(),
            ready: BinaryHeap::new(),
        }
    }
}

impl<N: Hash + Eq + Clone, E: Eq + Hash + Clone, V> DependencyQueue<N, E, V> {
    /// Adds a new node and its dependencies to this queue.
    ///
    /// The `key` specified is a new node in the dependency graph, and the node
    /// depend on all the dependencies iterated by `dependencies`. Each
    /// dependency is a node/edge pair, where edges can be thought of as
    /// productions from nodes (aka if it's just `()` it's just waiting for the
    /// node to finish).
    ///
    /// An optional `value` can also be associated with `key` which is reclaimed
    /// when the node is ready to go.
    ///
    /// The cost parameter can be used to hint at the relative cost of building
    /// this node. This implementation does not care about the units of this value, so
    /// the calling code is free to use whatever they'd like. In general, higher cost
    /// nodes are expected to take longer to build.
    ///
    /// `dirty` selects the primary scheduling tier (dirty before fresh) and
    /// `tiebreak` orders nodes that tie on tier and weight (lower first).
    /// The priority returned by `dequeue` is `(dirty, weight, tiebreak)`.
    pub fn queue(
        &mut self,
        key: N,
        value: V,
        dependencies: impl IntoIterator<Item = (N, E)>,
        cost: usize,
        dirty: bool,
        tiebreak: usize,
    ) {
        assert!(!self.dep_map.contains_key(&key));

        let id = self.keys.len();
        self.keys.push(Some(key.clone()));
        self.ids.insert(key.clone(), id);
        self.dirty.insert(key.clone(), dirty);
        self.tiebreak.insert(key.clone(), tiebreak);

        let mut my_dependencies = HashSet::default();
        for (dep, edge) in dependencies {
            my_dependencies.insert((dep.clone(), edge.clone()));
            self.reverse_dep_map
                .entry(dep)
                .or_insert_with(HashMap::default)
                .entry(edge)
                .or_insert_with(HashSet::default)
                .insert(key.clone());
        }
        self.dep_map.insert(key.clone(), (my_dependencies, value));
        self.cost.insert(key, cost);
    }

    /// All nodes have been added, calculate some internal metadata and prepare
    /// for `dequeue`.
    ///
    /// Each node's priority is its critical-path weight: its own cost plus
    /// the largest weight among its direct dependents (recursively), i.e.
    /// the weighted longest chain of dependents that cannot start until
    /// this node finishes. Scheduling ready nodes by this weight starts
    /// long-pole dependencies as early as possible.
    pub fn queue_finished(&mut self) {
        // Iterative post-order traversal (explicit stack) so very deep
        // dependency chains cannot overflow the call stack.
        fn compute_weights<N: Hash + Eq + Clone, E: Hash + Eq + Clone>(
            reverse_dep_map: &HashMap<N, HashMap<E, HashSet<N>>>,
            cost: &HashMap<N, usize>,
        ) -> HashMap<N, usize> {
            let mut memo: HashMap<N, usize> = HashMap::default();
            let mut visiting: HashSet<N> = HashSet::default();
            for start in cost.keys() {
                if memo.contains_key(start) {
                    continue;
                }
                // Stack of (node, expanded): expanded=false first visit,
                // true after all dependents have been processed.
                let mut stack: Vec<(N, bool)> = vec![(start.clone(), false)];
                while let Some((key, expanded)) = stack.pop() {
                    if memo.contains_key(&key) {
                        continue;
                    }
                    if expanded {
                        visiting.remove(&key);
                        let max_dependent = reverse_dep_map
                            .get(&key)
                            .into_iter()
                            .flat_map(|it| it.values())
                            .flatten()
                            .map(|dep| memo[dep])
                            .max()
                            .unwrap_or(0);
                        let weight = cost[&key] + max_dependent;
                        memo.insert(key, weight);
                    } else {
                        assert!(visiting.insert(key.clone()), "cycle in DependencyQueue");
                        stack.push((key.clone(), true));
                        if let Some(dependents) = reverse_dep_map.get(&key) {
                            for dep in dependents.values().flatten() {
                                if !memo.contains_key(dep) {
                                    stack.push((dep.clone(), false));
                                }
                            }
                        }
                    }
                }
            }
            memo
        }

        let weights = compute_weights(&self.reverse_dep_map, &self.cost);
        let mut priority = HashMap::default();
        for (key, weight) in weights {
            let dirty = self.dirty.get(&key).copied().unwrap_or(false);
            let tiebreak = self.tiebreak.get(&key).copied().unwrap_or(usize::MAX);
            priority.insert(key, (dirty, weight, tiebreak));
        }
        self.priority = priority;

        // Seed the ready heap with every currently-ready node. Clearing
        // first makes repeated `queue_finished` calls idempotent instead
        // of duplicating entries for nodes that are still ready.
        self.ready.clear();
        for (id, key) in self.keys.iter().enumerate() {
            let Some(key) = key else {
                continue;
            };
            let Some((deps, _)) = self.dep_map.get(key) else {
                continue;
            };
            if deps.is_empty() {
                let (dirty, weight, tiebreak) = self.priority[key];
                self.ready.push(ReadyEntry {
                    dirty,
                    weight,
                    tiebreak,
                    id,
                });
            }
        }
    }

    /// Dequeues a package that is ready to be built.
    ///
    /// A package is ready to be built when it has 0 un-built dependencies. If
    /// `None` is returned then no packages are ready to be built.
    pub fn dequeue(&mut self) -> Option<(N, V, (bool, usize, usize))> {
        let entry = self.ready.pop()?;
        let key = self.keys[entry.id]
            .take()
            .expect("ready heap entry without a queued key");
        let (_, data) = self.dep_map.remove(&key).unwrap();
        let priority = (entry.dirty, entry.weight, entry.tiebreak);
        Some((key, data, priority))
    }

    /// Returns `true` if there are remaining packages to be built.
    pub fn is_empty(&self) -> bool {
        self.dep_map.is_empty()
    }

    /// Returns the number of remaining packages to be built.
    pub fn len(&self) -> usize {
        self.dep_map.len()
    }

    /// Indicate that something has finished.
    ///
    /// Calling this function indicates that the `node` has produced `edge`. All
    /// remaining work items which only depend on this node/edge pair are now
    /// candidates to start their job.
    ///
    /// Returns the nodes that are now allowed to be dequeued as a result of
    /// finishing this node.
    ///
    /// Panics if a dependent becomes ready but has no priority entry: that
    /// means it was queued after `queue_finished()` (or `queue_finished`
    /// was never called for it), which the ready heap cannot schedule.
    /// Failing loudly here beats silently stranding the node.
    pub fn finish(&mut self, node: &N, edge: &E) -> Vec<&N> {
        // hashset<Node>
        let reverse_deps = self.reverse_dep_map.get(node).and_then(|map| map.get(edge));
        let Some(reverse_deps) = reverse_deps else {
            return Vec::new();
        };
        let key = (node.clone(), edge.clone());
        let mut result = Vec::new();
        for dep in reverse_deps.iter() {
            let edges = &mut self.dep_map.get_mut(dep).unwrap().0;
            assert!(edges.remove(&key));
            if edges.is_empty() {
                result.push(dep);
            }
        }
        // Push newly-ready nodes onto the heap. In production
        // `queue_finished` has always run before `finish` (all nodes are
        // queued first, then weights are computed once), so every ready
        // node has a priority. A ready node without one was queued after
        // `queue_finished()`; the old scan-based `dequeue` would have
        // panicked on its missing priority, so panic here too instead of
        // silently stranding the node in `dep_map` forever.
        for dep in &result {
            let &(dirty, weight, tiebreak) = self.priority.get(*dep).unwrap_or_else(|| {
                panic!(
                    "DependencyQueue::finish: node became ready without a priority \
                     entry; was it queued after queue_finished()?"
                )
            });
            let id = self.ids[dep];
            self.ready.push(ReadyEntry {
                dirty,
                weight,
                tiebreak,
                id,
            });
        }
        result
    }
}

#[cfg(test)]
mod test {
    use super::DependencyQueue;

    /// Queues like the historical tests: every node is dirty-free (`false`)
    /// and tiebreaks by key, so weights alone determine the order and the
    /// returned priority's weight is the historical critical-path weight.
    fn queue_fresh(
        q: &mut DependencyQueue<i32, (), ()>,
        key: i32,
        deps: Vec<(i32, ())>,
        cost: usize,
    ) {
        q.queue(key, (), deps, cost, false, key as usize);
    }

    #[test]
    fn deep_first_equal_cost() {
        let mut q = DependencyQueue::new();

        queue_fresh(&mut q, 1, vec![], 1);
        queue_fresh(&mut q, 2, vec![(1, ())], 1);
        queue_fresh(&mut q, 3, vec![], 1);
        queue_fresh(&mut q, 4, vec![(2, ()), (3, ())], 1);
        queue_fresh(&mut q, 5, vec![(4, ()), (3, ())], 1);
        q.queue_finished();

        assert_eq!(q.dequeue(), Some((1, (), (false, 4, 1))));
        assert_eq!(q.dequeue(), Some((3, (), (false, 3, 3))));
        assert_eq!(q.dequeue(), None);
        q.finish(&3, &());
        assert_eq!(q.dequeue(), None);
        q.finish(&1, &());
        assert_eq!(q.dequeue(), Some((2, (), (false, 3, 2))));
        assert_eq!(q.dequeue(), None);
        q.finish(&2, &());
        assert_eq!(q.dequeue(), Some((4, (), (false, 2, 4))));
        assert_eq!(q.dequeue(), None);
        q.finish(&4, &());
        assert_eq!(q.dequeue(), Some((5, (), (false, 1, 5))));
    }

    #[test]
    fn critical_path_weight_is_longest_chain_not_sum() {
        let mut q = DependencyQueue::new();

        queue_fresh(&mut q, 1, vec![], 1);
        queue_fresh(&mut q, 2, vec![(1, ())], 100);
        queue_fresh(&mut q, 3, vec![(1, ())], 1);
        queue_fresh(&mut q, 4, vec![(2, ()), (3, ())], 1);
        q.queue_finished();

        // weight(4)=1, weight(3)=2, weight(2)=101, weight(1)=102 (max, not sum).
        assert_eq!(q.dequeue(), Some((1, (), (false, 102, 1))));
        q.finish(&1, &());
        assert_eq!(q.dequeue(), Some((2, (), (false, 101, 2))));
        assert_eq!(q.dequeue(), Some((3, (), (false, 2, 3))));
    }

    #[test]
    fn sort_by_highest_cost() {
        let mut q = DependencyQueue::new();

        queue_fresh(&mut q, 1, vec![], 1);
        queue_fresh(&mut q, 2, vec![(1, ())], 1);
        queue_fresh(&mut q, 3, vec![], 4);
        queue_fresh(&mut q, 4, vec![(2, ()), (3, ())], 1);
        q.queue_finished();

        assert_eq!(q.dequeue(), Some((3, (), (false, 5, 3))));
        assert_eq!(q.dequeue(), Some((1, (), (false, 3, 1))));
        assert_eq!(q.dequeue(), None);
        q.finish(&3, &());
        assert_eq!(q.dequeue(), None);
        q.finish(&1, &());
        assert_eq!(q.dequeue(), Some((2, (), (false, 2, 2))));
        assert_eq!(q.dequeue(), None);
        q.finish(&2, &());
        assert_eq!(q.dequeue(), Some((4, (), (false, 1, 4))));
        assert_eq!(q.dequeue(), None);
        q.finish(&4, &());
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    fn dirty_ready_dequeues_before_fresh_ready_at_equal_weight() {
        let mut q = DependencyQueue::new();

        // 1: fresh, weight 1000 (like a fresh build-script run; the static
        // cost that used to outrank a dirty lib). 2: dirty lib, weight 300.
        // 3: dirty dependent of 2; 4: fresh dependent of 1.
        q.queue(1, (), vec![], 1000, false, 1);
        q.queue(2, (), vec![], 300, true, 2);
        q.queue(3, (), vec![(2, ())], 1, true, 3);
        q.queue(4, (), vec![(1, ())], 1, false, 4);
        q.queue_finished();

        // Dirty tier wins even though the fresh node's weight is far larger.
        assert_eq!(q.dequeue(), Some((2, (), (true, 301, 2))));
        // The dirty dependent unblocked by 2 still beats the fresh root 1.
        q.finish(&2, &());
        assert_eq!(q.dequeue(), Some((3, (), (true, 1, 3))));
        assert_eq!(q.dequeue(), Some((1, (), (false, 1001, 1))));
        q.finish(&1, &());
        assert_eq!(q.dequeue(), Some((4, (), (false, 1, 4))));
        assert_eq!(q.dequeue(), None);
    }

    #[test]
    #[should_panic(expected = "queued after queue_finished")]
    fn queue_after_queue_finished_panics_on_finish() {
        let mut q: DependencyQueue<i32, (), ()> = DependencyQueue::new();
        q.queue(1, (), vec![], 1, false, 1);
        q.queue_finished();
        // Node 2 is queued after `queue_finished()`: it has no priority
        // entry. When 1 finishes, 2 becomes ready and `finish` panics
        // loudly instead of silently stranding it.
        q.queue(2, (), vec![(1, ())], 1, false, 2);
        q.finish(&1, &());
    }

    #[test]
    fn equal_weight_ties_break_by_lower_tiebreak() {
        let mut q: DependencyQueue<i32, (), ()> = DependencyQueue::new();

        // Same tier and weight; insertion order is 3 < 1 < 2 but tiebreaks
        // are 1 < 2 < 3, so the dequeue order is 1, 2, 3 regardless of
        // hash-map iteration order (the old `max_by_key` was unspecified).
        q.queue(3, (), vec![], 5, false, 3);
        q.queue(1, (), vec![], 5, false, 1);
        q.queue(2, (), vec![], 5, false, 2);
        q.queue_finished();

        assert_eq!(q.dequeue(), Some((1, (), (false, 5, 1))));
        assert_eq!(q.dequeue(), Some((2, (), (false, 5, 2))));
        assert_eq!(q.dequeue(), Some((3, (), (false, 5, 3))));
        assert_eq!(q.dequeue(), None);
    }
}
