#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use td_db::backup::Producer;
use td_db::layout::{BLOCK, MIN_LOG, MIN_STORE};
use td_db::sim::SimStorage;
use td_db::store::{CreateOptions, Store};

pub fn stream() -> Vec<u8> {
    let storage = SimStorage::new(0, MIN_STORE, 1).unwrap();
    let options = CreateOptions {
        size: MIN_STORE,
        log_bytes: MIN_LOG,
        store_id: [1; 16],
        store_epoch: [2; 16],
        now_ms: 1000,
    };
    let budget = td_alloc::Budget::new(1024 * 1024).unwrap();
    let (store, _free) = Store::create(&budget, &storage, &options).unwrap();
    let mut producer = Producer::new(&storage, store.superblock(), &budget).unwrap();
    let mut block = [0; 2 * BLOCK];
    let mut bytes = Vec::new();
    while !producer.done() {
        let n = producer.fill(&mut block).unwrap();
        bytes.extend_from_slice(&block[..n]);
    }
    bytes
}
