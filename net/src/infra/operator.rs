//! Trusted operator's short-lived user token arrives only through stdin.
//! Validate each original URL before parsing it, including exact projections.
use super::{
    bounded, compact_object, name, token_syntax, Json, Result, Route, GCE, MAX_TOKEN, REFUSED,
};
use std::io::Read;

pub(super) fn forbidden(response: super::Response) -> &'static str {
    const DENIED: &str = "HTTP 403";
    if !response.delimited()
        || response
            .header_values("content-encoding")
            .any(|s| !s.eq_ignore_ascii_case(b"identity"))
    {
        return DENIED;
    }
    let mut bytes = [0; 16385];
    let mut scratch = [0; 16384];
    let Ok((body, _)) = bounded(response.into_body(), &mut bytes, DENIED)
        .and_then(|raw| super::object(raw, &mut scratch, DENIED))
    else {
        return DENIED;
    };
    let Some(details) = body
        .get("error")
        .and_then(|v| v.get("details"))
        .and_then(Json::as_arr)
    else {
        return DENIED;
    };
    for detail in details {
        match detail.get("reason").and_then(Json::as_str) {
            Some("SERVICE_DISABLED") => return "HTTP 403 (API disabled)",
            Some("ACCESS_TOKEN_SCOPE_INSUFFICIENT") => {
                return "HTTP 403 (insufficient OAuth scope)"
            }
            Some("IAM_PERMISSION_DENIED") => return "HTTP 403 (IAM permission denied)",
            _ => (),
        }
    }
    DENIED
}

const MAX_BODY: usize = 49152;
pub(super) const STORAGE: usize = MAX_TOKEN + 1 + MAX_BODY + 2;
const SERVICES: &[&str] = &[
    "compute.googleapis.com",
    "iam.googleapis.com",
    "iamcredentials.googleapis.com",
    "storage.googleapis.com",
    "cloudresourcemanager.googleapis.com",
];

fn positive(n: &str) -> bool {
    !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u64>().is_ok()
}

fn usage<'a>(method: &str, path: &'a str) -> Option<Route<'a>> {
    let (number, tail) = path.split_once('/')?;
    if !positive(number) {
        return None;
    }
    match (method, tail) {
        ("GET", _) => {
            let service = tail
                .strip_prefix("services/")?
                .strip_suffix("?fields=name,state")?;
            SERVICES.contains(&service).then_some(Route::Admin)
        }
        ("POST", "services:batchEnable") => Some(Route::Enable),
        _ => None,
    }
}

fn role_id(id: &str) -> bool {
    let Some(account) = [
        "td_forge_compute_",
        "td_forge_upload_",
        "td_forge_backup_",
        "td_forge_login_",
    ]
    .iter()
    .find_map(|stem| id.strip_prefix(stem)) else {
        return false;
    };
    (6..=30).contains(&account.len())
        && account.starts_with(|c: char| c.is_ascii_lowercase())
        && !account.ends_with('_')
        && account
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn iam<'a>(method: &str, path: &'a str) -> Option<Route<'a>> {
    let (project, tail) = path.split_once('/')?;
    if !super::project_id(project) {
        return None;
    }
    if let Some(id) = tail.strip_prefix("roles/") {
        return (method == "GET" && role_id(id)).then_some(Route::Identity);
    }
    if matches!(tail, "roles" | "serviceAccounts") {
        return (method == "POST").then_some(Route::Admin);
    }
    let tail = tail.strip_prefix("serviceAccounts/")?;
    let (account, suffix) = tail.split_once(':').unwrap_or((tail, ""));
    if super::account_project(account)? != project {
        return None;
    }
    match (method, suffix) {
        ("GET", "") if !tail.contains(':') => Some(Route::Identity),
        ("POST", "getIamPolicy?options.requestedPolicyVersion=3") => Some(Route::EmptyPost),
        ("POST", "setIamPolicy") => Some(Route::Admin),
        _ => None,
    }
}

