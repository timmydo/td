//! Shared by td-net and the td-infra host CLI at the two ends of the pipe.
pub const MAX_TOKEN: usize = 8192;

pub fn token_syntax(token: &str) -> bool {
    let unpadded = token.trim_end_matches('=');
    !unpadded.is_empty()
        && token.len() <= MAX_TOKEN
        && unpadded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
}

pub fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~".contains(&b)
}

pub fn desktop_client(id: &str, secret: &str) -> bool {
    id.len() <= 256
        && id
            .strip_suffix(".apps.googleusercontent.com")
            .is_some_and(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            })
        && (1..=512).contains(&secret.len())
        && secret.bytes().all(unreserved)
}

// Google emits UTC with 0, 3, 6 or 9 fractional digits. The operator
// validates calendar values and lifetime before publishing the credential.
pub fn timestamp(s: &str) -> bool {
    let Some(text) = s.strip_suffix('Z') else {
        return false;
    };
    let whole = if let Some((whole, frac)) = text.split_once('.') {
        if !matches!(frac.len(), 3 | 6 | 9) || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        whole
    } else {
        text
    };
    let shape = b"####-##-##T##:##:##";
    whole.len() == shape.len()
        && matches!(whole.as_bytes().get(17), Some(b'0'..=b'5'))
        && whole.bytes().zip(shape).all(|(b, &c)| {
            if c == b'#' {
                b.is_ascii_digit()
            } else {
                b == c
            }
        })
}
