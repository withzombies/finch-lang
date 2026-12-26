//! A machine whose time zone is set wrongly must say so. A program that shows
//! UTC in its place is wrong by hours, and nobody notices.

#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]
mod common;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::process::Command;

#[test]
fn a_wrong_time_zone_of_the_machine_is_an_error() {
    let source = r#"
import datetime
func main() {
    match datetime.TimeZone.system() {
        case let .ok(zone) => print(zone.name())
        case let .err(error) => print(f"{error!r}")
    }
}
"#;
    let (_directory, binary) = common::build_finch_profile("machine_zone", source, true);
    let unknown = |name: &str| format!("DateTimeError.unknownTimeZone(\"{name}\")\n");
    for (setting, expected) in [
        (&b"Asia/Tokyo"[..], "Asia/Tokyo\n".to_owned()),
        (b":Europe/London", "Europe/London\n".to_owned()),
        (b"/usr/share/zoneinfo/Asia/Tokyo", "Asia/Tokyo\n".to_owned()),
        (b"UTC", "UTC\n".to_owned()),
        (b"", "UTC\n".to_owned()),
        (b"America/New_Yrok", unknown("America/New_Yrok")),
        (b"JST-9", unknown("JST-9")),
        (b"../etc/passwd", unknown("TZ=../etc/passwd")),
        (b"Asia/\xff", unknown("TZ is not text")),
    ] {
        let mut command = Command::new(&binary);
        command.env("TZ", OsStr::from_bytes(setting));
        let out = common::run_bounded(&mut command, common::PROGRAM_LIMIT);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "{setting:?} {out:?}"
        );
        assert!(out.status.success(), "{out:?}");
    }
}
