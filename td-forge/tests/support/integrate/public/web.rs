use super::*;

fn cgi(f: &Fixture, method: &str, path: &str, query: &str) -> Command {
    let mut cmd = f.command(&["public-cgi", "site"]);
    cmd.env_clear()
        .env("REQUEST_METHOD", method)
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query);
    cmd
}

fn get(f: &Fixture, query: &str, status: u16) -> String {
    let response = cgi(f, "GET", "", query).output().unwrap();
    assert!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    let page = String::from_utf8(response.stdout).unwrap();
    assert!(page.starts_with(&format!("Status: {status} ")), "{page}");
    let (head, body) = page.split_once("\r\n\r\n").unwrap();
    assert!(head.contains("Content-Type: text/html; charset=utf-8"));
    assert!(head.contains("Content-Security-Policy: default-src 'none'"));
    assert!(head.contains("X-Content-Type-Options: nosniff"));
    assert!(head.contains(&format!("Content-Length: {}", body.len())));
    body.to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn tip_pinned_inert_pages() {
    let (f, p) = files("sha256");
    let home = get(&f, "", 200);
    assert!(home.contains(&format!("href=\"?tree={}&amp;path=src\"", p.tip)));
    assert!(home.contains("<bdi>vendor</bdi>") && !home.contains("path=vendor"));
    assert!(!home.contains(TOPIC) && !home.contains(&p.ticket));
    assert_eq!(get(&f, &format!("tree={}", p.tip), 200), home);
    assert!(cgi(&f, "GET", "/", "")
        .output()
        .unwrap()
        .stdout
        .ends_with(home.as_bytes()));
    get(&f, &format!("file={}&path=src", p.tip), 404);
    get(&f, &format!("tree={}&path=src/image", p.tip), 404);
    let tree = get(&f, &format!("tree={}&path=src", p.tip), 200);
    let link = format!("file={}&path=src/code%20%26%20text", p.tip);
    assert!(tree.contains(&link.replace('&', "&amp;")));
    assert!(tree.contains("code &amp; text"));
    let page = get(&f, &link, 200);
    assert!(page.contains("fn &lt;main&gt;()"));
    assert!(page.contains(&format!(
        "href=\"?tree={}&amp;path=src\"><bdi>Parent directory",
        p.tip
    )));
    assert!(!page.contains("<main>()"));
    assert!(get(&f, &format!("file={}&path=src/image", p.tip), 200).contains("Binary"));
    assert!(get(&f, &format!("file={}&path=src/link", p.tip), 200).contains("../repo"));
    for bad in [
        "path=src",
        "tree=xyz",
        "file=",
        "file=0&path=src",
        "tree=0&tree=0",
    ] {
        get(&f, bad, 400);
    }
    for bad in [
        "..",
        "src//x",
        "src/%",
        "%00",
        "src/.Git",
        "src/x&file=y",
        "%2E%2E",
        "src/+",
    ] {
        get(&f, &format!("file={}&path={bad}", p.tip), 400);
    }
    for path in ["vendor", "src/link/db", "not-found"] {
        get(&f, &format!("file={}&path={path}", p.tip), 404);
    }
    let later = next(&f, &p.tip, 5, "private");
    assert_eq!(get(&f, "", 200), home);
    f.run(&publish(&later, &p.tip));
    get(&f, &link, 409);
    assert!(get(&f, "", 200).contains(&later.tip));
    fs::write(f.scratch.join("site/b/snapshot.idx"), []).unwrap();
    let failed = get(&f, "", 500);
    assert!(!failed.contains("site") && !failed.contains(&later.ticket));
}

#[test]
#[ignore = "requires host Git"]
fn raw_names_and_content_stay_data() {
    use std::os::unix::ffi::OsStrExt;
    let (f, base) = start("sha1", "topic");
    f.run(&["init-public", "site"]);
    get(&f, "", 404);
    let root = f.scratch.path();
    let name = std::ffi::OsStr::from_bytes(b"\xff\n<&\"' +%");
    fs::write(root.join(name), b"</code><script>ignored</script>\r\n").unwrap();
    fs::write(root.join("large"), vec![b'a'; (128 << 10) + 1]).unwrap();
    f.git(&["add", "--", "large", ":(glob)*%"]);
    let p = next(&f, &base, 3, "files");
    f.run(&publish(&p, "-"));
    let home = get(&f, "", 200);
    assert!(home.contains(r"\xff\x0a&lt;&amp;&quot;&#39; +%"));
    let query = format!("file={}&path=%FF%0A%3C%26%22%27%20%2B%25", p.tip);
    assert!(home.contains(&query.replace('&', "&amp;")));
    let file = get(&f, &query, 200);
    assert!(!file.contains("<script>"));
    assert!(file.contains("&lt;/script&gt;\n</code>"));
    assert!(get(&f, &format!("file={}&path=large", p.tip), 200).contains("128 KiB"));
    for (method, path, status) in [("GET", "/private", "404"), ("POST", "", "405")] {
        let r = cgi(&f, method, path, "").output().unwrap();
        if status == "405" {
            assert!(String::from_utf8_lossy(&r.stdout).contains("\r\nAllow: GET\r\n"));
        }
        assert!(
            r.status.success()
                && r.stdout
                    .starts_with(format!("Status: {status} ").as_bytes())
        );
    }
}
