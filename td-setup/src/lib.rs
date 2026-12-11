#![forbid(unsafe_code)]

//! td-setup: the offline graphical installer's front end, the second
//! `td_ui` consumer after td-editor. It will present the installation
//! wizard as a dependency-free Rust Wayland client over the shared
//! toolkit's raster and chrome bands, following td-install/INSTALLER.md.
//!
//! The `window` turn loop presents welcome, then asks the installation
//! service (`service`, through td-authd's setup intake) for eligible disks
//! and lists them, or shows why it cannot; a selected disk leads to the
//! settings form, whose time zones the service supplies, and the completed
//! form to the service's review of it; from the review it asks for trusted
//! consent and follows the installation to its outcome, through a
//! device-bound installation's recovery key (`recovery`), shown once as
//! digits and a QR code (`qr`) and acknowledged, never typed. The
//! privileged disk writer stays in td-install; this front end holds no
//! disk-writing authority (INSTALLER.md).

pub mod destination;
pub mod evidence;
mod listbox;
pub mod nav;
pub mod outcome;
pub mod qr;
pub mod recovery;
pub mod review;
pub mod server_console;
pub mod service;
pub mod settings;
pub mod welcome;
pub mod window;

use td_install::installation_plan::{Basis, Destination, DestinationObservation, Plan, Settings};
use td_ui::raster::{Composition, Primitive, Raster, Scale, Surface};
use welcome::Welcome;

/// Smallest common installer view within the compositor's 800x600 output.
pub(crate) const MIN_PAGE_WIDTH: usize = 752;
/// Minimum height shared by installer pages.
pub(crate) const MIN_PAGE_HEIGHT: usize = 480;

pub(crate) fn supported_page(surface: Surface) -> Option<()> {
    surface.check().ok()?;
    let scale = surface.scale.value();
    let width = MIN_PAGE_WIDTH.checked_mul(scale)?;
    let height = MIN_PAGE_HEIGHT.checked_mul(scale)?;
    (surface.width >= width && surface.height >= height).then_some(())
}

/// Paint every installer view at reference and live-tile sizes using bounded,
/// synthetic data. This checks the realized target renderer; it supplies no
/// service state, consent, or installation authority.
pub fn render_check() -> Result<(), String> {
    let font = td_ui::font::pinned()?;
    for (width, height) in [(800, 600), (752, 508)] {
        let surface = Surface::new(width, height, Scale::new(1).map_err(|e| format!("{e:?}"))?)
            .map_err(|e| format!("{e:?}"))?;
        render_check_surface(&font, surface)
            .map_err(|error| format!("render check at {width}x{height}: {error}"))?;
    }
    Ok(())
}

