//! Supported compilation targets and host/triple validation.
//!
//! Finch supports exactly three platforms in bring-up order (historical design archive: `book/plan.md`):
//! 1. macOS arm64 (`aarch64-apple-darwin`, Mach-O, `kqueue`)
//! 2. Linux arm64 (`aarch64-unknown-linux-gnu`, ELF, `epoll`)
//! 3. Linux x64 (`x86_64-unknown-linux-gnu`, ELF, `epoll`)
//!
//! Unsupported OS/architecture pairs are rejected upfront before ISA selection
//! or Rust wrapper loading.

use core::fmt;

/// Native object file format for a supported Finch target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectFormat {
    /// Apple Mach-O object format (macOS).
    MachO,
    /// Executable and Linkable Format (Linux).
    Elf,
}

/// OS non-blocking I/O readiness poller for a supported Finch target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PollerKind {
    /// BSD/macOS `kqueue`.
    Kqueue,
    /// Linux `epoll`.
    Epoll,
}

/// The three platforms supported by Finch, in bring-up order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SupportedTarget {
    /// macOS on Apple Silicon (`aarch64-apple-darwin`).
    MacOsArm64,
    /// Linux on arm64 (`aarch64-unknown-linux-gnu`).
    LinuxArm64,
    /// Linux on x64 (`x86_64-unknown-linux-gnu`).
    LinuxX64,
}

/// Error produced when validating a host platform, Finch target or toolchain triple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetError {
    /// The supplied target is malformed or names an unsupported OS/arch pair.
    UnsupportedTarget {
        /// The raw triple or OS/arch pair that was rejected.
        triple: String,
        /// Human-readable reason explaining why it is unsupported.
        reason: &'static str,
    },
    /// The current host OS/architecture is not one of Finch's three supported platforms.
    UnsupportedHost {
        /// `std::env::consts::OS`
        os: &'static str,
        /// `std::env::consts::ARCH`
        arch: &'static str,
    },
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedTarget { triple, reason } => write!(
                f,
                "unsupported Finch target `{triple}`: {reason} (supported: macos-arm64, linux-arm64, linux-x64)"
            ),
            Self::UnsupportedHost { os, arch } => write!(
                f,
                "unsupported Finch host platform `{arch}` on `{os}` (supported: macOS arm64, Linux arm64, Linux x64)"
            ),
        }
    }
}

impl std::error::Error for TargetError {}

impl SupportedTarget {
    /// All supported targets in canonical bring-up order.
    pub const ALL: [Self; 3] = [Self::MacOsArm64, Self::LinuxArm64, Self::LinuxX64];