fn bucket<'a>(method: &str, path: &'a str) -> Option<Route<'a>> {
    if let Some(project) = path.strip_prefix("?project=") {
        return (method == "POST" && super::project_id(project)).then_some(Route::Admin);
    }
    let path = path.strip_prefix('/')?;
    let Some((bucket, tail)) = path.split_once('/') else {
        return (method == "GET" && super::bucket_name(path)).then_some(Route::Staging);
    };
    if !super::bucket_name(bucket) {
        return None;
    }
    match (method, tail) {
        ("GET", "iam?optionsRequestedPolicyVersion=3")
        | ("PUT", "iam")
        | ("GET", "o?versions=true&maxResults=100&fields=nextPageToken,items(name,generation)") => {
            Some(Route::Admin)
        }
        ("DELETE", _) => {
            let (image, generation) = tail
                .strip_prefix("o/")?
                .split_once(".tar.gz?ifGenerationMatch=")?;
            (name(image) && positive(generation)).then_some(Route::ObjectDelete)
        }
        _ => None,
    }
}

fn compute<'a>(method: &str, url: &'a str) -> Option<Route<'a>> {
    if let Some((base, query)) = url.split_once('?') {
        let (project, scope) = base.strip_prefix(GCE)?.split_once('/')?;
        if !super::project_id(project) {
            return None;
        }
        return match (method, scope, query) {
            (
                "GET",
                "global/snapshots",
                "maxResults=100&fields=nextPageToken,items(name,id,sourceDisk,sourceDiskId)",
            ) => Some(Route::Admin),
            (
                "GET",
                _,
                "maxResults=100&fields=nextPageToken,items(name,id,sourceDisk,sourceDiskId)",
            ) => {
                let zone = scope
                    .strip_prefix("zones/")?
                    .strip_suffix("/instantSnapshots")?;
                name(zone).then_some(Route::Admin)
            }
            ("GET", _, "maxResults=100&fields=nextPageToken,items(name,id,sourceSnapshot)") => {
                let zone = scope.strip_prefix("zones/")?.strip_suffix("/disks")?;
                name(zone).then_some(Route::Admin)
            }
            ("POST", _, "deletionProtection=false") => {
                let vm = base.strip_suffix("/setDeletionProtection")?;
                (super::route("gcp", "GET", vm)? == Route::Compute
                    && vm.rsplit('/').nth(1) == Some("instances"))
                .then_some(Route::EmptyPost)
            }
            _ => None,
        };
    }
    // The file-backed applet already checks the exact scope and resource name.
    if super::route("gcp", "GET", url)? != Route::Compute {
        return None;
    }
    match (method, url.rsplit('/').nth(1)?) {
        (
            "GET" | "DELETE",
            "images" | "networks" | "firewalls" | "addresses" | "subnetworks" | "disks"
            | "instances",
        )
        | ("GET", "operations") => Some(Route::Compute),
        ("GET", "resourcePolicies") if url.ends_with("-daily") => Some(Route::Compute),
        _ => None,
    }
}

pub(super) fn route<'a>(method: &str, url: &'a str) -> Option<Route<'a>> {
    if let Some(path) = url.strip_prefix("https://cloudresourcemanager.googleapis.com/v1/projects/")
    {
        let project = match method {
            "GET" => path,
            "POST" => path
                .strip_suffix(":getIamPolicy")
                .or_else(|| path.strip_suffix(":setIamPolicy"))?,
            _ => return None,
        };
        return super::project_id(project).then_some(Route::Admin);
    }
    if let Some(path) = url.strip_prefix("https://serviceusage.googleapis.com/v1/projects/") {
        return usage(method, path);
    }
    if let Some(name) = url
        .strip_prefix("https://serviceusage.googleapis.com/v1/")
        .and_then(|s| s.strip_suffix(super::syntax::ACTIVATION_FIELDS))
    {
        return (method == "GET" && super::syntax::activation_name(name))
            .then_some(Route::Activation);
    }
    if let Some(path) = url.strip_prefix("https://iam.googleapis.com/v1/projects/") {
        return iam(method, path);
    }
    if let Some(path) = url.strip_prefix("https://storage.googleapis.com/storage/v1/b") {
        if method == "GET" && super::route("gcp", method, url) == Some(Route::Metadata) {
            return Some(Route::Staging);
        }
        return bucket(method, path);
    }
    if url.starts_with(GCE) {
        return compute(method, url);
    }
    None
}

