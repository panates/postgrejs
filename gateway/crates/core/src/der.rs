//! Just enough DER to read two things out of an X.509 certificate: the algorithm it was signed
//! with, for channel binding (see [`crate::pg_tls::end_point_hash`]), and when it expires, for the
//! metrics. A full ASN.1 parser would be a dependency for two fields.

/// The contents of the DER element with `tag` at the start of `input`, and what follows it.
pub(crate) fn der(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    match any(input)? {
        (found, contents, rest) if found == tag => Some((contents, rest)),
        _ => None,
    }
}

/// The tag and contents of the DER element at the start of `input`, and what follows it.
fn any(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = match first {
        0..=0x7f => (usize::from(first), rest),
        0x81..=0x84 => {
            let n = usize::from(first & 0x7f);
            let bytes = rest.get(..n)?;
            let len = bytes.iter().fold(0usize, |len, b| (len << 8) | usize::from(*b));
            (len, &rest[n..])
        }
        _ => return None,
    };
    (rest.len() >= len).then(|| {
        let (contents, rest) = rest.split_at(len);
        (tag, contents, rest)
    })
}

/// When the DER certificate `cert` stops being valid, in Unix seconds: its `notAfter`. `None`
/// when it is not a certificate this can read.
pub fn not_after(cert: &[u8]) -> Option<u64> {
    let (certificate, _) = der(cert, 0x30)?;
    let (tbs, _) = der(certificate, 0x30)?;
    // The version is an explicit [0], and left out for version 1.
    let tbs = match der(tbs, 0xa0) {
        Some((_, rest)) => rest,
        None => tbs,
    };
    let (_serial, rest) = der(tbs, 0x02)?;
    let (_signature, rest) = der(rest, 0x30)?;
    let (_issuer, rest) = der(rest, 0x30)?;
    let (validity, _) = der(rest, 0x30)?;
    let (_, _not_before, rest) = any(validity)?;
    let (tag, not_after, _) = any(rest)?;
    time(tag, not_after)
}

/// A `UTCTime` (tag 0x17, `YYMMDDHHMMSSZ`) or `GeneralizedTime` (tag 0x18, `YYYYMMDDHHMMSSZ`) in
/// Unix seconds. RFC 5280 has certificates write both in UTC, with seconds and without fractions.
fn time(tag: u8, text: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(text).ok()?.strip_suffix('Z')?;
    let (year, rest) = match (tag, text.len()) {
        (0x17, 12) => {
            let yy: u64 = text[..2].parse().ok()?;
            // RFC 5280: 50 to 99 are 1950 to 1999, 00 to 49 are 2000 to 2049.
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, &text[2..])
        }
        (0x18, 14) => (text[..4].parse().ok()?, &text[4..]),
        _ => return None,
    };
    if !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let field = |at: usize| rest[at..at + 2].parse::<u64>().ok();
    let (month, day) = (field(0)?, field(2)?);
    let (hour, minute, second) = (field(4)?, field(6)?, field(8)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Days from 1970-01-01 to a date in the proleptic Gregorian calendar, after Howard Hinnant's
/// `days_from_civil`. `None` before 1970.
fn days_from_civil(year: u64, month: u64, day: u64) -> Option<u64> {
    let y = if month <= 2 { year.checked_sub(1)? } else { year };
    let era = y / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe).checked_sub(719_468)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_both_kinds_of_time() {
        assert_eq!(time(0x17, b"700101000000Z"), Some(0));
        assert_eq!(time(0x17, b"491231235959Z"), Some(2_524_607_999));
        assert_eq!(time(0x18, b"20500101000000Z"), Some(2_524_608_000));
        assert_eq!(time(0x18, b"20240229120000Z"), Some(1_709_208_000));
        assert_eq!(time(0x17, b"240229120000"), None, "no Z");
        assert_eq!(time(0x17, b"241329120000Z"), None, "month 13");
        assert_eq!(time(0x18, b"2024022912000Z"), None, "a digit short");
        assert_eq!(time(0x17, b"2402291200+0Z"), None);
        assert_eq!(time(0x02, b"700101000000Z"), None, "not a time");
    }

    #[test]
    fn reads_when_a_certificate_expires() {
        let mut params = rcgen::CertificateParams::new(vec!["example.test".to_string()]).unwrap();
        params.not_after = rcgen::date_time_ymd(2031, 7, 15);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        assert_eq!(not_after(cert.der()), Some(1_941_840_000));
        // After 2049 a certificate writes GeneralizedTime.
        params.not_after = rcgen::date_time_ymd(2051, 1, 1);
        let cert = params.self_signed(&key).unwrap();
        assert_eq!(not_after(cert.der()), Some(2_556_144_000));
        assert_eq!(not_after(b"\x30\x03\x02\x01\x01"), None);
        assert_eq!(not_after(&cert.der()[..40]), None);
    }
}
