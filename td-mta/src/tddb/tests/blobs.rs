//! Bytes a device uploads and downloads.
use super::*;
use super::{super::Owner, settings::soon};
use crate::{https_download, https_upload};

const LINE: &str = "text/plain; charset=utf-8";

/// The id of `bytes`, uploaded with `password`.
pub(super) fn upload(
    service: Service<'_>,
    password: &DevicePassword,
    bytes: &[u8],
) -> Result<String, Error> {
    web(
        service,
        password.expose(),
        |api, device, credentials, deadline| {
            let request = https_upload::Request {
                account: ALICE,
                device,
                credentials,
                framing: Framing::Length(bytes.len() as u64),
                content_type: LINE,
                prefix: &[],
                deadline,
                body_deadline: deadline,
                expect_continue: false,
            };
            let mut wire = Wire(bytes, Vec::new());
            let answer = api.receive(request, &mut wire, &Control::default())?;
            let answer: Json = td_json::parse_slice(answer.bytes()?).unwrap();
            assert_eq!(answer["accountId"], json!(local(ALICE)));
            assert_eq!(answer["size"], json!(bytes.len()));
            assert_eq!(answer["type"], json!(LINE));
            Ok(answer["blobId"].as_str().unwrap().to_owned())
        },
    )
}

/// The bytes of `blob`, downloaded with `password`.
pub(super) fn download(
    site: &Site,
    password: &DevicePassword,
    blob: &str,
) -> Result<Vec<u8>, Error> {
    let target = format!(
        "/jmap/download/{}/{blob}/a.txt?type=text%2Fplain",
        local(ALICE)
    );
    let target = https_download::Target::parse(&target).unwrap();
    web(
        site.service(),
        password.expose(),
        |api, device, credentials, deadline| {
            let request = https_download::Request {
                keep_alive: false,
                target: &target,
                device,
                credentials,
                deadline,
            };
            let mut wire = Wire(&[], Vec::new());
            match api.download(request, &mut wire, &Control::default()) {
                Ok(_) => Ok(wire.body().to_vec()),
                Err(Unserved::Before(error)) => Err(error),
                Err(error) => panic!("{error:?}"),
            }
        },
    )
}

/// What Alice's account uses: body bytes, bodies and bytes of uploads.
pub(super) fn usage(site: &Site) -> [u64; 3] {
    let [bytes, bodies, uploads, ..] = holdings(site);
    [bytes, bodies, uploads]
}

#[test]
fn an_upload_is_its_devices_until_a_message_uses_it() {
    let site = Site::new();
    let bytes: Vec<u8> = (0..100_000u32).map(|n| (n % 251) as u8).collect();
    let blob = upload(site.service(), &site.password, &bytes).unwrap();
    assert_eq!(download(&site, &site.password, &blob).unwrap(), bytes);
    let other = download(&site, &site.phone, &blob);
    assert_eq!(other, Err(Error::NotFound));
    assert_eq!(usage(&site), [100_000, 1, 100_000]);
    // Nothing is stored for a device or an account that is not Alice's.
    let foreign = upload(site.service(), &site.bobs, b"x");
    assert_eq!(foreign, Err(Error::Forbidden));
    let empty = upload(site.service(), &site.password, b"").unwrap();
    assert_eq!(download(&site, &site.password, &empty).unwrap(), b"");
    // Received mail is every device's.
    deliver(site.service(), &["alice@example.test"], MESSAGE);
    let args = json!({"ids": changes::emails(&site), "properties": ["blobId"]});
    let answer = changes::ask(site.service(), &site.phone, "Email/get", args);
    let blob = answer["list"][0]["blobId"].as_str().unwrap();
    let mail = download(&site, &site.phone, blob).unwrap();
    assert!(mail.ends_with(MESSAGE.as_bytes()));
}

#[test]
fn uploads_have_their_own_limit_and_expire() {
    let site = Site::new();
    let fill = vec![7; 1 << 20];
    let first = upload(site.service(), &site.password, &fill).unwrap();
    let more = |bytes: &[u8]| upload(site.service(), &site.password, bytes);
    assert_eq!(more(b"x"), Err(Error::Quota));
    let clock = RuntimeClock::new();
    let limits = crate::limits::Limits::default();
    let expire = |keep_ms| {
        let mut service = site.service();
        service.quotas.upload_bytes *= 2;
        let device = Presented::parse(site.password.expose()).unwrap();
        let end = Instant::now() + Duration::from_secs(300);
        let entropy = SystemEntropy::try_new().unwrap();
        let changes = service.changes(ALICE, &device, &clock, &limits, end, entropy);
        let blob = changes.unwrap().upload(&fill, keep_ms).unwrap().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        local(blob)
    };
    let second = expire(10);
    let gone = download(&site, &site.password, &second);
    assert_eq!(gone, Err(Error::NotFound));
    assert_eq!(usage(&site), [2 << 20, 2, 2 << 20]);
    // The next upload takes the room of the one that expired, and no other.
    assert_eq!(more(b"x"), Err(Error::Quota));
    let third = expire(60_000);
    assert_eq!(usage(&site), [2 << 20, 2, 2 << 20]);
    for blob in [first, third] {
        assert_eq!(download(&site, &site.password, &blob).unwrap(), fill);
    }
}

