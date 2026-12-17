//! Merge one unconditional grant into a complete getIamPolicy response.
use crate::profile::{field, Result};
use core::fmt;
use td_json::arena::{Array, Value};
use td_json::write_escaped;

const INVALID: &str = "malformed or unsupported IAM policy";

fn identifier(text: &str) -> bool {
    !text.is_empty() && !text.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn check_member(member: &str) -> Result<()> {
    if !identifier(member) {
        return Err(INVALID);
    }
    if member.eq_ignore_ascii_case("allUsers")
        || member.eq_ignore_ascii_case("allAuthenticatedUsers")
    {
        return Err("refusing a public IAM policy");
    }
    Ok(())
}

fn binding(
    f: &mut fmt::Formatter<'_>,
    role: &str,
    existing: Option<Array<'_>>,
    member: &str,
) -> fmt::Result {
    f.write_str(r#"{"role":"#)?;
    write_escaped(role, f)?;
    f.write_str(r#","members":["#)?;
    for value in existing.into_iter().flatten() {
        value.write_json(f)?;
        f.write_str(",")?;
    }
    write_escaped(member, f)?;
    f.write_str("]}")
}

pub(super) fn merge<'a>(
    policy: Value<'_>,
    role: &str,
    member: &str,
    bucket: bool,
    out: &'a mut [u8],
) -> Result<Option<&'a str>> {
    check_member(member)?;
    if !identifier(role) || role.contains("_withcond_") {
        return Err("invalid IAM role");
    }
    let fields = policy.as_object().ok_or(INVALID)?;
    if !identifier(field(policy, "etag")?) {
        return Err("missing IAM policy etag");
    }
    let mut bindings = None;
    let mut v3 = false;
    for (key, value) in fields {
        match key {
            "etag" => (),
            "version" => match value.as_number() {
                Some("0" | "1") => (),
                Some("3") => v3 = true,
                _ => return Err(INVALID),
            },
            "bindings" => bindings = Some(value.as_array().ok_or(INVALID)?),
            "kind" if bucket && value.as_str() == Some("storage#policy") => (),
            "resourceId" if bucket && value.as_str().is_some_and(identifier) => (),
            "auditConfigs" if !bucket => {
                if !value
                    .as_array()
                    .ok_or(INVALID)?
                    .all(|c| c.as_object().is_some())
                {
                    return Err(INVALID);
                }
            }
            _ => return Err(INVALID),
        }
    }

    let mut target = None;
    let mut granted = false;
    let mut conditional = false;
    for (index, entry) in bindings.into_iter().flatten().enumerate() {
        let name = field(entry, "role")?;
        // A v1 projection can hide a condition behind a mangled role name.
        if !identifier(name) || name.contains("_withcond_") {
            return Err(INVALID);
        }
        let members = entry
            .get("members")
            .and_then(Value::as_array)
            .ok_or(INVALID)?;
        let condition = entry.get("condition");
        if members.len() == 0
            || entry.as_object().ok_or(INVALID)?.len() != 2 + usize::from(condition.is_some())
        {
            return Err(INVALID);
        }
        if let Some(expr) = condition {
            if !v3 || field(expr, "expression")?.trim().is_empty() {
                return Err(INVALID);
            }
        }
        let mut present = false;
        for value in members {
            let principal = value.as_str().ok_or(INVALID)?;
            check_member(principal)?;
            present |= principal.eq_ignore_ascii_case(member);
        }
        if name == role {
            if condition.is_some() {
                conditional = true;
            } else {
                if target.is_some() {
                    return Err("ambiguous IAM role bindings");
                }
                target = Some((index, members));
                granted = present;
            }
        }
    }
    // Check the entire policy for public grants even on readback.
    if granted {
        return Ok(None);
    }
    if conditional {
        return Err("refusing to widen a conditional IAM grant");
    }

    let body = fmt::from_fn(|f| {
        if !bucket {
            f.write_str(r#"{"policy":"#)?;
        }
        f.write_str(r#"{"bindings":["#)?;
        for (index, entry) in bindings.into_iter().flatten().enumerate() {
            if index != 0 {
                f.write_str(",")?;
            }
            if let Some((_, members)) = target.filter(|(i, _)| *i == index) {
                binding(f, role, Some(members), member)?;
            } else {
                entry.write_json(f)?;
            }
        }
        if target.is_none() {
            if bindings.is_some_and(|b| b.len() != 0) {
                f.write_str(",")?;
            }
            binding(f, role, None, member)?;
        }
        f.write_str("]")?;
        for (key, value) in fields {
            if key != "bindings" {
                f.write_str(",")?;
                write_escaped(key, f)?;
                f.write_str(":")?;
                value.write_json(f)?;
            }
        }
        f.write_str(if bucket { "}" } else { "}}" })
    });
    td_alloc::format_into(out, format_args!("{body}"))
        .map(Some)
        .map_err(|_| "IAM policy exceeds request buffer")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;
    use td_json::arena::Token;

    const ROLE: &str = "projects/forge-test/roles/forge";
    const MEMBER: &str = "user:ops@example.org";

    fn grant<'a>(json: &str, bucket: bool, out: &'a mut [u8]) -> Result<Option<&'a str>> {
        let mut buf = [0; 4096];
        let bytes = buf.get_mut(..json.len()).ok_or(INVALID)?;
        bytes.copy_from_slice(json.as_bytes());
        let mut tokens = [Token::EMPTY; 256];
        merge(crate::parse(bytes, &mut tokens)?, ROLE, MEMBER, bucket, out)
    }

    #[test]
    fn extend_only_the_unconditional_binding() {
        let json = r#"{
            "version":3, "etag":"BwWWja0YfJA=",
            "auditConfigs":[{"service":"allServices","auditLogConfigs":[{"logType":"DATA_WRITE"}]}],
            "bindings":[
                {"role":"roles/viewer","members":["user:ops@example.org"]},
                {"role":"projects/forge-test/roles/forge","members":["group:team@example.org"]},
                {"role":"roles/other","members":["user:test@example.org"],
                 "condition":{"title":"Limited \"access\"","expression":"resource.name == \"test\""}}
            ]
        }"#;
        let expected = json.replace(
            r#""group:team@example.org""#,
            r#""group:team@example.org","user:ops@example.org""#,
        );
        let mut buf = [0; 2048];
        let body = grant(json, false, &mut buf).unwrap().unwrap();
        let response = td_json::parse(body).unwrap();
        assert_eq!(body, response.to_string());
        let updated = response["policy"].to_canonical();
        assert_eq!(updated, td_json::parse(&expected).unwrap().to_canonical());
        assert_eq!(grant(&updated, false, &mut []), Ok(None));
    }

    #[test]
    fn insert_first_grant_into_empty_account_or_bucket() {
        let mut out = [0; 512];
        let body = grant(r#"{"etag":"ACAB"}"#, false, &mut out)
            .unwrap()
            .unwrap();
        assert_eq!(
            body,
            r#"{"policy":{"bindings":[{"role":"projects/forge-test/roles/forge","members":["user:ops@example.org"]}],"etag":"ACAB"}}"#
        );
        let json = r#"{"kind":"storage#policy","resourceId":"projects/_/buckets/test","etag":"aQ==","bindings":[],"version":1}"#;
        let body = grant(json, true, &mut out).unwrap().unwrap();
        assert_eq!(
            body,
            r#"{"bindings":[{"role":"projects/forge-test/roles/forge","members":["user:ops@example.org"]}],"etag":"aQ==","kind":"storage#policy","resourceId":"projects/_/buckets/test","version":1}"#
        );
        assert_eq!(grant(body, true, &mut []), Ok(None));
        let size = body.len();
        for n in 0..size {
            assert!(grant(json, true, &mut out[..n]).is_err());
        }
        assert_eq!(
            grant(json, true, &mut out[..size]).unwrap().unwrap().len(),
            size
        );
    }

    #[test]
    fn append_without_replacing_bucket_bindings() {
        let json = r#"{"etag":"bQ==","version":3,"bindings":[
            {"role":"roles/storage.legacyBucketOwner","members":["projectOwner:forge-test"]},
            {"role":"roles/other","members":["user:test@example.org"],
             "condition":{"title":"Disabled","expression":"false"}}
        ]}"#;
        let mut out = [0; 1024];
        let body = grant(json, true, &mut out).unwrap().unwrap();
        let actual = td_json::parse(body).unwrap();
        let expected = td_json::parse(json).unwrap();
        let bindings = actual["bindings"].as_array().unwrap();
        assert_eq!(bindings.len(), 3);
        for i in 0..2 {
            assert_eq!(
                bindings[i].to_canonical(),
                expected["bindings"][i].to_canonical()
            );
        }
        assert_eq!(bindings[2]["role"].as_str(), Some(ROLE));
        assert_eq!(bindings[2]["members"][0].as_str(), Some(MEMBER));
        assert_eq!(grant(body, true, &mut []), Ok(None));
    }

    #[test]
    fn fail_closed_on_uncertain_or_public_policy_even_after_a_match() {
        let mut out = [0; 2048];
        for json in [
            r#"{}"#,
            r#"{"etag":""}"#,
            r#"{"etag":"ACAB","version":2}"#,
            r#"{"etag":"ACAB","bindings":null}"#,
            r#"{"etag":"ACAB","bindings":[],"newField":false}"#,
            r#"{"etag":"ACAB","bindings":[{"role":"roles/viewer_withcond_123","members":["user:a@example.org"]}]}"#,
            r#"{"etag":"ACAB","version":1,"bindings":[{"role":"roles/viewer","members":["user:a@example.org"],"condition":{"expression":"false"}}]}"#,
            r#"{"etag":"ACAB","version":3,"bindings":[{"role":"projects/forge-test/roles/forge","members":["user:Ops@example.org"],"condition":{"expression":"false"}}]}"#,
        ] {
            assert!(grant(json, false, &mut out).is_err(), "{json}");
        }
        let existing =
            r#"{"role":"projects/forge-test/roles/forge","members":["user:ops@example.org"]}"#;
        for invalid in [
            existing,
            r#"{"role":"roles/viewer","members":[]}"#,
            r#"{"role":"roles/viewer","members":[42]}"#,
            r#"{"role":"roles/viewer","members":["allUsers"]}"#,
            r#"{"role":"roles/viewer","members":["allAuthenticatedUsers"]}"#,
            r#"{"role":"roles/viewer","members":["user:test@example.org"],"condition":null}"#,
            r#"{"role":"roles/viewer","members":["user:test@example.org"],"unsupported":true}"#,
        ] {
            let json =
                format!(r#"{{"version":3,"etag":"ACAB","bindings":[{existing},{invalid}]}}"#);
            for bucket in [true, false] {
                assert!(grant(&json, bucket, &mut out).is_err(), "{json}");
            }
        }
    }
}
