use super::*;

#[test]
#[allow(clippy::unwrap_used)]
fn the_last_import_unit_uses_pages_warmed_by_a_cold_send() {
    use td_db::cache::MIN_FRAMES;
    use td_db::sim::{SimClock, SimStorage};
    use td_db::txn::{Stop, Tx, Write};

    struct Seed(u32);
    impl Program for Seed {
        fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
            if self.0 == 0 {
                tx.tree_new(16, 0)?;
            }
            for k in self.0..self.0 + 20 {
                tx.put(Write::Row, 16, &k.to_be_bytes(), &[1; 3900])?;
            }
            Ok(())
        }
    }
    struct Read(u32);
    impl Program for Read {
        fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
            for k in 0..self.0 {
                tx.get(16, &k.to_be_bytes(), |_| ())?;
            }
            Ok(())
        }
    }

    let memory = Budget::new(64 << 20).unwrap();
    let storage = SimStorage::with_admission(0, 36 << 20, 1, td_alloc::Alloc::new(8)).unwrap();
    let clock = SimClock::new(1000);
    let open = || {
        Db::new(
            Cache::new(&memory, &storage, MIN_FRAMES).unwrap(),
            &clock,
            &DbConfig::default(),
        )
        .unwrap()
    };
    {
        let db = open();
        let opts = CreateOptions {
            size: 32 << 20,
            log_bytes: 8 << 20,
            store_id: [7; 16],
            store_epoch: [8; 16],
            now_ms: 1000,
        };
        let mut e = Engine::create(&db, &opts).unwrap();
        for k in (0..600).step_by(20) {
            let o = run(&mut e, &Seed(k), 0, 0, false).unwrap();
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        }
        e.checkpoint().unwrap();
    }
    let cold = |leaves, smallest| {
        let db = open();
        let (mut e, _) = Engine::open(&db).unwrap();
        assert_eq!(e.cache().txn_pages(), 512);
        run(&mut e, &Read(leaves), 0, 0, smallest).unwrap()
    };
    assert_eq!(
        cold(400, false),
        Outcome::Aborted(Abort::ReadBudget { call: 0 })
    );
    assert!(matches!(cold(400, true), Outcome::Committed(_)));
    assert_eq!(
        cold(600, true),
        Outcome::Aborted(Abort::Footprint { call: 0 })
    );
}

#[test]
fn only_the_smallest_import_slice_retries_cold_reads() {
    let cold = Outcome::Aborted(Abort::ReadBudget { call: 0 });
    for (pages, limit) in [(0, 1), (512, 2), (513, 3), (4096, 16)] {
        let mut sends = 0;
        let result = run_slice(true, pages, || {
            sends += 1;
            Ok(if sends == limit {
                Outcome::Committed(7)
            } else {
                cold
            })
        });
        assert!(matches!(result, Ok(Outcome::Committed(7))));
        assert_eq!(sends, limit);

        sends = 0;
        let result = run_slice(true, pages, || {
            sends += 1;
            Ok(cold)
        });
        assert!(matches!(
            result,
            Err(FileError::Import(Refusal::Engine("storage read budget")))
        ));
        assert_eq!(sends, limit);
    }
    for (smallest, answer) in [
        (false, cold),
        (true, Outcome::Aborted(Abort::Budget { call: 0 })),
        (true, Outcome::Aborted(Abort::Footprint { call: 0 })),
        (true, Outcome::Rejected(Error::Space)),
        (true, Outcome::Rejected(Error::Busy(BUSY_LOG_FULL))),
    ] {
        let mut sends = 0;
        let result = run_slice(smallest, 4096, || {
            sends += 1;
            Ok(answer)
        });
        assert!(matches!(result, Ok(o) if o == answer));
        assert_eq!(sends, 1);
    }
    let mut sends = 0;
    let result = run_slice(true, 4096, || {
        sends += 1;
        Err(FileError::Store(Error::Failed))
    });
    assert!(matches!(result, Err(FileError::Store(Error::Failed))));
    assert_eq!(sends, 1);
}
