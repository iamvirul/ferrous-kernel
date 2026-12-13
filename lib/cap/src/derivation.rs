//! [`DerivationTree`]: who was derived from whom, and bounded revocation
//! (ADR-0010).

use crate::CapError;

/// "No node" in the index links.
const NIL: u16 = u16::MAX;

/// Names one incarnation of a derivation-tree node.
///
/// The tree bumps a node's generation when it frees the node, so a stale
/// `NodeId` is never live again, even after its index is reused.
///
/// An id is meaningful only to the [`DerivationTree`] that issued it. Ids
/// carry no tree identity, so passing one to another tree can name an
/// unrelated node there. The kernel has exactly one tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId {
    index: u16,
    generation: u32,
}

impl NodeId {
    /// Only the tree issues ids (table tests also fake them).
    pub(crate) const fn new(index: u16, generation: u32) -> Self {
        Self { index, generation }
    }

    /// The node's slot in the tree.
    pub const fn index(self) -> u16 {
        self.index
    }

    /// The generation this id was issued at.
    pub const fn generation(self) -> u32 {
        self.generation
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeState {
    /// On the free list, or retired after its generation wrapped.
    Free,
    /// A capability instance, `held` while a table slot contains it. A
    /// live node is unheld only inside [`DerivationTree::release`].
    Live { held: bool },
}

#[derive(Debug, Clone, Copy)]
struct Node {
    generation: u32,
    state: NodeState,
    parent: u16,
    first_child: u16,
    /// Sibling link while live; free-list link while free.
    next_sibling: u16,
    prev_sibling: u16,
}

impl Node {
    const fn free(next: u16) -> Node {
        Node {
            generation: 0,
            state: NodeState::Free,
            parent: NIL,
            first_child: NIL,
            next_sibling: next,
            prev_sibling: NIL,
        }
    }
}

/// A fixed pool of `N` derivation nodes forming a forest: minted
/// capabilities are roots, derived and delegated ones are children.
///
/// # Invariants
///
/// - Every live node is held by a table slot. Releasing a node with
///   children splices it out of the tree instead of keeping it as an unheld
///   interior node, so the pool never holds more nodes than the tables hold
///   capabilities.
/// - Children of a node form a doubly linked sibling list (O(1) unlink).
/// - Free nodes form a singly linked free list (O(1) allocation). A node
///   whose generation would wrap is retired: left off the free list.
/// - No operation recurses or allocates. [`revoke`](Self::revoke) is
///   O(subtree size + reclaimed ancestors), and [`release`](Self::release)
///   is O(children of the released node).
#[derive(Debug)]
pub struct DerivationTree<const N: usize> {
    nodes: [Node; N],
    free_head: u16,
    live: usize,
}

impl<const N: usize> DerivationTree<N> {
    /// An empty tree with every node free.
    ///
    /// # Panics
    ///
    /// At compile time (in const contexts) if `N` is 0 or does not fit the
    /// 16-bit index with `u16::MAX` reserved as "no node".
    pub const fn new() -> Self {
        assert!(N > 0 && N < NIL as usize, "tree size must be 1..65535");
        let mut nodes = [Node::free(NIL); N];
        let mut i = 0;
        while i + 1 < N {
            nodes[i].next_sibling = (i + 1) as u16;
            i += 1;
        }
        Self {
            nodes,
            free_head: 0,
            live: 0,
        }
    }

    /// A new root node (a freshly minted capability), held.
    ///
    /// # Errors
    ///
    /// [`CapError::TreeFull`] if no node is free.
    pub fn create_root(&mut self) -> Result<NodeId, CapError> {
        self.allocate(NIL)
    }

    /// A new held child of `parent` (a derived or delegated capability).
    ///
    /// # Errors
    ///
    /// - [`CapError::Revoked`] if `parent` is no longer live.
    /// - [`CapError::TreeFull`] if no node is free.
    pub fn create_child(&mut self, parent: NodeId) -> Result<NodeId, CapError> {
        if !self.is_live(parent) {
            return Err(CapError::Revoked);
        }
        self.allocate(parent.index)
    }

    /// `true` if `node` still names a live capability instance.
    pub fn is_live(&self, node: NodeId) -> bool {
        self.nodes.get(usize::from(node.index)).is_some_and(|n| {
            n.generation == node.generation && matches!(n.state, NodeState::Live { .. })
        })
    }

    /// The holder dropped its capability (a plain delete), so the node is
    /// freed.
    ///
    /// A node with children is spliced out: its children take its place in
    /// its parent's child list (or become roots if it was a root). Its
    /// descendants stay valid, and revoking any of its ancestors still
    /// reaches them. No unheld interior node is kept, because nothing could
    /// name one: only its holder could revoke it, and the holder just let
    /// go. This keeps a process from filling the shared pool with a chain
    /// of released nodes (derive a child, remove the parent, repeat) while
    /// holding only a few table slots.
    ///
    /// # Errors
    ///
    /// [`CapError::Revoked`] if `node` is no longer live.
    pub fn release(&mut self, node: NodeId) -> Result<(), CapError> {
        if !self.is_live(node) {
            return Err(CapError::Revoked);
        }
        let index = node.index;
        self.node_mut(index).state = NodeState::Live { held: false };
        if self.node(index).first_child == NIL {
            self.free_if_unused(index);
        } else {
            self.splice(index);
        }
        Ok(())
    }

    /// Free `node` and its entire subtree, then free ancestors left unheld
    /// and childless. Returns the number of nodes in the revoked subtree.
    ///
    /// Iterative: each subtree edge is walked down once and up once, then
    /// each reclaimed ancestor is freed once. The cost is O(subtree size +
    /// reclaimed ancestors), at most `N` steps, with no recursion. The
    /// returned count covers the subtree only.
    ///
    /// # Errors
    ///
    /// [`CapError::Revoked`] if `node` is no longer live.
    pub fn revoke(&mut self, node: NodeId) -> Result<usize, CapError> {
        if !self.is_live(node) {
            return Err(CapError::Revoked);
        }
        let root = node.index;
        let above = self.node(root).parent;
        let mut current = root;
        let mut freed = 0;
        loop {
            while self.node(current).first_child != NIL {
                current = self.node(current).first_child;
            }
            // `current` is a leaf of what remains of the subtree.
            let parent = self.node(current).parent;
            self.unlink(current);
            self.free(current);
            freed += 1;
            if current == root {
                break;
            }
            current = parent;
        }
        if above != NIL {
            self.free_if_unused(above);
        }
        Ok(freed)
    }

    /// Number of live nodes (held and interior).
    pub const fn live_nodes(&self) -> usize {
        self.live
    }

    /// Total nodes in the tree.
    pub const fn capacity(&self) -> usize {
        N
    }

    fn node(&self, index: u16) -> &Node {
        &self.nodes[usize::from(index)]
    }

    fn node_mut(&mut self, index: u16) -> &mut Node {
        &mut self.nodes[usize::from(index)]
    }

    fn allocate(&mut self, parent: u16) -> Result<NodeId, CapError> {
        if self.free_head == NIL {
            return Err(CapError::TreeFull);
        }
        let index = self.free_head;
        let next_free = self.node(index).next_sibling;
        self.free_head = next_free;

        // Push onto the front of the parent's child list.
        let next_sibling = if parent == NIL {
            NIL
        } else {
            let old_first = self.node(parent).first_child;
            if old_first != NIL {
                self.node_mut(old_first).prev_sibling = index;
            }
            self.node_mut(parent).first_child = index;
            old_first
        };
        let node = self.node_mut(index);
        node.state = NodeState::Live { held: true };
        node.parent = parent;
        node.first_child = NIL;
        node.next_sibling = next_sibling;
        node.prev_sibling = NIL;
        let generation = node.generation;
        self.live += 1;
        Ok(NodeId::new(index, generation))
    }

    /// Detach `index` from its parent's child list. Its own children are
    /// untouched.
    fn unlink(&mut self, index: u16) {
        let Node {
            parent,
            next_sibling: next,
            prev_sibling: prev,
            ..
        } = *self.node(index);
        if prev != NIL {
            self.node_mut(prev).next_sibling = next;
        } else if parent != NIL {
            self.node_mut(parent).first_child = next;
        }
        if next != NIL {
            self.node_mut(next).prev_sibling = prev;
        }
        let node = self.node_mut(index);
        node.parent = NIL;
        node.next_sibling = NIL;
        node.prev_sibling = NIL;
    }

    /// Return an unlinked, childless node to the free list, bumping its
    /// generation. A wrapped generation retires the node instead.
    fn free(&mut self, index: u16) {
        debug_assert_eq!(self.node(index).first_child, NIL);
        let free_head = self.free_head;
        let node = self.node_mut(index);
        node.state = NodeState::Free;
        node.generation = node.generation.wrapping_add(1);
        let retired = node.generation == 0;
        if !retired {
            node.next_sibling = free_head;
            self.free_head = index;
        }
        self.live -= 1;
    }

    /// Move the children of `index` into its place in its parent's child
    /// list (or make them roots), then free it. O(number of children).
    fn splice(&mut self, index: u16) {
        let Node {
            parent,
            first_child,
            next_sibling: next,
            prev_sibling: prev,
            ..
        } = *self.node(index);
        debug_assert_ne!(first_child, NIL, "splice needs children");
        let mut last = NIL;
        let mut child = first_child;
        while child != NIL {
            let following = self.node(child).next_sibling;
            let node = self.node_mut(child);
            node.parent = parent;
            if parent == NIL {
                // Roots are in no sibling list.
                node.next_sibling = NIL;
                node.prev_sibling = NIL;
            }
            last = child;
            child = following;
        }
        if parent != NIL {
            self.node_mut(first_child).prev_sibling = prev;
            if prev != NIL {
                self.node_mut(prev).next_sibling = first_child;
            } else {
                self.node_mut(parent).first_child = first_child;
            }
            self.node_mut(last).next_sibling = next;
            if next != NIL {
                self.node_mut(next).prev_sibling = last;
            }
        }
        let node = self.node_mut(index);
        node.parent = NIL;
        node.first_child = NIL;
        node.next_sibling = NIL;
        node.prev_sibling = NIL;
        self.free(index);
    }

    /// Free `index` and then its ancestors while each is live, unheld and
    /// childless. Bounded by the tree depth.
    fn free_if_unused(&mut self, mut index: u16) {
        while self.node(index).state == (NodeState::Live { held: false })
            && self.node(index).first_child == NIL
        {
            let parent = self.node(index).parent;
            self.unlink(index);
            self.free(index);
            if parent == NIL {
                break;
            }
            index = parent;
        }
    }
}

impl<const N: usize> Default for DerivationTree<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{DerivationTree, NodeId, NodeState, NIL};
    use crate::CapError;
    use std::vec::Vec;

    type Tree = DerivationTree<16>;

    /// Walk every live node's links and check the structural invariants.
    fn assert_consistent<const N: usize>(t: &DerivationTree<N>) {
        let mut live = 0;
        for (i, n) in t.nodes.iter().enumerate() {
            let i = i as u16;
            match n.state {
                NodeState::Free => continue,
                NodeState::Live { held } => {
                    live += 1;
                    assert!(held, "node {i} is live but unheld");
                }
            }
            if n.parent != NIL {
                assert!(matches!(t.node(n.parent).state, NodeState::Live { .. }));
            }
            if n.prev_sibling != NIL {
                assert_eq!(t.node(n.prev_sibling).next_sibling, i);
            } else if n.parent != NIL {
                assert_eq!(t.node(n.parent).first_child, i, "first child of parent");
            }
            if n.next_sibling != NIL {
                assert_eq!(t.node(n.next_sibling).prev_sibling, i);
                assert_eq!(t.node(n.next_sibling).parent, n.parent);
            }
            let mut c = n.first_child;
            while c != NIL {
                assert_eq!(t.node(c).parent, i);
                c = t.node(c).next_sibling;
            }
        }
        assert_eq!(live, t.live_nodes());
        let mut free = 0;
        let mut f = t.free_head;
        while f != NIL {
            assert_eq!(t.node(f).state, NodeState::Free);
            free += 1;
            f = t.node(f).next_sibling;
        }
        assert!(live + free <= N);
    }

    fn chain(t: &mut Tree, depth: usize) -> Vec<NodeId> {
        let mut nodes = std::vec![t.create_root().unwrap()];
        for _ in 1..depth {
            let parent = *nodes.last().unwrap();
            nodes.push(t.create_child(parent).unwrap());
        }
        nodes
    }

    #[test]
    fn fresh_tree_is_empty_and_consistent() {
        let t = Tree::new();
        assert_eq!(t.live_nodes(), 0);
        assert_eq!(t.capacity(), 16);
        assert_consistent(&t);
    }

    #[test]
    fn roots_and_children_are_live() {
        let mut t = Tree::new();
        let r = t.create_root().unwrap();
        let c = t.create_child(r).unwrap();
        assert!(t.is_live(r) && t.is_live(c));
        assert_ne!(r, c);
        assert_eq!(t.live_nodes(), 2);
        assert_consistent(&t);
    }

    #[test]
    fn child_of_a_dead_node_is_refused() {
        let mut t = Tree::new();
        let r = t.create_root().unwrap();
        t.revoke(r).unwrap();
        assert_eq!(t.create_child(r), Err(CapError::Revoked));
        assert_eq!(t.live_nodes(), 0);
    }

    #[test]
    fn exhaustion_is_tree_full_not_a_panic() {
        let mut t = DerivationTree::<4>::new();
        for _ in 0..4 {
            t.create_root().unwrap();
        }
        assert_eq!(t.create_root(), Err(CapError::TreeFull));
        assert_consistent(&t);
    }

    #[test]
    fn revoke_frees_the_whole_subtree_and_nothing_else() {
        let mut t = Tree::new();
        let r = t.create_root().unwrap();
        let a = t.create_child(r).unwrap();
        let b = t.create_child(r).unwrap();
        let a1 = t.create_child(a).unwrap();
        let a2 = t.create_child(a).unwrap();
        let a11 = t.create_child(a1).unwrap();
        let other = t.create_root().unwrap();

        assert_eq!(t.revoke(a), Ok(4));
        for n in [a, a1, a2, a11] {
            assert!(!t.is_live(n), "{n:?} must be revoked");
        }
        for n in [r, b, other] {
            assert!(t.is_live(n), "{n:?} must survive");
        }
        assert_eq!(t.live_nodes(), 3);
        assert_consistent(&t);
    }

    #[test]
    fn revoking_a_deep_chain_is_iterative() {
        let mut t = DerivationTree::<4000>::new();
        let mut nodes = std::vec![t.create_root().unwrap()];
        for _ in 1..4000 {
            let p = *nodes.last().unwrap();
            nodes.push(t.create_child(p).unwrap());
        }
        assert_eq!(t.revoke(nodes[0]), Ok(4000));
        assert_eq!(t.live_nodes(), 0);
        assert!(nodes.iter().all(|n| !t.is_live(*n)));
    }

    #[test]
    fn revoking_a_wide_tree_counts_every_child() {
        let mut t = Tree::new();
        let r = t.create_root().unwrap();
        let kids: Vec<_> = (0..15).map(|_| t.create_child(r).unwrap()).collect();
        assert_eq!(t.revoke(r), Ok(16));
        assert!(kids.iter().all(|k| !t.is_live(*k)));
        assert_consistent(&t);
    }

    #[test]
    fn revoke_twice_is_revoked() {
        let mut t = Tree::new();
        let r = t.create_root().unwrap();
        t.revoke(r).unwrap();
        assert_eq!(t.revoke(r), Err(CapError::Revoked));
    }

    #[test]
    fn release_of_a_leaf_frees_it() {
        let mut t = Tree::new();
        let r = t.create_root().unwrap();
        let c = t.create_child(r).unwrap();
        t.release(c).unwrap();
        assert!(!t.is_live(c));
        assert!(t.is_live(r), "a held parent is untouched");
        assert_consistent(&t);
    }

    #[test]
    fn release_with_children_splices_the_node_out() {
        let mut t = Tree::new();
        let n = chain(&mut t, 3);
        t.release(n[1]).unwrap();
        assert!(!t.is_live(n[1]), "no unheld interior node is kept");
        assert!(t.is_live(n[2]), "the delegate keeps its capability");
        assert_eq!(t.node(n[2].index()).parent, n[0].index());
        assert_consistent(&t);
        // Revoking the root still reaches the grandchild.
        assert_eq!(t.revoke(n[0]), Ok(2));
        assert_eq!(t.live_nodes(), 0);
        assert_consistent(&t);
    }

    #[test]
    fn releasing_ancestors_keeps_only_the_held_leaf() {
        let mut t = Tree::new();
        let n = chain(&mut t, 4);
        t.release(n[0]).unwrap();
        t.release(n[1]).unwrap();
        t.release(n[2]).unwrap();
        assert_eq!(t.live_nodes(), 1, "only the held leaf uses the pool");
        assert!(t.is_live(n[3]));
        assert_consistent(&t);
        t.release(n[3]).unwrap();
        assert_eq!(t.live_nodes(), 0);
        assert_consistent(&t);
    }

    #[test]
    fn a_released_chain_cannot_fill_the_pool() {
        // Derive from the newest leaf, drop the previous one, repeat: the
        // caller never holds more than two nodes, so the pool never fills.
        let mut t = DerivationTree::<4>::new();
        let root = t.create_root().unwrap();
        let mut leaf = t.create_child(root).unwrap();
        for _ in 0..1000 {
            let next = t.create_child(leaf).unwrap();
            t.release(leaf).unwrap();
            leaf = next;
            assert_eq!(t.live_nodes(), 2);
        }
        assert_consistent(&t);
        assert_eq!(t.revoke(root), Ok(2), "the root still reaches the leaf");
        assert_eq!(t.live_nodes(), 0);
    }

    #[test]
    fn splicing_a_middle_sibling_keeps_both_lists_intact() {
        let mut t = Tree::new();
        let r = t.create_root().unwrap();
        let a = t.create_child(r).unwrap();
        let b = t.create_child(r).unwrap(); // middle of r's list
        let c = t.create_child(r).unwrap();
        let b1 = t.create_child(b).unwrap();
        let b2 = t.create_child(b).unwrap();
        let b11 = t.create_child(b1).unwrap();
        t.release(b).unwrap();
        assert!(!t.is_live(b));
        for n in [b1, b2] {
            assert_eq!(t.node(n.index()).parent, r.index());
        }
        assert_consistent(&t);
        assert_eq!(t.revoke(b1), Ok(2), "b1 and b11");
        assert!(!t.is_live(b11));
        assert_consistent(&t);
        assert_eq!(t.revoke(r), Ok(4), "r, a, b2 and c");
        assert!([a, b2, c].iter().all(|n| !t.is_live(*n)));
        assert_eq!(t.live_nodes(), 0);
        assert_consistent(&t);
    }

    #[test]
    fn cascade_stops_at_a_held_ancestor() {
        let mut t = Tree::new();
        let n = chain(&mut t, 3);
        t.release(n[1]).unwrap();
        t.release(n[2]).unwrap();
        assert!(!t.is_live(n[1]) && !t.is_live(n[2]));
        assert!(t.is_live(n[0]));
        assert_eq!(t.live_nodes(), 1);
        assert_consistent(&t);
    }

    #[test]
    fn releasing_a_root_with_children_makes_them_roots() {
        let mut t = Tree::new();
        let r = t.create_root().unwrap();
        let a = t.create_child(r).unwrap();
        let b = t.create_child(r).unwrap();
        t.release(r).unwrap();
        assert!(!t.is_live(r));
        for n in [a, b] {
            assert!(t.is_live(n));
            assert_eq!(t.node(n.index()).parent, NIL);
        }
        assert_consistent(&t);
        assert_eq!(t.revoke(a), Ok(1), "a no longer has a sibling to reach");
        assert!(t.is_live(b));
        t.release(b).unwrap();
        assert_eq!(t.live_nodes(), 0);
        assert_consistent(&t);
    }

    #[test]
    fn revoke_below_a_spliced_node_leaves_its_parent() {
        let mut t = Tree::new();
        let n = chain(&mut t, 3);
        t.release(n[1]).unwrap();
        assert_eq!(t.revoke(n[2]), Ok(1));
        assert!(t.is_live(n[0]), "the held root is untouched");
        assert_eq!(t.live_nodes(), 1);
        assert_consistent(&t);
    }

    #[test]
    fn released_and_dead_nodes_cannot_be_released_again() {
        let mut t = Tree::new();
        let n = chain(&mut t, 2);
        t.release(n[0]).unwrap();
        assert_eq!(t.release(n[0]), Err(CapError::Revoked));
        assert!(t.is_live(n[1]));
        t.revoke(n[1]).unwrap();
        assert_eq!(t.release(n[1]), Err(CapError::Revoked));
    }

    #[test]
    fn unlinking_a_middle_sibling_keeps_the_list_intact() {
        let mut t = Tree::new();
        let r = t.create_root().unwrap();
        let kids: Vec<_> = (0..5).map(|_| t.create_child(r).unwrap()).collect();
        t.release(kids[2]).unwrap(); // middle
        t.release(kids[4]).unwrap(); // first in list (pushed last)
        t.release(kids[0]).unwrap(); // last in list
        assert_consistent(&t);
        assert_eq!(t.revoke(r), Ok(3));
    }

    #[test]
    fn freed_index_is_reused_with_a_new_generation() {
        let mut t = DerivationTree::<1>::new();
        let a = t.create_root().unwrap();
        t.release(a).unwrap();
        let b = t.create_root().unwrap();
        assert_eq!(b.index(), a.index());
        assert_eq!(b.generation(), a.generation() + 1);
        assert!(!t.is_live(a), "the stale id must not alias the new node");
        assert!(t.is_live(b));
        assert_eq!(t.create_child(a), Err(CapError::Revoked));
    }

    #[test]
    fn generation_wrap_retires_the_node() {
        let mut t = DerivationTree::<2>::new();
        t.nodes[0].generation = u32::MAX;
        let a = t.create_root().unwrap();
        assert_eq!((a.index(), a.generation()), (0, u32::MAX));
        t.release(a).unwrap();
        // Node 0 is retired: only node 1 remains allocatable.
        let b = t.create_root().unwrap();
        assert_eq!(b.index(), 1);
        assert_eq!(t.create_root(), Err(CapError::TreeFull));
        assert!(!t.is_live(NodeId {
            index: 0,
            generation: 0
        }));
        assert_consistent(&t);
    }

    #[test]
    fn out_of_range_id_is_not_live() {
        let t = Tree::new();
        assert!(!t.is_live(NodeId {
            index: 100,
            generation: 0
        }));
    }
}
