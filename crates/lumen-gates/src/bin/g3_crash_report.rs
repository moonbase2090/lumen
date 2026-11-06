//! Gate G3: crash reports for the terminal and key holders contain no key.
//!
//! Send one 32-byte canary as 64 hexadecimal characters on standard input,
//! then pass each report as `LABEL=PATH`. Keeping the canary out of argv means
//! a report cannot acquire it merely by recording the gate command line.

use std::io::Read as _;
use std::process::ExitCode;

const KEY_BYTES: usize = 32;

fn report(value: &str) -> Result<(&str, &str), &'static str> {
    let (label, path) = value.split_once('=').ok_or("expected LABEL=PATH")?;
    if label.is_empty()
        || !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err("label must contain only ASCII letters, digits, and hyphens");
    }
    if path.is_empty() {
        return Err("report path is empty");
    }
    Ok((label, path))
}

fn decode_hex(value: &str) -> Result<[u8; KEY_BYTES], &'static str> {
    let value = value.trim();
    if value.len() != KEY_BYTES * 2 {
        return Err("canary must be exactly 64 hexadecimal characters");
    }
    let mut out = [0_u8; KEY_BYTES];
    for (index, pair) in value.as_bytes().chunks(2).enumerate() {
        let high = hex_nibble(pair[0]).ok_or("canary is not hexadecimal")?;
        let low = hex_nibble(pair[1]).ok_or("canary is not hexadecimal")?;
        out[index] = (high << 4) | low;
    }
    Ok(out)
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn hex(bytes: &[u8], upper: bool) -> String {
    let table = if upper {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(char::from(table[usize::from(byte >> 4)]));
        encoded.push(char::from(table[usize::from(byte & 0x0f)]));
    }
    encoded
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let word = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        encoded.push(char::from(TABLE[((word >> 18) & 0x3f) as usize]));
        encoded.push(char::from(TABLE[((word >> 12) & 0x3f) as usize]));
        encoded.push(if chunk.len() > 1 {
            char::from(TABLE[((word >> 6) & 0x3f) as usize])
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            char::from(TABLE[(word & 0x3f) as usize])
        } else {
            '='
        });
    }
    encoded
}

fn representations(canary: &[u8; KEY_BYTES]) -> Vec<Vec<u8>> {
    let lower = hex(canary, false);
    let upper = hex(canary, true);
    let spaced = canary
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    let prefixed = canary
        .iter()
        .map(|byte| format!("0x{byte:02x}"))
        .collect::<Vec<_>>()
        .join(", ");
    vec![
        canary.to_vec(),
        lower.into_bytes(),
        upper.into_bytes(),
        spaced.into_bytes(),
        prefixed.into_bytes(),
        base64(canary).into_bytes(),
    ]
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn exposes_canary(report: &[u8], canary: &[u8; KEY_BYTES]) -> bool {
    representations(canary)
        .iter()
        .any(|needle| contains(report, needle))
}

fn main() -> ExitCode {
    let values: Vec<String> = std::env::args().skip(1).collect();
    if values.is_empty() {
        eprintln!("usage: printf CANARY_HEX | g3_crash_report LABEL=PATH [LABEL=PATH ...]");
        return ExitCode::from(2);
    }
    let mut input = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut input) {
        eprintln!("G3 FAIL cannot read canary: {error}");
        return ExitCode::FAILURE;
    }
    let canary = match decode_hex(&input) {
        Ok(canary) => canary,
        Err(error) => {
            eprintln!("G3 FAIL {error}");
            return ExitCode::from(2);
        }
    };
    let mut failed = false;
    for value in &values {
        let (label, path) = match report(value) {
            Ok(report) => report,
            Err(error) => {
                eprintln!("G3 FAIL {value}: {error}");
                failed = true;
                continue;
            }
        };
        match std::fs::read(path) {
            Ok(bytes) if exposes_canary(&bytes, &canary) => {
                println!("G3 FAIL {label}: crash report contains the key canary");
                failed = true;
            }
            Ok(_) => println!("G3 target={label} crash-report=clean"),
            Err(error) => {
                println!("G3 FAIL {label}: cannot read crash report: {error}");
                failed = true;
            }
        }
    }
    if failed {
        println!("G3 FAIL");
        ExitCode::FAILURE
    } else {
        println!("G3 PASS");
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::{KEY_BYTES, base64, decode_hex, exposes_canary, hex, report};

    fn canary() -> [u8; KEY_BYTES] {
        std::array::from_fn(|index| u8::try_from(index).unwrap_or_default())
    }

    #[test]
    fn parses_a_labeled_report() {
        assert_eq!(
            report("terminal=/tmp/a.ips"),
            Ok(("terminal", "/tmp/a.ips"))
        );
        assert!(report("missing-label").is_err());
        assert!(report("=/tmp/a.ips").is_err());
        assert!(report("terminal=").is_err());
    }

    #[test]
    fn decodes_exactly_one_key() {
        assert_eq!(decode_hex(&hex(&canary(), false)), Ok(canary()));
        assert!(decode_hex("00").is_err());
        assert!(decode_hex(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn base64_encoding_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
    }

    #[test]
    fn finds_common_crash_report_representations() {
        let canary = canary();
        let lower = hex(&canary, false);
        let upper = hex(&canary, true);
        let spaced = canary
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(" ");
        let prefixed = canary
            .iter()
            .map(|byte| format!("0x{byte:02x}"))
            .collect::<Vec<_>>()
            .join(", ");
        for exposed in [lower, upper, spaced, prefixed, base64(&canary)] {
            assert!(exposes_canary(exposed.as_bytes(), &canary), "{exposed}");
        }
        assert!(exposes_canary(&canary, &canary));
        assert!(!exposes_canary(b"ordinary crash metadata", &canary));
    }
}
