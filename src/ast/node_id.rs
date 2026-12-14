use std::cell::Cell;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct NodeId(u32);

#[derive(Default)]
pub struct NodeIdAllocator {
    next: Cell<u32>,
}

impl NodeIdAllocator {
    pub fn new() -> Self {
        NodeIdAllocator::default()
    }

    pub fn next(&self) -> NodeId {
        let id = self.next.get();
        self.next.set(id + 1);
        NodeId(id)
    }
}

impl NodeId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn allocating_never_duplicates_an_id() {
        let allocator = NodeIdAllocator::new();
        let ids: Vec<NodeId> = (0..200).map(|_| allocator.next()).collect();
        let unique: HashSet<NodeId> = ids.iter().copied().collect();
        assert_eq!(ids.len(), unique.len());
    }

    #[test]
    fn an_id_index_follows_the_allocation_order() {
        let allocator = NodeIdAllocator::new();
        let first = allocator.next().index();
        let second = allocator.next().index();

        assert!(second > first);
    }
}