#[test]
fn an_upload_whose_answer_is_lost_is_stored_once() {
    let mut site = Site::new();
    let run = site.run.clone();
    for (count, cut) in [Cut::Before, Cut::After].into_iter().enumerate() {
        let relay = Relay::new(&run, Role::Frontend, cut, 1);
        site.run = relay.run();
        let blob = upload(site.service(), &site.password, b"once").unwrap();
        assert_eq!(relay.cuts.load(Ordering::SeqCst), 0);
        site.run.clone_from(&run);
        assert_eq!(download(&site, &site.password, &blob).unwrap(), b"once");
        assert_eq!(usage(&site)[1], count as u64 + 1);
    }
}

#[test]
fn an_upload_gets_the_room_of_every_expired_one() {
    const AGE: &str = "
command uploads_age(account bytes(16)) for owner {
    let all = select blob_id from leases where account = $account limit 200;
    for x in all {
        update leases set expires_at = now()
            where account = $account and blob_id = x.blob_id;
    }
}
";
    let site = Site::with([td_mta_schema::SCHEMA, AGE].concat().leak());
    // More than one upload removes at once.
    let few = vec![7; (1 << 20) / 80];
    for _ in 0..80 {
        upload(site.service(), &site.password, &few).unwrap();
    }
    let fill = vec![8; 1 << 20];
    let more = || upload(site.service(), &site.password, &fill);
    assert_eq!(more(), Err(Error::Quota));
    let mut db = connect(&site.mail, &site.run, Role::Owner, &site.budget);
    call(&mut db, "uploads_age", &[Value::Bytes(ALICE.as_bytes())]).unwrap();
    let blob = more().unwrap();
    assert_eq!(download(&site, &site.password, &blob).unwrap(), fill);
    assert_eq!(usage(&site), [1 << 20, 1, 1 << 20]);
}

/// A message with a photo of so many bytes, which is sent as a third more.
pub(super) fn with_a_photo(bytes: usize) -> String {
    let line = format!("{}\r\n", "QUJD".repeat(19));
    let part = line.repeat(bytes / 57 + 1);
    format!(
        "Subject: Photos\r\nMIME-Version: 1.0\r\n\
         Content-Type: multipart/mixed; boundary=b\r\n\r\n\
         --b\r\nContent-Type: text/plain\r\n\r\nHere they are.\r\n\
         --b\r\nContent-Type: image/jpeg\r\n\
         Content-Disposition: attachment; filename=photo.jpg\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{part}--b--\r\n"
    )
}

#[test]
fn a_message_with_a_large_attachment_is_kept_whole() {
    let mail = with_a_photo(10_000_000);
    // The store grows for it while the sender waits.
    let store = Server::sized(td_mta_schema::SCHEMA, "18M", "max-size 1G\ngrow-below 0\n");
    let mut site = Site::on(td_mta_schema::SCHEMA, store);
    site.quotas.body_bytes = 1 << 30;
    let reply = send(
        site.service(),
        &["alice@example.test"],
        &mail,
        None,
        300_000,
    );
    assert!(reply.starts_with("250 "), "{reply}");
    assert!(site.store.stat("grows ") > 0);
    let ids = [local(all(&site, EmailScope::All, true, 1).0[0])];
    let args = json!({"ids": ids, "properties": ["blobId"]});
    let shown = super::changes::ask(site.service(), &site.password, "Email/get", args);
    let blob = shown["list"][0]["blobId"].as_str().unwrap();
    let whole = download(&site, &site.password, blob).unwrap();
    assert!(whole.ends_with(&mail.as_bytes()[mail.len() - 13_000_000..]));
}

#[test]
fn the_fullest_account_is_known_before_it_refuses_anything() {
    let site = Site::new();
    for part in 0..7u8 {
        upload(site.service(), &site.password, &[part; 1000]).unwrap();
    }
    let mut owner = Owner::open(site.service().store, soon(), true).unwrap();
    let mut percent = |body_bytes, blob_count, most| {
        let quotas = Quotas {
            body_bytes,
            blob_count,
            ..site.quotas
        };
        let full = owner.fullest_of(quotas, most).unwrap().unwrap();
        assert_eq!(full.account, ALICE);
        full.percent
    };
    let all = u64::MAX;
    assert_eq!(percent(10_000, 100, all), 70);
    assert_eq!(percent(100_000, 10, all), 70);
    assert_eq!(percent(7001, 100, all), 99);
    assert_eq!(percent(3500, 0, all), 700);
    assert_eq!(percent(all, all, all), 0);
    // A store may hold less than an account.
    assert_eq!(percent(100_000, 100, 10_000), 70);
}
