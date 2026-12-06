use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    println!("cargo:rerun-if-env-changed=RUSTBOX_BUILD_TIME");
    println!("cargo:rerun-if-env-changed=RUSTBOX_GIT_SHA");
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=src");

    let build_time = std::env::var("RUSTBOX_BUILD_TIME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(current_utc_timestamp);

    let git_sha = std::env::var("RUSTBOX_GIT_SHA")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.len() > 12 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                s[..7].to_string()
            } else {
                s
            }
        })
        .or_else(detect_git_sha)
        .unwrap_or_else(|| "unknown".to_string());

    let target = format_target();

    println!("cargo:rustc-env=RUSTBOX_BUILD_TIME={build_time}");
    println!("cargo:rustc-env=RUSTBOX_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=RUSTBOX_TARGET={target}");
}

fn format_target() -> String {
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    match (os.is_empty(), arch.is_empty(), env.is_empty()) {
        (false, false, false) => format!("{os}-{arch}-{env}"),
        (false, false, true) => format!("{os}-{arch}"),
        _ => std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string()),
    }
}

fn detect_git_sha() -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        return None;
    }
    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .is_some_and(|s| s.status.success() && !s.stdout.is_empty());
    if dirty {
        Some(format!("{sha}-dirty"))
    } else {
        Some(sha)
    }
}

/// Format current UTC wall-clock time as `YYYY-MM-DD HH:MM:SS UTC` using pure std math.
fn current_utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02} UTC")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 -> YYYY-MM-DD).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}