    /// Detects and validates the current host platform.
    pub const fn host() -> Result<Self, TargetError> {
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Ok(Self::MacOsArm64)
        } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
            Ok(Self::LinuxArm64)
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Ok(Self::LinuxX64)
        } else {
            Err(TargetError::UnsupportedHost {
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
            })
        }
    }

    /// Accepts a Finch platform name such as `linux-x64` or a toolchain
    /// triple such as `x86_64-unknown-linux-gnu`.
    pub fn parse_triple(triple: &str) -> Result<Self, TargetError> {
        let input = triple.trim();
        let reject = |reason| TargetError::UnsupportedTarget {
            triple: input.to_owned(),
            reason,
        };
        if input.is_empty() {
            return Err(reject("empty target name"));
        }
        let mut parts = input.split('-');
        let (Some(first), Some(second), third) = (parts.next(), parts.next(), parts.next()) else {
            return Err(reject("expected a Finch platform name or a target triple"));
        };
        // Finch names put the OS first. Toolchain triples put the CPU first
        // and can include a Darwin version or a trailing environment.
        match third {
            None => Self::platform(first, second),
            Some(os) if os.to_ascii_lowercase().starts_with("darwin") => {
                Self::platform("darwin", first)
            }
            Some(os) => Self::platform(os, first),
        }
        .map_err(reject)
    }

    /// Accepts Finch `#if` names (`macOS`/`Linux`, `arm64`/`x64`) and
    /// Rust `std::env::consts` names.
    pub fn from_os_arch(os: &str, arch: &str) -> Result<Self, TargetError> {
        Self::platform(os, arch).map_err(|reason| TargetError::UnsupportedTarget {
            triple: format!("{os}-{arch}"),
            reason,
        })
    }

    fn platform(os: &str, arch: &str) -> Result<Self, &'static str> {
        let os = os.trim().to_ascii_lowercase();
        let arch = arch.trim().to_ascii_lowercase();
        Self::normalized_platform(&os, &arch)
    }

    /// Both names have already been trimmed and converted to ASCII lowercase.
    pub(crate) fn normalized_platform(os: &str, arch: &str) -> Result<Self, &'static str> {
        match (os, arch) {
            ("macos" | "darwin", "arm64" | "aarch64") => Ok(Self::MacOsArm64),
            ("linux", "arm64" | "aarch64") => Ok(Self::LinuxArm64),
            ("linux", "x64" | "x86_64" | "x86-64" | "amd64") => Ok(Self::LinuxX64),
            ("macos" | "darwin", _) => Err("macOS is only supported on arm64"),
            ("linux", _) => Err("Linux is only supported on arm64 and x64"),
            _ => Err("only macOS and Linux operating systems are supported"),
        }
    }

    /// Platform name shown by Finch commands and accepted by `--target`.
    pub const fn finch_name(self) -> &'static str {
        match self {
            Self::MacOsArm64 => "macos-arm64",
            Self::LinuxArm64 => "linux-arm64",
            Self::LinuxX64 => "linux-x64",
        }
    }

    /// Canonical LLVM/Cranelift triple string for this target.
    pub const fn canonical_triple(self) -> &'static str {
        match self {
            Self::MacOsArm64 => "aarch64-apple-darwin",
            Self::LinuxArm64 => "aarch64-unknown-linux-gnu",
            Self::LinuxX64 => "x86_64-unknown-linux-gnu",
        }
    }

    /// Finch conditional-compilation `os(...)` predicate name.
    pub const fn finch_os(self) -> &'static str {
        match self {
            Self::MacOsArm64 => "macOS",
            Self::LinuxArm64 | Self::LinuxX64 => "Linux",
        }
    }

    /// Finch conditional-compilation `arch(...)` predicate name.
    pub const fn finch_arch(self) -> &'static str {
        match self {
            Self::MacOsArm64 | Self::LinuxArm64 => "arm64",
            Self::LinuxX64 => "x64",
        }
    }

    /// Native object file format for this target.
    pub const fn object_format(self) -> ObjectFormat {
        match self {
            Self::MacOsArm64 => ObjectFormat::MachO,
            Self::LinuxArm64 | Self::LinuxX64 => ObjectFormat::Elf,
        }
    }

    /// Non-blocking I/O poller backend for this target.
    pub const fn poller_kind(self) -> PollerKind {
        match self {
            Self::MacOsArm64 => PollerKind::Kqueue,
            Self::LinuxArm64 | Self::LinuxX64 => PollerKind::Epoll,
        }
    }

    /// Pointer width in bytes (all three supported targets are 64-bit).
    pub const fn pointer_width_bytes(self) -> usize {
        8
    }

    /// Expected default OS memory page size in bytes for guard-page sizing.
    pub const fn default_page_size(self) -> usize {
        match self {
            Self::MacOsArm64 => 16 * 1024,
            Self::LinuxArm64 | Self::LinuxX64 => 4 * 1024,
        }
    }

    /// Assembly/linker symbol prefix (`"_"` on Mach-O, `""` on ELF).
    pub const fn c_symbol_prefix(self) -> &'static str {
        match self {
            Self::MacOsArm64 => "_",
            Self::LinuxArm64 | Self::LinuxX64 => "",
        }
    }
}

