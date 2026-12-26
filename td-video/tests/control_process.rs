#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::process::Command;

const CLIP:&[u8] = b"YUV4MPEG2 W2 H2 F4:1 Ip A1:1 C420jpeg\nFRAME\n\x10\x10\x10\x10\x80\x80FRAME\n\xeb\xeb\xeb\xeb\x80\x80";

#[test]
fn preview_seeks_to_frame_and_reports_invalid_indices() {
    let dir = td_fs::TempDir::new("td-video-preview").unwrap();
    let path = dir.join("clip.y4m");
    std::fs::write(&path, CLIP).unwrap();
    for (index, colour) in [("0", 0), ("1", 255), ("2", 0)] {
        let result = Command::new(env!("CARGO_BIN_EXE_td-video"))
            .args(["--preview", index])
            .arg(&path)
            .env_clear()
            .output()
            .unwrap();
        if index == "2" {
            assert!(!result.status.success());
            assert!(result.stdout.is_empty());
        } else {
            assert!(result.status.success());
            let pixels = result.stdout.strip_prefix(b"P6\n800 600\n255\n").unwrap();
            let at = (800 * 225 + 400) * 3;
            assert_eq!(&pixels[at..at + 3], &[colour; 3]);
        }
    }
}

mod native_compositor {
    use super::*;
    use std::process::Child;
    use std::time::{Duration, Instant};
    use td_test_compositor::{Compositor, Controls, Directory, TIMEOUT};

    struct Process(Child);
    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "the native gate provides the compositor"]
    fn autoplay_frame_step_replay_and_quit() {
        let server = Directory::in_memory("td-video-compositor");
        let mut compositor = Compositor::start(
            &server.0,
            Controls {
                capture: true,
                clipboard: false,
            },
        );
        let session = Directory::in_memory("td-video-client");
        let dir = td_fs::TempDir::new_in(&session.0, "movie").unwrap();
        let path = dir.join("clip.y4m");
        std::fs::write(&path, CLIP).unwrap();
        let mut player = Process(
            Command::new(env!("CARGO_BIN_EXE_td-video"))
                .arg(&path)
                .env_clear()
                .env("WAYLAND_DISPLAY", compositor.display())
                .env("XDG_RUNTIME_DIR", &session.0)
                .env("TMPDIR", &session.0)
                .env("HOME", &session.0)
                .env("TD_UI_FACE", "bitmap")
                .spawn()
                .unwrap(),
        );

        // White persists at the end. Step back to black then play again.
        for (key, colour) in [(None, 255), (Some(51), 0), (Some(57), 255)] {
            if let Some(code) = key {
                compositor.tap(code);
            }
            let deadline = Instant::now() + TIMEOUT;
            loop {
                assert!(player.0.try_wait().unwrap().is_none());
                if let Some(place) = compositor.focused_placement("td-video") {
                    let tile = compositor.tile(&place);
                    let at = (place.width * (place.height / 3) + place.width / 3) * 3;
                    if tile[at..at + 3] == [colour; 3] {
                        break;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "never displayed {colour} after {key:?}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        compositor.tap(16); // q
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = player.0.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn decode_stream_has_exactly_two_opaque_frames_without_a_display() {
    let dir = td_fs::TempDir::new("td-video-raw").unwrap();
    let path = dir.join("clip");
    std::fs::write(&path, CLIP).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_td-video"))
        .arg("--decode-bgra")
        .arg(path)
        .env_clear()
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(
        result.stdout,
        [[0, 0, 0, 255].repeat(4), vec![255; 16]].concat()
    );
}
