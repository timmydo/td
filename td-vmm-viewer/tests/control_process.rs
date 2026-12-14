//! Drive the real window through a headless compositor and inspect both input sockets.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod native_compositor {
    use std::{
        fs,
        io::{self, Write},
        os::unix::{
            fs::PermissionsExt,
            net::{UnixDatagram, UnixListener},
        },
        path::Path,
        process::{Child, Command},
        sync::atomic::{AtomicU8, Ordering},
        thread,
        time::{Duration, Instant},
    };
    use td_fs::TempDir;
    use td_test_compositor::{Compositor, Controls, Directory, TIMEOUT};

    struct Stop<'a>(&'a AtomicU8);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(2, Ordering::Relaxed);
        }
    }

    struct Viewer(Child);
    impl Drop for Viewer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn wait<T>(mut get: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + TIMEOUT;
        loop {
            if let Some(value) = get() {
                return value;
            }
            assert!(Instant::now() < end, "viewer response timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn receive<const N: usize>(socket: &UnixDatagram) -> [u8; N] {
        let mut packet = [0; 8];
        assert_eq!(socket.recv(&mut packet).unwrap(), N);
        packet[..N].try_into().unwrap()
    }

    #[test]
    #[ignore = "requires TD_TEST_COMPOSITOR"]
    fn firmware_to_desktop_with_keyboard_and_tablet() {
        session(false);
    }

    #[test]
    #[ignore = "requires TD_TEST_COMPOSITOR"]
    fn guest_exit_with_a_held_key_and_button_is_clean() {
        session(true);
    }

    fn session(guest_exit: bool) {
        let directory = Directory::in_memory("vmm-view");
        let mut host = Compositor::start(
            &directory.0,
            Controls {
                capture: true,
                clipboard: false,
            },
        );
        let runtime = TempDir::new_in(Path::new("/dev/shm"), "view-runtime").unwrap();
        let sockets = TempDir::new("view-sockets").unwrap();
        let screen = sockets.join("screen");
        let keys = sockets.join("keys");
        let pointer = sockets.join("pointer");
        let listener = UnixListener::bind(&screen).unwrap();
        listener.set_nonblocking(true).unwrap();
        let keyboard = UnixDatagram::bind(&keys).unwrap();
        let tablet = UnixDatagram::bind(&pointer).unwrap();
        for socket in [&keyboard, &tablet] {
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
        }
        for path in [&screen, &keys, &pointer] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mode = AtomicU8::new(0);
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                let end = Instant::now() + TIMEOUT;
                while mode.load(Ordering::Relaxed) < 2 && Instant::now() < end {
                    match listener.accept() {
                        Ok((mut client, _)) => {
                            if mode.load(Ordering::Relaxed) == 1 {
                                let _ = client.write_all(b"P6\n2 1\n255\n\xeb\x25\x12\x07\x53\xe1");
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2))
                        }
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            });
            let stop = Stop(&mode);
            let mut viewer = Viewer(
                Command::new(env!("CARGO_BIN_EXE_td-vmm-viewer"))
                    .env_clear()
                    .env("WAYLAND_DISPLAY", host.display())
                    .env("XDG_RUNTIME_DIR", runtime.path())
                    .env("TMPDIR", runtime.path())
                    .args([&screen, &keys, &pointer])
                    .spawn()
                    .unwrap(),
            );
            let place = wait(|| {
                assert_eq!(viewer.0.try_wait().unwrap(), None);
                host.focused_placement("td-vmm-viewer")
            });
            let (w, h) = (place.width, place.height);
            let rgb = |tile: &[u8], x: usize, y: usize| -> [u8; 3] {
                let offset = 3 * (y * w + x);
                tile[offset..offset + 3].try_into().unwrap()
            };
            assert_eq!(rgb(&host.tile(&place), w / 4, h / 2), [0, 0, 0]);
            mode.store(1, Ordering::Relaxed);
            wait(|| {
                let tile = host.tile(&place);
                (rgb(&tile, w / 4, h / 2) == [235, 37, 18]
                    && rgb(&tile, w * 3 / 4, h / 2) == [7, 83, 225]
                    && rgb(&tile, w / 2, 5) == [0; 3])
                    .then_some(())
            });
            host.chord(&[42], 30);
            for expected in [[0, 0x12], [0, 0x1c], [1, 0x1c], [1, 0x12]] {
                assert_eq!(receive::<2>(&keyboard), expected);
            }
            host.tap(103);
            assert_eq!(receive::<2>(&keyboard), [2, 0x75]);
            assert_eq!(receive::<2>(&keyboard), [3, 0x75]);
            let (x, y) = (place.x + w * 3 / 4, place.y + h / 2);
            host.pointer(x, y, 0);
            host.click(x, y);
            let mut report = receive::<6>(&tablet);
            for _ in 0..6 {
                if report[4] == 1 {
                    break;
                }
                report = receive::<6>(&tablet);
            }
            assert_eq!(report, [0, 64, 0, 0, 1, 0]);
            assert_eq!(receive::<6>(&tablet), [0, 64, 0, 0, 0, 0]);
            host.pointer_frame(x, y, 0, 1, 0);
            let mut scroll = receive::<6>(&tablet);
            if scroll[5] == 0 {
                scroll = receive::<6>(&tablet);
            }
            assert_eq!(scroll, [0, 64, 0, 0, 0, 1]);
            host.key(42, true);
            assert_eq!(receive::<2>(&keyboard), [0, 0x12]);
            host.pointer(x, y, 1);
            assert_eq!(receive::<6>(&tablet), [0, 64, 0, 0, 1, 0]);
            let peers = if guest_exit {
                drop((keyboard, tablet));
                None
            } else {
                Some((keyboard, tablet))
            };
            fs::remove_file(&screen).unwrap();
            assert!(wait(|| viewer.0.try_wait().unwrap()).success());
            drop(stop);
            server.join().unwrap().unwrap();
            if let Some((keyboard, tablet)) = peers {
                assert_eq!(receive::<2>(&keyboard), [1, 0x12]);
                assert_eq!(receive::<6>(&tablet), [0, 64, 0, 0, 0, 0]);
            }
        });
        host.stop();
    }
}
