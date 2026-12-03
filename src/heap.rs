// SPDX-License-Identifier: Apache-2.0

use core::ptr::addr_of_mut;

use linked_list_allocator::LockedHeap;

// ext4-view keeps a block cache and filesystem metadata in this heap.
// Kernel and initrd data go directly into their load destinations.
const HEAP_SIZE: usize = 512 * 1024;
static mut HEAP: [u8; HEAP_SIZE] = [0; HEAP_SIZE];

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

pub fn init() {
    // Called once from firmware startup. The static storage is part of the
    // firmware data region and is reserved for the allocator.
    unsafe {
        ALLOCATOR.lock().init(addr_of_mut!(HEAP).cast(), HEAP_SIZE);
    }
}
