//! Gate G2: release targets must deny same-user Mach task-port access.
//!
//! Run this as the same ordinary user as the already-running terminal and key
//! holders. Pass each target as `LABEL=PID`. The gate checks the target uid
//! before attempting `task_for_pid`, so an unrelated permission denial cannot
//! produce a pass.

use std::process::ExitCode;

#[cfg(any(target_os = "macos", test))]
fn release_signature(detail: &str, entitlements: &str) -> Result<(), &'static str> {
    let flags = detail
        .lines()
        .find(|line| line.starts_with("CodeDirectory "))
        .ok_or("codesign did not report CodeDirectory flags")?;
    let flag_names = flags
        .split_once('(')
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(names, _)| names)
        .ok_or("codesign flags are malformed")?;
    if !flag_names.split(',').any(|flag| flag.trim() == "runtime") {
        return Err("hardened runtime flag is absent");
    }
    if detail.lines().any(|line| line == "Signature=adhoc") {
        return Err("signature is ad hoc");
    }
    if !detail.lines().any(|line| line.starts_with("Authority=")) {
        return Err("signing authority is absent");
    }
    if !detail
        .lines()
        .any(|line| line.starts_with("TeamIdentifier=") && line != "TeamIdentifier=not set")
    {
        return Err("team identifier is absent");
    }
    let compact: String = entitlements
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    if compact.contains("<key>com.apple.security.get-task-allow</key><true/>") {
        return Err("get-task-allow is enabled");
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn target(value: &str) -> Result<(&str, i32), &'static str> {
    let (label, pid) = value.split_once('=').ok_or("expected LABEL=PID")?;
    if label.is_empty()
        || !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err("label must contain only ASCII letters, digits, and hyphens");
    }
    let pid = pid.parse::<i32>().map_err(|_| "pid is not an integer")?;
    if pid <= 0 {
        return Err("pid must be positive");
    }
    Ok((label, pid))
}

#[cfg(target_os = "macos")]
fn main() -> ExitCode {
    use lumen_gates::ffi_macos::{self, TaskPort};
    use std::process::Command;

    let values: Vec<String> = std::env::args().skip(1).collect();
    if values.is_empty() {
        eprintln!("usage: g2_task_port LABEL=PID [LABEL=PID ...]");
        return ExitCode::from(2);
    }
    let own_uid = ffi_macos::real_uid();
    let mut failed = false;
    for value in &values {
        let (label, pid) = match target(value) {
            Ok(target) => target,
            Err(error) => {
                eprintln!("G2 FAIL {value}: {error}");
                failed = true;
                continue;
            }
        };
        match ffi_macos::process_real_uid(pid) {
            Ok(uid) if uid != own_uid => {
                println!("G2 FAIL {label}: target is not owned by the gate user");
                failed = true;
            }
            Err(error) => {
                println!("G2 FAIL {label}: target is not inspectable: {error}");
                failed = true;
            }
            Ok(_) => {
                let executable = match ffi_macos::process_path(pid) {
                    Ok(path) => path,
                    Err(error) => {
                        println!("G2 FAIL {label}: cannot identify target executable: {error}");
                        failed = true;
                        continue;
                    }
                };
                let verified = Command::new("/usr/bin/codesign")
                    .args(["--verify", "--strict", "--verbose=2"])
                    .arg(&executable)
                    .output();
                let detail = Command::new("/usr/bin/codesign")
                    .args(["-d", "--verbose=4"])
                    .arg(&executable)
                    .output();
                let entitlements = Command::new("/usr/bin/codesign")
                    .args(["-d", "--entitlements", "-"])
                    .arg(&executable)
                    .output();
                let signature = match (verified, detail, entitlements) {
                    (Ok(verified), Ok(detail), Ok(entitlements))
                        if verified.status.success()
                            && detail.status.success()
                            && entitlements.status.success() =>
                    {
                        let detail = String::from_utf8_lossy(&detail.stderr);
                        let entitlements = format!(
                            "{}{}",
                            String::from_utf8_lossy(&entitlements.stdout),
                            String::from_utf8_lossy(&entitlements.stderr)
                        );
                        release_signature(&detail, &entitlements)
                    }
                    _ => Err("codesign could not verify the running executable"),
                };
                if let Err(error) = signature {
                    println!("G2 FAIL {label}: {error}");
                    failed = true;
                    continue;
                }
                match ffi_macos::task_port(pid) {
                    TaskPort::Denied(code) => println!(
                        "G2 target={label} release-signature=yes hardened-runtime=yes get-task-allow=no same-user=yes task-port=denied kern_return={code}"
                    ),
                    TaskPort::Acquired => {
                        println!("G2 FAIL {label}: task-port access succeeded");
                        failed = true;
                    }
                }
            }
        }
    }
    if failed {
        println!("G2 FAIL");
        ExitCode::FAILURE
    } else {
        println!("G2 PASS");
        ExitCode::SUCCESS
    }
}

#[cfg(not(target_os = "macos"))]
fn main() -> ExitCode {
    println!("G2 SKIP unsupported platform");
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::{release_signature, target};

    #[test]
    fn parses_a_labeled_pid() {
        assert_eq!(target("terminal=42"), Ok(("terminal", 42)));
        assert_eq!(target("holder-7=9"), Ok(("holder-7", 9)));
    }

    #[test]
    fn refuses_ambiguous_or_invalid_targets() {
        for value in ["42", "=42", "terminal=0", "terminal=-1", "term/path=4"] {
            assert!(target(value).is_err(), "{value}");
        }
    }

    #[test]
    fn accepts_a_release_signature_without_debug_entitlement() {
        let detail = "CodeDirectory v=20500 flags=0x10000(runtime) hashes=3\n\
                      Authority=Developer ID Application: Example\n\
                      TeamIdentifier=ABCDE12345\n";
        assert_eq!(
            release_signature(detail, "<plist><dict></dict></plist>"),
            Ok(())
        );
    }

    #[test]
    fn refuses_non_release_or_debuggable_signatures() {
        let base = "CodeDirectory v=20500 flags=0x10000(runtime) hashes=3\n\
                    Authority=Developer ID Application: Example\n\
                    TeamIdentifier=ABCDE12345\n";
        assert!(release_signature(&base.replace("runtime", "none"), "").is_err());
        assert!(release_signature(&format!("{base}Signature=adhoc\n"), "").is_err());
        assert!(release_signature(&base.replace("Authority=", "Signer="), "").is_err());
        assert!(release_signature(&base.replace("ABCDE12345", "not set"), "").is_err());
        assert!(
            release_signature(
                base,
                "<key>com.apple.security.get-task-allow</key>\n<true/>"
            )
            .is_err()
        );
    }
}
