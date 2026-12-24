//! The td-pdf-view window under the real headless td-compositor: the
//! program launched on a document as an ordinary client, its toplevel
//! mapped, and its captured pixels holding the page the painter paints
//! there, placed as the view lays it out at the window's size.
//!
//! The file is named `control_process` and its case sits in
//! `native_compositor` so the gate's native runner, which runs
//! `--test control_process` filtered to `native_compositor::`, finds it.

#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

mod native_compositor {
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use td_alloc::Budget;
    use td_pdf_paint::view::{Layout, View};
    use td_test_compositor::{Compositor, Controls, Directory, TIMEOUT};

    /// One 200 by 100 page: red over its left half, blue over its right.
    fn document() -> Vec<u8> {
        let content = "1 0 0 rg 0 0 100 100 re f 0 0 1 rg 100 0 100 100 re f BT /F 10 Tf 3 Tr 10 70 Td (Alpha) Tj ET";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Resources << /Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> /Contents 4 0 R >>".to_string(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let at = out.len();
        let mut table = "xref\n0 5\n0000000000 65535 f\r\n".to_string();
        for offset in offsets {
            table += &format!("{offset:010} 00000 n\r\n");
        }
        table += &format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n");
        out.extend_from_slice(table.as_bytes());
        out
    }

    struct Viewer {
        child: Child,
        log: std::path::PathBuf,
    }

    impl Viewer {
        fn start(directory: &Directory, display: &Path, document: &Path) -> Self {
            let log = directory.0.join("stderr");
            let child = Command::new(env!("CARGO_BIN_EXE_td-pdf-view"))
                .arg(document)
                .env_clear()
                .env("WAYLAND_DISPLAY", display)
                .env("XDG_RUNTIME_DIR", &directory.0)
                .env("TMPDIR", &directory.0)
                .env("HOME", &directory.0)
                .env("XDG_CONFIG_HOME", directory.0.join("config"))
                .env("TD_UI_FACE", "bitmap")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&log).unwrap())
                .spawn()
                .unwrap();
            Self { child, log }
        }

        fn stderr(&self) -> String {
            std::fs::read_to_string(&self.log).unwrap_or_default()
        }
    }

    impl Drop for Viewer {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    #[ignore = "ready supplies the disposable native compositor"]
    fn the_window_shows_the_page_as_the_view_lays_it_out() {
        let compositor_directory = Directory::in_memory("td-pdf-view-process");
        let mut compositor = Compositor::start(
            &compositor_directory.0,
            Controls {
                capture: true,
                clipboard: true,
            },
        );
        let client_directory = Directory::in_memory("td-pdf-view-process");
        let path = client_directory.0.join("page.pdf");
        std::fs::write(&path, document()).unwrap();
        let viewer = Viewer::start(&client_directory, &compositor.display(), &path);

        let deadline = Instant::now() + TIMEOUT;
        let place = loop {
            if let Some(place) = compositor.focused_placement("td-pdf-view") {
                break place;
            }
            assert!(
                Instant::now() < deadline,
                "the window never mapped; stderr: {}",
                viewer.stderr()
            );
            std::thread::sleep(Duration::from_millis(2));
        };

        // Where the view lays the page at the window's size.
        let budget = Budget::new(1 << 20).unwrap();
        let mut layout = Layout::new(&budget).unwrap();
        layout.add(200.0, 100.0).unwrap();
        let view = View::new(&layout, place.width, place.height, 1.0);
        let (x, y, w, h) = view.page(&layout, 0).unwrap();
        let (x, y) = (x as usize, y as usize);
        let at = |tile: &[u8], px: usize, py: usize| {
            let i = (py * place.width + px) * 3;
            [tile[i], tile[i + 1], tile[i + 2]]
        };
        // The tiles come as the render thread paints them.
        loop {
            let tile = compositor.tile(&place);
            let left = at(&tile, x + w / 4, y + h / 2);
            let right = at(&tile, x + 3 * w / 4, y + h / 2);
            if left == [255, 0, 0] && right == [0, 0, 255] {
                // Outside the page, the window's own chrome.
                let outside = at(&tile, x / 2, y + h / 2);
                assert!(outside != [255, 0, 0] && outside != [0, 0, 255]);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the page never showed: {left:?} {right:?}; stderr: {}",
                viewer.stderr()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // The invisible text layer lies on red paper. Selecting the first
        // letter must tint it, and the compositor must see our offer.
        compositor.chord(&[29], 33); // Ctrl+F
        compositor.tap(30); // a
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let pixel = at(&compositor.tile(&place), x + w * 11 / 200, y + h * 27 / 100);
            if pixel[2] > 60 && pixel[0] < 220 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no match over red: {pixel:?}, {}",
                viewer.stderr()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        compositor.chord(&[29], 46); // Ctrl+C
        loop {
            let reply = compositor.clipboard("arm", &place.window);
            if reply.contains("state=armed") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no clipboard offer: {reply}, {}",
                viewer.stderr()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
