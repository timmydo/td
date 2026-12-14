//! Reading the compositor's `dmabuf` control report: a count line, then one
//! record per window, `app_id` last.
//!
//! ```text
//! dmabuf windows=2
//! dmabuf-window id=@3 held=1 expiries=0 shows=dmabuf pixel=ff3366 app_id=td-dmabuf-probe-main
//! ```

/// What the report says of one window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window {
    /// The client's commits held on a fence.
    pub held: u32,
    /// The client's run of fences that passed their bound.
    pub expiries: u32,
    /// Whether the window's surface shows a client dmabuf.
    pub dmabuf: bool,
    /// Its landed copy's middle pixel, `0xRRGGBB`.
    pub pixel: Option<u32>,
}

fn field<'a>(words: &mut impl Iterator<Item = &'a str>, key: &str) -> Option<&'a str> {
    words.next()?.strip_prefix(key)?.strip_prefix('=')
}

fn number(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn record(line: &str) -> Option<(&str, Window)> {
    let (fields, app_id) = line.split_once(" app_id=")?;
    let mut words = fields.split(' ');
    if words.next()? != "dmabuf-window" {
        return None;
    }
    field(&mut words, "id")?.strip_prefix('@')?;
    let held = number(field(&mut words, "held")?)?;
    let expiries = number(field(&mut words, "expiries")?)?;
    let dmabuf = match field(&mut words, "shows")? {
        "dmabuf" => true,
        "other" => false,
        _ => return None,
    };
    let pixel = match field(&mut words, "pixel")? {
        "none" => None,
        hex if hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) => {
            Some(u32::from_str_radix(hex, 16).ok()?)
        }
        _ => return None,
    };
    if words.next().is_some() {
        return None;
    }
    Some((
        app_id,
        Window {
            held,
            expiries,
            dmabuf,
            pixel,
        },
    ))
}

/// The record of the one window whose app id is `app_id`. A report whose
/// count line does not match its records, with a malformed record, or
/// naming the app id twice, is refused.
pub fn window(report: &str, app_id: &str) -> Result<Option<Window>, &'static str> {
    let mut lines = report.lines();
    let count = lines
        .next()
        .and_then(|line| line.strip_prefix("dmabuf windows="))
        .and_then(number)
        .ok_or("the dmabuf report has no count line")?;
    let mut seen = 0u32;
    let mut found = None;
    for line in lines {
        let (id, window) = record(line).ok_or("a dmabuf report record is malformed")?;
        seen = seen.saturating_add(1);
        if id == app_id {
            if found.is_some() {
                return Err("two windows carry the probe's app id");
            }
            found = Some(window);
        }
    }
    if seen != count {
        return Err("the dmabuf report's count does not match its records");
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: &str = "dmabuf windows=2\n\
        dmabuf-window id=@3 held=1 expiries=2 shows=dmabuf pixel=ff3366 app_id=td-dmabuf-probe-main\n\
        dmabuf-window id=@4 held=0 expiries=0 shows=other pixel=none app_id=td-term\n";

    #[test]
    fn a_window_is_found_by_its_app_id() {
        assert_eq!(
            window(REPORT, "td-dmabuf-probe-main").unwrap(),
            Some(Window {
                held: 1,
                expiries: 2,
                dmabuf: true,
                pixel: Some(0xff3366),
            })
        );
        assert_eq!(
            window(REPORT, "td-term").unwrap(),
            Some(Window {
                held: 0,
                expiries: 0,
                dmabuf: false,
                pixel: None,
            })
        );
        assert_eq!(window(REPORT, "absent").unwrap(), None);
        assert_eq!(window("dmabuf windows=0\n", "absent").unwrap(), None);
    }

    #[test]
    fn a_report_that_does_not_add_up_is_refused() {
        // No count line, a count that does not match, a malformed record.
        assert!(window("", "x").is_err());
        assert!(window("windows=1\n", "x").is_err());
        assert!(window("dmabuf windows=3\n", "x").is_err());
        for bad in [
            "dmabuf-window id=3 held=0 expiries=0 shows=other pixel=none app_id=x",
            "dmabuf-window id=@3 held=-1 expiries=0 shows=other pixel=none app_id=x",
            "dmabuf-window id=@3 held=0 expiries=0 shows=maybe pixel=none app_id=x",
            "dmabuf-window id=@3 held=0 expiries=0 shows=other pixel=ff33 app_id=x",
            "dmabuf-window id=@3 held=0 expiries=0 shows=other pixel=none extra=1 app_id=x",
            "dmabuf-window id=@3 held=0 shows=other pixel=none app_id=x",
            "window id=@3 held=0 expiries=0 shows=other pixel=none app_id=x",
        ] {
            let report = format!("dmabuf windows=1\n{bad}\n");
            assert!(window(&report, "x").is_err(), "{bad}");
        }
        // The app id twice.
        let twice = "dmabuf windows=2\n\
            dmabuf-window id=@3 held=0 expiries=0 shows=other pixel=none app_id=x\n\
            dmabuf-window id=@4 held=0 expiries=0 shows=other pixel=none app_id=x\n";
        assert!(window(twice, "x").is_err());
    }
}
