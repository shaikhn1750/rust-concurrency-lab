//! Hand-written JSON for post objects, straight from Postgres column bytes (no `String`s, no serde).
//! Output is byte-identical to what serde_json produced for the same values: keys in SPEC.md order,
//! strings escaped the same way (`"`, `\`, control characters; non-ASCII and `/` as-is).

/// Days between 1970-01-01 and 2000-01-01 (Postgres timestamps count from 2000).
const PG_EPOCH_DAYS: i64 = 10_957;

/// `{"id":..,"body":..,"created_at":..,"author":..,"like_count":..}`
pub fn post(out: &mut Vec<u8>, id: i64, body: &[u8], created_us: i64, author: &[u8], like_count: i64) {
    out.extend_from_slice(b"{\"id\":");
    int(out, id);
    out.extend_from_slice(b",\"body\":");
    string(out, body);
    out.extend_from_slice(b",\"created_at\":\"");
    timestamp(out, created_us);
    out.extend_from_slice(b"\",\"author\":");
    string(out, author);
    out.extend_from_slice(b",\"like_count\":");
    int(out, like_count);
    out.push(b'}');
}

pub fn int(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(itoa::Buffer::new().format(v).as_bytes());
}

/// A JSON string. Input is UTF-8 from Postgres; only `"`, `\` and bytes below 0x20 need escaping.
pub fn string(out: &mut Vec<u8>, s: &[u8]) {
    out.push(b'"');
    let mut start = 0;
    for (i, &b) in s.iter().enumerate() {
        let esc: &[u8] = match b {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x08 => b"\\b",
            0x0c => b"\\f",
            0x00..=0x1f => {
                out.extend_from_slice(&s[start..i]);
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(&[b'\\', b'u', b'0', b'0', HEX[(b >> 4) as usize], HEX[(b & 15) as usize]]);
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        out.extend_from_slice(&s[start..i]);
        out.extend_from_slice(esc);
        start = i + 1;
    }
    out.extend_from_slice(&s[start..]);
    out.push(b'"');
}

/// `2025-12-31T23:59:19.409Z` from a Postgres binary `timestamptz` (microseconds since 2000-01-01 UTC),
/// truncated (not rounded) to milliseconds.
pub fn timestamp(out: &mut Vec<u8>, us: i64) {
    let secs = us.div_euclid(1_000_000);
    let ms = us.rem_euclid(1_000_000) / 1000;
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400) + PG_EPOCH_DAYS);
    let sod = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (sod / 3600, sod / 60 % 60, sod % 60);
    let digits = |out: &mut Vec<u8>, v: i64, n: usize| {
        let mut buf = [b'0'; 4];
        let mut v = v;
        for i in (0..n).rev() {
            buf[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        out.extend_from_slice(&buf[..n]);
    };
    digits(out, y, 4);
    out.push(b'-');
    digits(out, m, 2);
    out.push(b'-');
    digits(out, d, 2);
    out.push(b'T');
    digits(out, hh, 2);
    out.push(b':');
    digits(out, mm, 2);
    out.push(b':');
    digits(out, ss, 2);
    out.push(b'.');
    digits(out, ms, 3);
    out.push(b'Z');
}

/// Days since 1970-01-01 -> (year, month, day). Howard Hinnant's `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, TimeZone, Utc};

    fn ts(us: i64) -> String {
        let mut v = Vec::new();
        timestamp(&mut v, us);
        String::from_utf8(v).unwrap()
    }

    #[test]
    fn timestamps_match_chrono_truncated() {
        let pg_epoch = Utc.with_ymd_and_hms(2000, 1, 1, 0, 0, 0).unwrap();
        let mut seed = 99u64;
        let mut samples = vec![0i64, 1, 999, 1000, 999_999, -1, -1001, 86_400_000_000 - 1];
        for _ in 0..20_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            // roughly 1970..2100
            samples.push((seed % 6_300_000_000_000_000) as i64 - 946_684_800_000_000);
        }
        for us in samples {
            let dt: DateTime<Utc> = pg_epoch + chrono::Duration::microseconds(us);
            // what the sqlx path printed: chrono's %.3f, which truncates
            assert_eq!(ts(us), dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(), "us = {us}");
        }
        assert_eq!(ts(820_540_759_409_999), "2025-12-31T23:59:19.409Z");
    }

    #[test]
    fn strings_match_serde_json() {
        let cases = ["plain", "quote \" and \\ back", "tab\tnew\nline\rcr", "ctl \u{1} \u{1f} \u{8} \u{c}", "é 漢字 🚀 </script>", "\u{7f}", ""];
        for c in cases {
            let mut v = Vec::new();
            string(&mut v, c.as_bytes());
            assert_eq!(String::from_utf8(v).unwrap(), serde_json::to_string(c).unwrap(), "{c:?}");
        }
    }

    #[test]
    fn post_object_matches_serde() {
        #[derive(serde::Serialize)]
        struct P<'a> {
            id: i64,
            body: &'a str,
            created_at: &'a str,
            author: &'a str,
            like_count: i64,
        }
        let mut v = Vec::new();
        post(&mut v, 500_000, b"hi \"there\"", 820_540_759_409_999, b"swift_ember_1", 5);
        let expected = serde_json::to_string(&P {
            id: 500_000,
            body: "hi \"there\"",
            created_at: "2025-12-31T23:59:19.409Z",
            author: "swift_ember_1",
            like_count: 5,
        })
        .unwrap();
        assert_eq!(String::from_utf8(v).unwrap(), expected);
    }
}
