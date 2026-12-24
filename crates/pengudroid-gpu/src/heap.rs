//! Device-memory suballocation: images and buffers are carved out of a few large blocks instead
//! of one `VkDeviceMemory` per object. Intel's driver hands the kernel the whole allocation list
//! on every queue submission, so hundreds of small allocations cost measurable submit time;
//! sharing 64 MiB blocks keeps that list short. Ported from DivaX Native's `divax-vulkan::heap`.

/// Size of one shared block.
pub const BLOCK_SIZE: u64 = 64 << 20;
/// Requests larger than this get a dedicated allocation of their own.
pub const DEDICATED_ABOVE: u64 = BLOCK_SIZE / 2;

/// A piece of memory bound at `offset` within block `block`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub block: usize,
    pub offset: u64,
    pub size: u64,
}

struct Block {
    /// Free ranges `(offset, size)`, sorted by offset, never adjacent.
    free: Vec<(u64, u64)>,
}

impl Block {
    fn new() -> Self {
        Self { free: vec![(0, BLOCK_SIZE)] }
    }

    fn take(&mut self, size: u64, align: u64) -> Option<u64> {
        let align = align.max(1);
        let (i, at) = self.free.iter().enumerate().find_map(|(i, &(offset, len))| {
            let aligned = offset.next_multiple_of(align);
            (aligned.checked_add(size)? <= offset + len).then_some((i, aligned))
        })?;
        let (offset, len) = self.free[i];
        let (before, after) = (at - offset, offset + len - (at + size));
        match (before, after) {
            (0, 0) => {
                self.free.remove(i);
            }
            (0, _) => self.free[i] = (at + size, after),
            (_, 0) => self.free[i] = (offset, before),
            _ => {
                self.free[i] = (offset, before);
                self.free.insert(i + 1, (at + size, after));
            }
        }
        Some(at)
    }

    fn give(&mut self, offset: u64, size: u64) {
        let i = self.free.partition_point(|&(o, _)| o < offset);
        self.free.insert(i, (offset, size));
        if i + 1 < self.free.len() && self.free[i].0 + self.free[i].1 == self.free[i + 1].0 {
            self.free[i].1 += self.free[i + 1].1;
            self.free.remove(i + 1);
        }
        if i > 0 && self.free[i - 1].0 + self.free[i - 1].1 == self.free[i].0 {
            self.free[i - 1].1 += self.free[i].1;
            self.free.remove(i);
        }
    }

    fn empty(&self) -> bool {
        self.free.len() == 1 && self.free[0] == (0, BLOCK_SIZE)
    }
}

/// Allocator of sub-blocks for one memory type. Requests above [`DEDICATED_ABOVE`] return
/// `None`; the caller allocates those directly. Block indices stay stable for slots, and at most
/// one empty block is kept for reuse.
pub struct BlockAllocator {
    blocks: Vec<Option<Block>>,
}

impl Default for BlockAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockAllocator {
    pub fn new() -> Self {
        Self { blocks: Vec::new() }
    }

    /// Allocate `size` bytes aligned to `align` inside a shared block, growing the block list
    /// when no existing block has room. Returns `None` for oversized requests or overflow.
    pub fn alloc(&mut self, size: u64, align: u64) -> Option<Slot> {
        if size == 0 || size > DEDICATED_ABOVE {
            return None;
        }
        if let Some((index, offset)) = self
            .blocks
            .iter_mut()
            .enumerate()
            .find_map(|(i, slot)| {
                let block = slot.as_mut()?;
                block.take(size, align).map(|o| (i, o))
            })
        {
            return Some(Slot { block: index, offset, size });
        }
        let mut block = Block::new();
        let offset = block.take(size, align)?;
        // Prefer reusing a released hole, then an empty spare block, else grow.
        let index = if let Some(i) = self.blocks.iter().position(Option::is_none) {
            self.blocks[i] = Some(block);
            i
        } else if let Some(i) = self.blocks.iter().position(|b| b.as_ref().is_some_and(Block::empty)) {
            self.blocks[i] = Some(block);
            i
        } else {
            self.blocks.push(Some(block));
            self.blocks.len() - 1
        };
        Some(Slot { block: index, offset, size })
    }