fn render_check_surface(font: &td_ui::font::Font, surface: Surface) -> Result<(), String> {
    let mut pixels = vec![0u8; surface.width * surface.height * 4];
    // The step buttons' slots on the footer row; no page's footer text may
    // run under them.
    let footer = td_ui::chrome::Status::new(surface).rect().y;
    let reach = nav::Nav::reach(surface).ok_or("no room for the step buttons")?;
    let cell = (td_ui::CELL_WIDTH * surface.scale.value()) as i64;
    let mut paint = |page: &dyn Composition| -> Result<(), String> {
        let mut missing = None;
        let mut under = None;
        let mut glyphs = 0usize;
        page.emit(surface.bounds(), &mut |draw| {
            if let Primitive::Glyph { scalar, x, y, .. } = draw.primitive {
                glyphs += 1;
                if missing.is_none() && !font.covers(scalar) {
                    missing = Some(scalar);
                }
                if y >= footer && x + cell > reach && scalar != ' ' {
                    under = Some(scalar);
                }
            }
        });
        if let Some(scalar) = under {
            return Err(format!(
                "footer text {scalar:?} runs under the step buttons"
            ));
        }
        if let Some(scalar) = missing {
            return Err(format!(
                "page uses missing font glyph U+{:04X}",
                scalar as u32
            ));
        }
        if glyphs == 0 {
            return Err("page emitted no text".into());
        }
        pixels.fill(0);
        Raster::new(&mut pixels, font, surface, surface.width * 4)
            .map_err(|e| format!("{e:?}"))?
            .paint(page, surface.bounds())
            .map_err(|e| format!("{e:?}"))
    };

    paint(&Welcome::new(surface).ok_or("welcome page did not fit")?)?;
    let disk = Destination::new(DestinationObservation {
        name: "vda",
        major: 254,
        minor: 0,
        sequence: 7,
        capacity: 16_000_000_000,
        sector: 512,
        removable: false,
        model: Some("Synthetic disk; no device is opened"),
        serial: Some(&"S".repeat(256)),
        wwid: Some(&"W".repeat(256)),
    })?;
    let disks = [disk.clone()];
    paint(
        &destination::DestinationPage::unavailable(surface)
            .ok_or("unavailable destination page did not fit")?,
    )?;
    paint(
        &destination::DestinationPage::waiting(surface)
            .ok_or("waiting destination page did not fit")?,
    )?;
    paint(
        &destination::DestinationPage::refused(surface, "the disks could not be examined")
            .ok_or("refused destination page did not fit")?,
    )?;
    paint(
        &destination::DestinationPage::new(surface, &[], None, 0)
            .ok_or("empty destination page did not fit")?,
    )?;
    paint(
        &destination::DestinationPage::new(surface, &disks, None, 0)
            .ok_or("unselected destination page did not fit")?,
    )?;
    let destination = destination::DestinationPage::new(surface, &disks, Some(0), 0)
        .ok_or("destination page did not fit")?;
    paint(&destination)?;
    let (_, detail_pages) = destination.detail_position();
    for index in 1..detail_pages {
        paint(
            &destination::DestinationPage::new(surface, &disks, Some(0), index)
                .ok_or("destination detail page did not fit")?,
        )?;
    }
    paint(
        &settings::SettingsPage::new(
            surface,
            ["alice", "tdhost", "us", "Etc/UTC"],
            Some(0),
            [5, 6],
            true,
        )
        .ok_or("settings page did not fit")?,
    )?;
    paint(
        &settings::SettingsPage::new(surface, ["", "", "", ""], Some(2), [0, 0], true)
            .ok_or("draft settings page did not fit")?,
    )?;
    paint(
        &settings::Draft::default()
            .page(
                surface,
                Some("the time zones could not be read"),
                Some("the selected disk changed"),
            )
            .ok_or("unlisted settings page did not fit")?,
    )?;
    let settings = Settings::new("alice", "tdhost", "us", "Etc/UTC")?;
    let uuid = [0, 0, 0, 0, 0, 0, 0x40, 0, 0x80, 0, 0, 0, 0, 0, 0, 0];
    let plan = Plan::new([1; 32], disk, [2; 32], uuid, Basis::default(), settings)?;
    let bound = Plan::new(
        [1; 32],
        plan.destination().clone(),
        [2; 32],
        uuid,
        Basis::new(true, true),
        plan.settings().clone(),
    )?;
    for plan in [&plan, &bound] {
        let review = review::ReviewPage::new(surface, plan, 0).ok_or("review page did not fit")?;
        paint(&review)?;
        let (_, review_pages) = review.position();
        for index in 1..review_pages {
            paint(
                &review::ReviewPage::new(surface, plan, index)
                    .ok_or("review detail page did not fit")?,
            )?;
        }
    }
    for phase in [
        outcome::Phase::PreparingDisk,
        outcome::Phase::WritingFilesystems,
        outcome::Phase::PublishingDeployment,
        outcome::Phase::ApplyingSettings,
        outcome::Phase::VerifyingBoot,
    ] {
        paint(
            &outcome::ProgressPage::new(surface, outcome::Progress::Running(phase))
                .ok_or("progress page did not fit")?,
        )?;
    }
    for failure in [
        outcome::Failure::DestinationChanged,
        outcome::Failure::InsufficientSpace,
        outcome::Failure::WriteFailed,
        outcome::Failure::VerificationFailed,
        outcome::Failure::SettingsFailed,
        outcome::Failure::RecoveryUnconfirmed,
    ] {
        paint(
            &outcome::ProgressPage::new(surface, outcome::Progress::Failed(failure))
                .ok_or("failure page did not fit")?,
        )?;
    }
    paint(
        &outcome::ProgressPage::new(surface, outcome::Progress::Consent)
            .ok_or("consent page did not fit")?,
    )?;
    paint(
        &outcome::ProgressPage::new(surface, outcome::Progress::Finishing)
            .ok_or("finishing page did not fit")?,
    )?;
    paint(
        &outcome::ProgressPage::new(surface, outcome::Progress::Unconfirmed)
            .ok_or("unconfirmed page did not fit")?,
    )?;
    // The pinned counting key, td-protector's own example; no service
    // supplied it and it opens nothing.
    let key = recovery::Key::from_digits(b"000013005150010290015439020571025716030859035998")?;
    let shown = key.display();
    let code = key
        .code()
        .ok_or("the recovery key's code could not be made")?;
    for step in [
        recovery::Step::Asking,
        recovery::Step::Shown {
            key: shown.as_str(),
            code: Some(&code),
        },
        recovery::Step::Kept {
            notice: Some("Telling the installer service the key is kept\u{2026}"),
        },
    ] {
        paint(&recovery::RecoveryPage::new(surface, step).ok_or("recovery-key page did not fit")?)?;
    }
    paint(
        &outcome::ProgressPage::new(surface, outcome::Progress::Unknown)
            .ok_or("unknown outcome page did not fit")?,
    )?;
    paint(&outcome::CompletionPage::new(surface).ok_or("completion page did not fit")?)
}

