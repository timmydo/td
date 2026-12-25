//! Shared by td-net and the td-infra host CLI at the two ends of the pipe.
pub const MAX_TOKEN: usize = 8192;

// Operator helper exit code, HTTP status (if applicable), fixed diagnostic.
// Failed helpers never supply usable stdout or free-form error text.
pub const OPERATOR_FAILURES: &[(i32, Option<u16>, &str)] = &[
    (30, None, "refused provider request"),
    (31, None, "request unconfirmed, inspect state before retry"),
    (32, None, "HTTP 403 (API disabled)"),
    (33, None, "HTTP 403 (insufficient OAuth scope)"),
    (34, None, "HTTP 403 (IAM permission denied)"),
    (35, Some(200), "HTTP 200 (unverified reply)"),
    (36, Some(201), "HTTP 201 (unverified reply)"),
    (37, Some(204), "HTTP 204 (unverified reply)"),
    (
        38,
        None,
        "API activation failed, check billing and service prerequisites",
    ),
    (
        39,
        None,
        "API activation failed, inspect Service Usage operations",
    ),
    (40, Some(400), "HTTP 400"),
    (41, Some(401), "HTTP 401"),
    (43, Some(403), "HTTP 403"),
    (44, Some(404), "HTTP 404 (absence unconfirmed)"),
    (45, Some(405), "HTTP 405"),
    (48, Some(408), "HTTP 408"),
    (49, Some(409), "HTTP 409"),
    (52, Some(412), "HTTP 412"),
    (69, Some(429), "HTTP 429"),
    (70, Some(500), "HTTP 500"),
    (72, Some(502), "HTTP 502"),
    (73, Some(503), "HTTP 503"),
    (74, Some(504), "HTTP 504"),
];

pub const ACTIVATION_FIELDS: &str = "?fields=name,done,error(code)";

pub fn activation_name(name: &str) -> bool {
    name.strip_prefix("operations/").is_some_and(|id| {
        (1..=256).contains(&id.len()) && !matches!(id, "." | "..") && id.bytes().all(unreserved)
    })
}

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

/// Every Azure resource group td-infra may write to starts with this.
pub const AZURE_GROUP: &str = "td-infra-";

/// A lowercase identifier as Azure writes subscriptions and accounts.
pub fn guid(s: &str) -> bool {
    let shape = b"########-####-####-####-############";
    s.len() == shape.len()
        && s.bytes().zip(shape).all(|(b, &c)| match c {
            b'#' => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
            _ => b == c,
        })
}