    /// Return `slot`'s range to its block, merging neighbours.
    pub fn free(&mut self, slot: Slot) {
        let Some(block) = self.blocks.get_mut(slot.block).and_then(|b| b.as_mut()) else {
            return;
        };
        block.give(slot.offset, slot.size);
        // Keep one empty block for reuse; release the rest without shifting indices.
        let mut kept_empty = false;
        for entry in &mut self.blocks {
            if let Some(b) = entry
                && b.empty()
            {
                if kept_empty {
                    *entry = None;
                } else {
                    kept_empty = true;
                }
            }
        }
    }

    /// Number of blocks currently owned (including an empty spare).
    pub fn block_count(&self) -> usize {
        self.blocks.iter().filter(|b| b.is_some()).count()
    }

    /// Number of completely free blocks (0 or 1 under normal use).
    pub fn empty_blocks(&self) -> usize {
        self.blocks
            .iter()
            .filter(|b| b.as_ref().is_some_and(Block::empty))
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_aligned_ranges_and_merges_them_back() {
        let mut heap = BlockAllocator::new();
        let a = heap.alloc(100, 1).unwrap();
        assert_eq!(a, Slot { block: 0, offset: 0, size: 100 });
        let c = heap.alloc(1000, 4096).unwrap();
        assert_eq!(c.offset, 4096);
        let d = heap.alloc(10, 256).unwrap();
        assert_eq!(d.offset, 256);
        assert_eq!(heap.block_count(), 1);
        heap.free(c);
        heap.free(a);
        heap.free(d);
        assert_eq!(heap.empty_blocks(), 1);
    }

    #[test]
    fn a_full_block_grows_and_oversized_requests_are_refused() {
        let mut heap = BlockAllocator::new();
        let half = DEDICATED_ABOVE;
        let a = heap.alloc(half, 1).unwrap();
        let b = heap.alloc(half, 1).unwrap();
        assert_eq!((a.block, b.block), (0, 0));
        assert_eq!((a.offset, b.offset), (0, half));
        // The first block is full; the next small request grows a second block.
        let c = heap.alloc(1, 1).unwrap();
        assert_eq!((c.block, c.offset), (1, 0));
        assert_eq!(heap.block_count(), 2);
        // Larger than DEDICATED_ABOVE: caller must use a dedicated allocation.
        assert!(heap.alloc(DEDICATED_ABOVE + 1, 1).is_none());
        assert!(heap.alloc(0, 1).is_none());
        heap.free(c);
        heap.free(b);
        heap.free(a);
        assert_eq!(heap.empty_blocks(), 1);
        assert_eq!(heap.block_count(), 1);
    }

    #[test]
    fn reuse_empty_block_instead_of_growing() {
        let mut heap = BlockAllocator::new();
        let a = heap.alloc(1 << 20, 1).unwrap();
        let b = heap.alloc(1 << 20, 1).unwrap();
        assert_eq!(heap.block_count(), 1);
        heap.free(a);
        heap.free(b);
        let c = heap.alloc(64, 64).unwrap();
        assert_eq!(c.block, 0);
        assert_eq!(heap.block_count(), 1);
    }

    #[test]
    fn releasing_a_second_empty_block_keeps_slot_indices_stable() {
        let mut heap = BlockAllocator::new();
        let half = DEDICATED_ABOVE;
        let a = heap.alloc(half, 1).unwrap();
        let b = heap.alloc(half, 1).unwrap();
        let c = heap.alloc(half, 1).unwrap();
        let d = heap.alloc(half, 1).unwrap();
        assert_eq!((a.block, b.block, c.block, d.block), (0, 0, 1, 1));
        // Free block 0 entirely, then block 1: one spare kept, the other released.
        heap.free(a);
        heap.free(b);
        assert_eq!(heap.empty_blocks(), 1);
        heap.free(c);
        heap.free(d);
        assert_eq!(heap.empty_blocks(), 1);
        assert_eq!(heap.block_count(), 1);
        // New allocations still fit and slot 0 is reused.
        let e = heap.alloc(4096, 4096).unwrap();
        assert_eq!(e.block, 0);
        assert_eq!(e.offset, 0);
        let f = heap.alloc(4096, 4096).unwrap();
        assert_eq!(f.offset, 4096);
    }
}
