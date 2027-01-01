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

/// The same backup with 200 more blocks, which makes it longer than many
/// pieces of an encrypted copy. What the blocks hold means nothing.
pub fn long() -> Vec<u8> {
    use td_db::backup::{HEAD, LINK, RUN_BLOCKS};
    use td_db::superblock::{Superblock, LEN};
    use td_primitives::sha::{Digest, Sha256};

    const BLOCKS: u32 = 200;
    let short = stream();
    let header = &short[HEAD..HEAD + 64];
    let at = HEAD + 64 + LINK + HEAD;
    let mut superblock = Superblock::decode(short[at..at + LEN].try_into().unwrap(), 0)
        .unwrap()
        .unwrap();
    let grid = superblock.log_blocks + 4;
    superblock.blocks_used = grid + u64::from(BLOCKS);
    let mut encoded = [0; LEN];
    superblock.encode(0, &mut encoded);

    let (mut out, mut link, mut index) = (Vec::new(), [0; LINK], 0u64);
    let mut frame = |kind: u8, body: &[u8]| {
        let start = out.len();
        out.extend_from_slice(&[kind, 0, 0, 0]);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&index.to_le_bytes());
        out.extend_from_slice(body);
        let digest = Sha256::digest(&[&link[..], &out[start..]].concat());
        link.copy_from_slice(&digest[..LINK]);
        out.extend_from_slice(&link);
        index += 1;
        link
    };
    frame(1, header);
    let mut last = frame(2, &encoded);
    let (mut start, mut left, mut runs) = (grid, BLOCKS, 0u64);
    while left > 0 {
        let count = left.min(RUN_BLOCKS);
        let mut body = start.to_le_bytes().to_vec();
        body.extend_from_slice(&count.to_le_bytes());
        body.extend_from_slice(&[0; 4]);
        body.extend((0..count as usize * BLOCK).map(|at| (at % 253) as u8));
        last = frame(3, &body);
        (start, left, runs) = (start + u64::from(count), left - count, runs + 1);
    }
    let mut body = (2 + runs).to_le_bytes().to_vec();
    body.extend_from_slice(&runs.to_le_bytes());
    body.extend_from_slice(&u64::from(BLOCKS).to_le_bytes());
    body.extend_from_slice(&last);
    frame(4, &body);
    out
}