#[cfg(test)]
#[test]
fn all_installer_pages_paint_with_the_pinned_font() -> Result<(), String> {
    render_check()
}

/// Renders the welcome page to a tight XRGB buffer, `width` by `height` at
/// `scale`, for a still-image preview, with its step button as the window
/// shows it. The surface must be large enough to hold the page (see
/// `Welcome::new`).
pub fn preview(width: usize, height: usize, scale: u8) -> Result<Vec<u8>, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    preview_pixels(&admission, width, height, scale).map(|(_, pixels)| pixels)
}

fn preview_pixels(
    admission: &dyn td_alloc::Reservations,
    width: usize,
    height: usize,
    scale: u8,
) -> Result<(Surface, Vec<u8>), String> {
    let diagnostic =
        |error| td_alloc::format_in(admission, format_args!("{error:?}")).unwrap_or_default();
    let scale = Scale::new(scale).map_err(diagnostic)?;
    let surface = Surface::new(width, height, scale).map_err(diagnostic)?;
    let page = Welcome::new(surface).ok_or_else(|| {
        td_alloc::string_in(admission, "surface too small for the welcome page").unwrap_or_default()
    })?;
    let nav = nav::Nav::new(surface, nav::WELCOME).ok_or_else(|| {
        td_alloc::string_in(admission, "no room for the step button").unwrap_or_default()
    })?;
    let mut pixels =
        td_alloc::filled_vec(admission, width * height * 4, 0u8).map_err(|_| String::new())?;
    let font = td_ui::font::pinned()?;
    let mut raster = Raster::new(&mut pixels, &font, surface, width * 4).map_err(diagnostic)?;
    raster.paint(&page, surface.bounds()).map_err(diagnostic)?;
    nav.emit(surface.bounds(), &mut |draw| raster.draw(draw));
    Ok((surface, pixels))
}

/// Renders the welcome page to a binary PPM (P6) image, `width` by `height`
/// at `scale`, for a still-frame preview a caller can write out or inspect.
pub fn preview_ppm(width: usize, height: usize, scale: u8) -> Result<Vec<u8>, String> {
    let admission = td_alloc::Alloc::UNLIMITED;
    preview_ppm_in(&admission, width, height, scale)
}

/// Uses the supplied reservation policy for preview pixel storage and encoding.
pub fn preview_ppm_in(
    admission: &dyn td_alloc::Reservations,
    width: usize,
    height: usize,
    scale: u8,
) -> Result<Vec<u8>, String> {
    let (surface, pixels) = preview_pixels(admission, width, height, scale)?;
    td_ui::driven::Frame::from_xrgb(surface, width * 4, pixels)
        .and_then(|frame| frame.into_ppm_in(admission))
        .map_err(|error| {
            td_alloc::format_in(admission, format_args!("{error:?}")).unwrap_or_default()
        })
}