fn batch(body: &Json) -> bool {
    let Some(services) = body.get("serviceIds").and_then(Json::as_arr) else {
        return false;
    };
    matches!(body,Json::Obj(fields) if fields.len()==1)
        && (1..=SERVICES.len()).contains(&services.len())
        && services
            .iter()
            .all(|v| v.as_str().is_some_and(|s| SERVICES.contains(&s)))
}

pub(super) fn read<'a>(
    route: Route<'_>,
    method: &str,
    reader: impl Read,
    raw: &'a mut [u8],
) -> Result<(&'a str, Option<&'a [u8]>)> {
    let data = bounded(reader, raw, REFUSED)?;
    let newline = data.iter().position(|&b| b == b'\n').ok_or(REFUSED)?;
    let (token, rest) = data.split_at_checked(newline).ok_or(REFUSED)?;
    let token = std::str::from_utf8(token).map_err(|_| REFUSED)?;
    if !token_syntax(token) {
        return Err(REFUSED);
    }
    let bytes = rest.strip_prefix(b"\n").ok_or(REFUSED)?;
    if route == Route::EmptyPost || matches!(method, "GET" | "DELETE") {
        return bytes.is_empty().then_some((token, None)).ok_or(REFUSED);
    }
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    if body.len() > MAX_BODY {
        return Err(REFUSED);
    }
    let mut scratch = [0; MAX_BODY];
    let parsed = compact_object(body, &mut scratch, REFUSED)?;
    if (route == Route::Enable && !batch(&parsed)) || super::echoes(&parsed, token) {
        return Err(REFUSED);
    }
    Ok((token, Some(body)))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::{tests::with_provider, Call, Credential};
    use super::*;

    const PROJECT: &str = "https://cloudresourcemanager.googleapis.com/v1/projects/git-forge-1";
    const IAM: &str = "https://iam.googleapis.com/v1/projects/git-forge-1";
    const ACCOUNT: &str = "https://iam.googleapis.com/v1/projects/git-forge-1/serviceAccounts/forge-test@git-forge-1.iam.gserviceaccount.com";
    const POLICY: &str = "https://iam.googleapis.com/v1/projects/git-forge-1/serviceAccounts/forge-test@git-forge-1.iam.gserviceaccount.com:getIamPolicy?options.requestedPolicyVersion=3";
    const USAGE: &str = "https://serviceusage.googleapis.com/v1/projects/12345/services";
    const BUCKET: &str = "https://storage.googleapis.com/storage/v1/b/test-bucket";
    const ARCHIVE: &str =
        "https://storage.googleapis.com/storage/v1/b/test-bucket/o/image-1.tar.gz";
    const SERVER: &str = "https://compute.googleapis.com/compute/v1/projects/git-forge-1/zones/us-central1-a/instances/vm";

    fn parsed(method: &str, url: &str) -> bool {
        let args = ["operator".into(), method.into(), url.into()];
        Call::parse(&args).is_ok_and(|c| {
            matches!(c.credential, Credential::Operator)
                && c.method == method
                && url.ends_with(&c.url.path_and_query())
        })
    }

    #[test]
    fn bootstrap_accepts_only_selected_services_and_endpoints() {
        let base = "https://serviceusage.googleapis.com/v1/operations/";
        let suffix = "?fields=name,done,error(code)";
        for id in ["", "..", ".", "a/b", "a?x", "x%2f", "x#", "x:cancel"] {
            assert!(!parsed("GET", &format!("{base}{id}{suffix}")));
        }
        assert!(!parsed("POST", &format!("{base}abc{suffix}")));
        assert!(!parsed("GET", &format!("{base}abc")));
        for (method, url) in [
            ("GET", format!("{base}acf.123_a-B{suffix}")),
            ("GET", PROJECT.into()),
            ("POST", format!("{PROJECT}:getIamPolicy")),
            ("POST", format!("{PROJECT}:setIamPolicy")),
            ("POST", format!("{USAGE}:batchEnable")),
            ("POST", format!("{IAM}/serviceAccounts")),
            ("GET", ACCOUNT.into()),
            ("POST", POLICY.into()),
            ("POST", format!("{ACCOUNT}:setIamPolicy")),
            ("POST", format!("{IAM}/roles")),
            (
                "POST",
                "https://storage.googleapis.com/storage/v1/b?project=git-forge-1".into(),
            ),
            ("GET", BUCKET.into()),
            (
                "GET",
                format!("{BUCKET}/iam?optionsRequestedPolicyVersion=3"),
            ),
            ("PUT", format!("{BUCKET}/iam")),
        ] {
            assert!(parsed(method, &url), "{url}");
            for bad in [
                format!("{url}/"),
                format!("{url}#"),
                url.replace("https://", "http://"),
                url.replace(".com/", ".com.invalid/"),
                url.replace(".com/", ".com:443/"),
                url.replace("https://", "https://example@"),
                url.replace(".com/", ".com/a/../"),
                format!("{url}?alt=media"),
            ] {
                assert!(!parsed(method, &bad), "{bad}");
            }
            assert!(!parsed("DELETE", &url));
        }
        for svc in SERVICES {
            assert!(parsed("GET", &format!("{USAGE}/{svc}?fields=name,state")));
            assert!(!parsed("GET", &format!("{USAGE}/{svc}")));
        }
        for kind in ["compute", "upload", "backup", "login"] {
            assert!(parsed(
                "GET",
                &format!("{IAM}/roles/td_forge_{kind}_forge_test")
            ));
        }
        for (method, url) in [
            (
                "GET",
                format!("{USAGE}/other.googleapis.com?fields=name,state"),
            ),
            ("POST", format!("{USAGE}:disable")),
            (
                "POST",
                format!("{}:batchEnable", USAGE.replace("12345", "0001")),
            ),
            ("GET", format!("{IAM}/roles/td_forge_owner_forge_test")),
            ("GET", ACCOUNT.replace("@git-forge-1", "@other-project")),
            ("POST", POLICY.replace("=3", "=1")),
            ("POST", format!("{ACCOUNT}:getIamPolicy")),
            ("POST", format!("{ACCOUNT}/keys")),
            ("POST", format!("{BUCKET}/iam")),
            ("GET", format!("{BUCKET}/iam")),
            ("GET", format!("{PROJECT}:getIamPolicy")),
            ("GET", format!("{ACCOUNT}:")),
        ] {
            assert!(!parsed(method, &url), "{url}");
        }
    }

    #[test]
    fn teardown_is_limited_to_named_resources_and_fixed_list_projections() {
        let base = format!("{GCE}git-forge-1");
        for collection in [
            "global/images",
            "global/networks",
            "global/firewalls",
            "regions/us-central1/addresses",
            "regions/us-central1/subnetworks",
            "zones/us-central1-a/disks",
            "zones/us-central1-a/instances",
        ] {
            let url = format!("{base}/{collection}/vm");
            assert!(parsed("GET", &url));
            assert!(parsed("DELETE", &url));
            assert!(!parsed("POST", &url));
            assert!(!parsed("DELETE", &format!("{base}/{collection}")));
            assert_eq!(super::super::route("gcp", "DELETE", &url), None);
        }
        for path in [
            format!("{base}/global/operations/operation-1"),
            format!("{base}/regions/us-central1/operations/operation-1"),
            format!("{base}/zones/us-central1-a/operations/operation-1"),
            format!("{base}/regions/us-central1/resourcePolicies/vm-daily"),
            format!("{base}/zones/us-central1-a/instantSnapshots?maxResults=100&fields=nextPageToken,items(name,id,sourceDisk,sourceDiskId)"),
            format!("{base}/global/snapshots?maxResults=100&fields=nextPageToken,items(name,id,sourceDisk,sourceDiskId)"),
            format!("{base}/zones/us-central1-a/disks?maxResults=100&fields=nextPageToken,items(name,id,sourceSnapshot)"),
            format!("{BUCKET}/o?versions=true&maxResults=100&fields=nextPageToken,items(name,generation)"),
            format!("{ARCHIVE}?fields=bucket,name,generation,size,crc32c,contentEncoding"),
        ]{
            assert!(parsed("GET",&path),"{path}");
            assert!(!parsed("DELETE",&path));
            assert!(!parsed("GET",&format!("{path}&pageToken=abc")));
        }
        assert!(!parsed("DELETE", &format!("{base}/global/snapshots/vm")));
        assert!(!parsed(
            "DELETE",
            &format!("{base}/zones/us-central1-a/instantSnapshots/saved")
        ));
        assert!(!parsed("GET", ARCHIVE));
        assert!(!parsed("DELETE", ARCHIVE));
        assert!(!parsed(
            "POST",
            &format!("{SERVER}/setDeletionProtection?deletionProtection=true")
        ));
        assert!(!parsed("POST", &format!("{SERVER}/start")));
        for gen in [
            "0",
            "01",
            "-1",
            "+10",
            "40&alt=media",
            "10#",
            "18446744073709551616",
        ] {
            assert!(!parsed(
                "DELETE",
                &format!("{ARCHIVE}?ifGenerationMatch={gen}")
            ));
        }
    }

    fn wire(method: &str, url: &str, body: &str, status: u16, reply: &str) -> Result<String> {
        let args = ["operator".into(), method.into(), url.into()];
        let mut call = Call::parse(&args)?;
        let target = call.url.path_and_query().to_owned();
        assert!(url.ends_with(&target));
        let data = format!("OpEraTor-aB+/==\n{body}");
        with_provider(
            method,
            &target,
            body.as_bytes(),
            status,
            reply,
            |headers| {
                assert!(headers.contains("\r\nauthorization: Bearer OpEraTor-aB+/==\r\n"));
                if method == "POST" && body.is_empty() {
                    assert!(headers.contains("\r\ncontent-length: 0\r\n"));
                }
            },
            |client, url, out| {
                call.url = url;
                call.execute(client, data.as_bytes(), out)
            },
        )
    }

    #[test]
    fn operator_wire_uses_the_literal_method_body_and_credential() {
        let policy = format!(r#"{{"etag":"{}"}}"#, "A".repeat(4096));
        let unlock = format!("{SERVER}/setDeletionProtection?deletionProtection=false");
        let del = format!("{ARCHIVE}?ifGenerationMatch=77");
        let batch = format!("{USAGE}:batchEnable");
        for (method, url, body) in [
            ("GET", PROJECT, ""),
            ("POST", POLICY, ""),
            ("POST", &unlock, ""),
            ("PUT", &format!("{BUCKET}/iam"), &policy),
            ("DELETE", SERVER, ""),
            (
                "POST",
                &batch,
                r#"{"serviceIds":["compute.googleapis.com","iam.googleapis.com"]}"#,
            ),
        ] {
            assert_eq!(
                wire(method, url, body, 200, "{ }").unwrap(),
                "{\"status\":200,\"body\":{}}\n"
            );
        }
        assert_eq!(
            wire("DELETE", &del, "", 204, "").unwrap(),
            "{\"status\":204,\"body\":{}}\n"
        );
        assert!(wire("DELETE", &del, "", 200, "{}").is_err());
        assert!(wire("DELETE", &del, "", 204, "{}").is_err());
        assert!(wire("DELETE", SERVER, "", 204, "").is_err());
        assert!(wire("POST", POLICY, "", 302, "{}").is_err());
        assert!(wire("GET", ACCOUNT, "", 200, r#"{"error":{}}"#).is_err());
        assert!(wire(
            "GET",
            ACCOUNT,
            "",
            200,
            r#"{"detail":"OpEraTor-\u0061B+/=="}"#
        )
        .is_err());
    }

    #[test]
    fn operator_failures_expose_only_fixed_categories() {
        assert_eq!(wire("GET","https://serviceusage.googleapis.com/v1/operations/abc?fields=name,done,error(code)","",200,r#"{"done":true,"error":{"code":9,"message":"private"}}"#),
            Err("API activation failed, check billing and service prerequisites"));
        let disabled =
            r#"{"error":{"message":"private","details":[{"reason":"SERVICE_DISABLED"}]}}"#;
        assert_eq!(
            wire("GET", PROJECT, "", 403, disabled),
            Err("HTTP 403 (API disabled)")
        );
        assert_eq!(wire("GET", PROJECT, "", 403, "private"), Err("HTTP 403"));
        assert_eq!(wire("POST", POLICY, "", 400, "private"), Err("HTTP 400"));
        assert_eq!(
            wire("GET", PROJECT, "", 200, "private"),
            Err("HTTP 200 (unverified reply)")
        );
    }

    #[test]
    fn absence_requires_service_specific_evidence() {
        let iam = r#"{"error":{"code":404,"status":"NOT_FOUND"}}"#;
        let gcs = r#"{"error":{"code":404,"errors":[{"reason":"notFound"}]}}"#;
        for (endpoint, body) in [(ACCOUNT, iam), (BUCKET, gcs), (SERVER, gcs)] {
            assert_eq!(
                wire("GET", endpoint, "", 404, body).unwrap(),
                "{\"status\":404,\"body\":{}}\n"
            );
            assert_eq!(wire("GET", endpoint, "", 403, body), Err("HTTP 403"));
        }
        for (method, url, body) in [
            ("GET", ACCOUNT, gcs),
            ("GET", BUCKET, iam),
            (
                "GET",
                ACCOUNT,
                r#"{"error":{"code":404,"status":"NOT_FOUND","errors":[{"reason":"forbidden"}]}}"#,
            ),
            ("GET", PROJECT, iam),
            ("POST", POLICY, iam),
            ("DELETE", SERVER, gcs),
        ] {
            assert_eq!(
                wire(method, url, "", 404, body),
                Err("HTTP 404 (absence unconfirmed)")
            );
        }
    }

    #[test]
    fn operator_input_is_a_single_bounded_record() {
        let mut storage = [0; STORAGE];
        for invalid in [
            "",
            "secret",
            "\n{}",
            "secret\r\n{}",
            "secret\n",
            "secret\n[]",
            "secret\n{ }",
            "secret\n{}\n\n",
            "secret\n{}{}",
            "secret\n{\"key\":0,\"key\":1}",
            "secret\n{\"echo\":\"secret\"}",
            &format!("{}\n{{}}", "b".repeat(MAX_TOKEN + 1)),
            &format!("secret\n{{\"q\":\"{}\"}}", "a".repeat(MAX_BODY - 7)),
        ] {
            assert!(read(Route::Admin, "PUT", invalid.as_bytes(), &mut storage).is_err());
        }
        let max = format!(
            "{}\n{{\"q\":\"{}\"}}\n",
            "b".repeat(MAX_TOKEN),
            "a".repeat(MAX_BODY - 8)
        );
        assert!(read(Route::Admin, "PUT", max.as_bytes(), &mut storage).is_ok());
        for (route, method) in [
            (Route::Admin, "GET"),
            (Route::ObjectDelete, "DELETE"),
            (Route::EmptyPost, "POST"),
        ] {
            assert!(read(route, method, b"secret\n{}".as_slice(), &mut storage).is_err());
        }
        for bad in [
            r#"{"serviceIds":[]}"#,
            r#"{"serviceIds":["example.org"]}"#,
            r#"{"serviceIds":["compute.googleapis.com"],"extra":true}"#,
        ] {
            assert!(read(
                Route::Enable,
                "POST",
                format!("secret\n{bad}").as_bytes(),
                &mut storage
            )
            .is_err());
        }
    }
}
