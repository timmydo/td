//! Date arithmetic, built-in calls and host time zones (§21.4).
use super::run::{cases, engine, Opts, TestHost};
use crate::Outcome;

#[test]
fn epoch_and_limits() {
    cases(&[
        ("print(new Date(-1).toISOString()); print(Date.UTC(0, -1, 32));", "1969-12-31T23:59:59.999Z\n-2208988800000\n"),
        ("for (let t of [-8640000000000000,8640000000000000]) {let d=new Date(t); print(d.toISOString()); print(Date.parse(d)===t && Date.parse(d.toUTCString())===t);}",
         "-271821-04-20T00:00:00.000Z\ntrue\n+275760-09-13T00:00:00.000Z\ntrue\n"),
        ("let d=new Date(-0.5); print(Object.is(+d,0)); d.setTime(8640000000000001); print(d); print(d.toJSON()); try{ d.toISOString() }catch(e){print(e instanceof RangeError)}", "true\nInvalid Date\nnull\ntrue\n"),
    ]);
}

#[test]
fn large_cancelling_year_and_month() {
    cases(&[(
        "for (let t of [Date.UTC(-4503599627368496,54043195528445960), Date.UTC(4503599627372498,-54043195528445968),Date.UTC(2**130,-12*2**130)]) print(new Date(t).toISOString());",
        "2000-09-01T00:00:00.000Z\n2000-09-01T00:00:00.000Z\n0000-01-01T00:00:00.000Z\n",
    )]);
}

#[test]
fn zones_and_midnight_require_a_valid_time() {
    cases(&[(
        "for (let s of ['1970Z','1970-01z','1970-01-01Z','1969-12-31T24:00:00.0001Z','Thu Jan 01 1970 24:00:00 GMT+0000']) print(Date.parse(s));",
        "NaN\nNaN\nNaN\nNaN\nNaN\n",
    )]);
}

#[test]
fn parse_format_and_normalize() {
    cases(&[
        ("for (let s of ['1970','1970-01','1970-01-01T00:00Z','1969-12-31T24:00:00.000Z','+001970-01-01T03:30:00+03:30']) print(Date.parse(s));",
         "0\n0\n0\n0\n0\n"),
        ("for (let s of ['-000000', '2000-13', '2000-01-00', '2000-12-01T24:01', '1970T00:00:60Z', '2000T00:00+24:00', '2000T00:00Z!']) print(Date.parse(s));",
         "NaN\nNaN\nNaN\nNaN\nNaN\nNaN\nNaN\n"),
        ("let d=new Date('2000-03-01T00:00:00.1234Z'); d.setUTCMonth(2,0); print(d.toISOString()); d.setUTCFullYear(1900); print(d.toISOString()); d.setYear(99); print(d.getYear()); print(d.toGMTString===d.toUTCString);",
         "2000-02-29T00:00:00.123Z\n1900-03-01T00:00:00.123Z\n99\ntrue\n"),
        ("let d=new Date(0); print(d.toLocaleString()); print(d.toDateString()); print(d.toTimeString()); print(d.toUTCString());",
         "1/1/1970, 12:00:00 AM\nThu Jan 01 1970\n00:00:00 GMT+0000\nThu, 01 Jan 1970 00:00:00 GMT\n"),
    ]);
}

#[test]
fn brand_coercion_and_reentrancy() {
    cases(&[
        ("class D extends Date {} let d=new D(1); d.valueOf=()=>2; print(new Date(d).getTime()); print(+d); print(Object.prototype.toString.call(d)); print(JSON.stringify(d));",
         "1\n2\n[object Date]\n\"1970-01-01T00:00:00.001Z\"\n"),
        ("let d=new Date(NaN); print(d.setMonth({valueOf(){d.setTime(1);return 3}})); print(+d); d.setUTCSeconds({valueOf(){d.setTime(0);return -1}}); print(+d);",
         "NaN\n1\n-999\n"),
        ("for (let d of [Date.prototype,new Proxy(new Date,{}),{}]) {try {Date.prototype.valueOf.call(d)} catch(e){print(e instanceof TypeError)}} print(Date.prototype.toJSON.call({toISOString(){return 42}}));",
         "true\ntrue\ntrue\n42\n"),
        ("let seq=''; let p=n=>({valueOf(){seq+=n;return NaN}}); Date.UTC(p(1),p(2),p(3)); new Date(p(4),p(5)); print(seq);",
         "12345\n"),
    ]);
}

fn zone_case(offsets: [i32; 2], src: &str, want: &str) {
    let (_, mut e) = engine(Opts {
        stress: true,
        verify: true,
        ..Opts::default()
    });
    let mut h = TestHost {
        wall_time: 123,
        zone: Some((0, offsets)),
        ..TestHost::default()
    };
    assert_eq!(
        e.run_script(&mut h, src.as_bytes(), 1_000_000).unwrap(),
        Outcome::Normal
    );
    assert_eq!(h.out, want);
}

#[test]
fn host_clock_and_zone_transitions() {
    zone_case([19_800,19_800],
        "print(Date.now()); print(+new Date()); print(Date(Symbol())); print(new Date(0).getTimezoneOffset()); print(Date.parse('1970-01-01')); print(Date.parse('1970-01-01T00:00')); print(Date.parse(new Date(0).toString()));",
        "123\n123\nThu Jan 01 1970 05:30:00 GMT+0530\n-330\n0\n-19800000\n0\n");
    // Midnight through 00:59:59 is skipped, then in the second
    // scenario repeated. The old offset resolves both cases.
    zone_case([0,3600],
        "let d=new Date('1970-01-01T00:30:00.001');print(+d);print(d.getHours());print(new Date(NaN).setFullYear(1970));",
        "1800001\n1\n0\n");
    zone_case([3600,0],
        "let d=new Date(1970,0,1,0,30,0,1);print(+d);print(d.getHours()); print(new Date(0).setMinutes(30));",
        "-1799999\n0\n-1800000\n");
    zone_case(
        [3600, 3600],
        "print(+new Date('+275760-09-13T01:00')); print(new Date(0).getTimezoneOffset());",
        "8640000000000000\n-60\n",
    );
}
