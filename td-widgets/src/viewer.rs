//! PDF recognition and the conditions for handing a document to a viewer.

/// The viewer's program name, beside the program that runs it.
pub const PROGRAM: &str = "td-pdf-view";

/// How much of a document the PDF test reads: its first 1024 bytes.
pub const HEAD: usize = 1024;

/// The exit status td-pdf-view ends with when it refuses a document before
/// any window (one that does not open, is encrypted, or is too large): the
/// one ending for which `open_file` hands the file back to the program.
pub const REFUSED: u8 = 2;

/// Whether a document is a PDF: declared one (`declared`, the media type
/// `application/pdf`, its type and subtype compared without case and its
/// parameters ignored, or `application/octet-stream` with a `name`
/// ending `.pdf`, without case), and holding `%PDF-` in its first
/// `HEAD` bytes of `head`. Neither alone is enough: a signature in an
/// HTML page or a text file never makes it one.
pub fn is_pdf(declared: &str, name: Option<&str>, head: &[u8]) -> bool {
    let essence = declared.split(';').next().unwrap_or("").trim();
    let named_pdf = name.is_some_and(|name| {
        name.len() >= 4
            && name
                .get(name.len() - 4..)
                .is_some_and(|end| end.eq_ignore_ascii_case(".pdf"))
    });
    let typed = essence.eq_ignore_ascii_case("application/pdf")
        || (essence.eq_ignore_ascii_case("application/octet-stream") && named_pdf);
    let head = head.get(..head.len().min(HEAD)).unwrap_or(head);
    typed && head.windows(5).any(|w| w == b"%PDF-")
}

/// Metadata of the adjacent directory entry itself, without following links.
pub fn suitable(owner: u32, candidate_owner: u32, regular: bool, mode: u32) -> bool {
    regular && candidate_owner == owner && mode & 0o100 != 0 && mode & 0o022 == 0
}

/// Only an early refusal returns the file to the caller.
pub fn refused(code: Option<i32>) -> bool {
    code == Some(i32::from(REFUSED))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pdf_is_declared_one_and_signed_so() {
        let pdf = b"%PDF-1.7\n";
        assert!(is_pdf("application/pdf", None, pdf));
        assert!(is_pdf("Application/PDF; name=a.pdf", None, pdf));
        assert!(is_pdf(" application/pdf ", None, pdf));
        assert!(is_pdf("application/octet-stream", Some("A.PDF"), pdf));
        // The signature anywhere in the first 1024 bytes, after junk.
        let mut late = vec![b' '; 1000];
        late.extend_from_slice(pdf);
        assert!(is_pdf("application/pdf", None, &late));
        // Not past them.
        let mut later = vec![b' '; 1024];
        later.extend_from_slice(pdf);
        assert!(!is_pdf("application/pdf", None, &later));
        // A signature alone is never enough, nor a type alone.
        assert!(!is_pdf("text/html", None, pdf));
        assert!(!is_pdf("text/plain", Some("a.pdf"), pdf));
        assert!(!is_pdf("application/octet-stream", Some("a.txt"), pdf));
        assert!(!is_pdf("application/octet-stream", None, pdf));
        assert!(!is_pdf("application/pdf", None, b"<html>"));
        assert!(!is_pdf("application/pdfx", None, pdf));
    }

    #[test]
    fn the_signature_must_fit_entirely_within_the_prefix() {
        let mut bytes = vec![b' '; HEAD - 5];
        bytes.extend_from_slice(b"%PDF-");
        assert!(is_pdf("application/pdf", None, &bytes));
        bytes.insert(0, b' ');
        assert!(!is_pdf("application/pdf", None, &bytes));
    }

    #[test]
    fn viewer_ownership_mode_and_exit_code_are_independent_of_the_host() {
        assert!(suitable(17, 17, true, 0o755));
        assert!(!suitable(17, 18, true, 0o755));
        assert!(!suitable(17, 17, false, 0o755));
        for mode in [0o644, 0o775, 0o757, 0o011] {
            assert!(!suitable(17, 17, true, mode));
        }
        assert!(refused(Some(2)));
        for status in [None, Some(0), Some(1), Some(258)] {
            assert!(!refused(status));
        }
    }
}