impl fmt::Display for SupportedTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.finch_name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finch_names_and_toolchain_triples_select_the_same_target() {
        for target in SupportedTarget::ALL {
            let name = format!(
                "{}-{}",
                target.finch_os().to_ascii_lowercase(),
                target.finch_arch()
            );
            assert_eq!(target.to_string(), name);
            assert_eq!(SupportedTarget::parse_triple(&name), Ok(target));
            assert_eq!(
                SupportedTarget::parse_triple(target.canonical_triple()),
                Ok(target)
            );
            assert_eq!(
                SupportedTarget::from_os_arch(target.finch_os(), target.finch_arch()),
                Ok(target)
            );
        }
        for name in [
            "linux-x86_64",
            " \tLiNuX-X64\n",
            "   X86_64-unknown-LINUX-gnu ",
            "x64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
        ] {
            assert_eq!(
                SupportedTarget::parse_triple(name),
                Ok(SupportedTarget::LinuxX64)
            );
        }
        let err = SupportedTarget::parse_triple("macos-x64").expect_err("unsupported CPU");
        assert!(err.to_string().contains("macOS is only supported on arm64"));
    }

    #[test]
    fn parse_valid_triples() {
        assert_eq!(
            SupportedTarget::parse_triple("aarch64-apple-darwin"),
            Ok(SupportedTarget::MacOsArm64)
        );
        assert_eq!(
            SupportedTarget::parse_triple("arm64-apple-darwin24.0"),
            Ok(SupportedTarget::MacOsArm64)
        );
        assert_eq!(
            SupportedTarget::parse_triple("aarch64-unknown-linux-gnu"),
            Ok(SupportedTarget::LinuxArm64)
        );
        assert_eq!(
            SupportedTarget::parse_triple("aarch64-unknown-linux-musl"),
            Ok(SupportedTarget::LinuxArm64)
        );
        assert_eq!(
            SupportedTarget::parse_triple("x86_64-unknown-linux-gnu"),
            Ok(SupportedTarget::LinuxX64)
        );
        assert_eq!(
            SupportedTarget::parse_triple("x86_64-unknown-linux-musl"),
            Ok(SupportedTarget::LinuxX64)
        );
    }

    #[test]
    fn reject_unsupported_triples() {
        let unsupported = [
            "",
            "aarch64",
            "x86_64-apple-darwin",
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
            "wasm32-unknown-unknown",
            "riscv64gc-unknown-linux-gnu",
            "i686-unknown-linux-gnu",
            "aarch64-unknown-freebsd",
        ];
        for triple in unsupported {
            let err = SupportedTarget::parse_triple(triple)
                .expect_err(&format!("expected `{triple}` to be rejected"));
            assert!(!err.to_string().is_empty());
        }
    }

    #[test]
    fn from_os_arch_accepts_finch_and_rust_spellings() {
        assert_eq!(
            SupportedTarget::from_os_arch("macOS", "arm64"),
            Ok(SupportedTarget::MacOsArm64)
        );
        assert_eq!(
            SupportedTarget::from_os_arch("macos", "aarch64"),
            Ok(SupportedTarget::MacOsArm64)
        );
        assert_eq!(
            SupportedTarget::from_os_arch("Linux", "arm64"),
            Ok(SupportedTarget::LinuxArm64)
        );
        assert_eq!(
            SupportedTarget::from_os_arch("Linux", "x86_64"),
            Ok(SupportedTarget::LinuxX64)
        );
        assert_eq!(
            SupportedTarget::from_os_arch("linux", "x86-64"),
            Ok(SupportedTarget::LinuxX64)
        );
        assert!(SupportedTarget::from_os_arch("macOS", "x86_64").is_err());
        assert!(SupportedTarget::from_os_arch("windows", "x86_64").is_err());
    }

    #[test]
    fn target_metadata_matches_plan() {
        assert_eq!(
            SupportedTarget::ALL,
            [
                SupportedTarget::MacOsArm64,
                SupportedTarget::LinuxArm64,
                SupportedTarget::LinuxX64,
            ]
        );

        assert_eq!(
            SupportedTarget::MacOsArm64.object_format(),
            ObjectFormat::MachO
        );
        assert_eq!(
            SupportedTarget::MacOsArm64.poller_kind(),
            PollerKind::Kqueue
        );
        assert_eq!(SupportedTarget::MacOsArm64.c_symbol_prefix(), "_");
        assert_eq!(SupportedTarget::MacOsArm64.default_page_size(), 16 * 1024);
        assert_eq!(SupportedTarget::MacOsArm64.finch_os(), "macOS");
        assert_eq!(SupportedTarget::MacOsArm64.finch_arch(), "arm64");

        assert_eq!(
            SupportedTarget::LinuxArm64.object_format(),
            ObjectFormat::Elf
        );
        assert_eq!(SupportedTarget::LinuxArm64.poller_kind(), PollerKind::Epoll);
        assert_eq!(SupportedTarget::LinuxArm64.c_symbol_prefix(), "");
        assert_eq!(SupportedTarget::LinuxArm64.default_page_size(), 4 * 1024);

        assert_eq!(SupportedTarget::LinuxX64.object_format(), ObjectFormat::Elf);
        assert_eq!(SupportedTarget::LinuxX64.poller_kind(), PollerKind::Epoll);
        assert_eq!(SupportedTarget::LinuxX64.finch_arch(), "x64");
    }

    #[test]
    fn host_detection_succeeds_on_supported_dev_machine() {
        #[cfg(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64"),
        ))]
        {
            let host = SupportedTarget::host().expect("supported host should succeed");
            assert_eq!(
                SupportedTarget::parse_triple(host.canonical_triple()),
                Ok(host)
            );
        }
    }
}
