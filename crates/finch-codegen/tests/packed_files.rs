//! A program carries its files in a section of its own. The reader here is a small C
//! program, so these tests show what the linker and the system do with the section.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::process::Command;

use finch_codegen::{
    LinkOptions, SupportedTarget, host_target, link_objects, packed_object, packed_symbols,
    packed_table,
};
use object::{Object, ObjectSection, ObjectSymbol};

const TARGETS: [SupportedTarget; 3] = [
    SupportedTarget::MacOsArm64,
    SupportedTarget::LinuxArm64,
    SupportedTarget::LinuxX64,
];

/// Prints each file with its length and the sum of its bytes, reading only the files
/// whose names are arguments. The last line is the peak memory in KiB.
const READER: &str = r#"
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/resource.h>
extern const unsigned char finch_files_birds_pages[];
static uint64_t word(uint64_t at) {
    uint64_t value;
    memcpy(&value, finch_files_birds_pages + at, 8);
    return value;
}
int main(int argc, char **argv) {
    if (memcmp(finch_files_birds_pages, "finchpk1", 8)) return 1;
    for (uint64_t i = 0; i < word(16); i++) {
        uint64_t entry = 24 + 32 * i, length = word(entry + 24), sum = 0;
        const char *name = (const char *)finch_files_birds_pages + word(entry);
        const unsigned char *bytes = finch_files_birds_pages + word(entry + 16);
        for (int a = 1; a < argc; a++)
            if (strlen(argv[a]) == word(entry + 8) && !memcmp(argv[a], name, word(entry + 8)))
                for (uint64_t b = 0; b < length; b++) sum += bytes[b];
        printf("%.*s %llu %llu\n", (int)word(entry + 8), name,
               (unsigned long long)length, (unsigned long long)sum);
    }
    long peak = -1;
#ifdef __APPLE__
    struct rusage usage;
    getrusage(RUSAGE_SELF, &usage);
    peak = usage.ru_maxrss / 1024;
#else
    // Linux adds the peak of the process that started this one to `ru_maxrss`.
    char line[256];
    FILE *status = fopen("/proc/self/status", "r");
    while (status && fgets(line, sizeof line, status)) sscanf(line, "VmHWM: %ld", &peak);
#endif
    printf("%ld\n", peak);
    return 0;
}
"#;

fn compile_c(dir: &Path, source: &str) -> Vec<u8> {
    let (input, output) = (dir.join("main.c"), dir.join("main.o"));
    std::fs::write(&input, source).unwrap();
    let done = Command::new("cc")
        .args(["-c", "-O1", "-o"])
        .args([&output, &input])
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
    std::fs::read(output).unwrap()
}

/// Link as a Finch program is linked, which drops what nothing uses.
fn link(dir: &Path, main: &str, files: &[(&str, &[u8])]) -> std::path::PathBuf {
    let target = host_target().unwrap();
    let packed = packed_object(target, "finch_files_birds_pages", files).unwrap();
    let main = compile_c(dir, main);
    // A build asks the program which files it uses, before it packs them.
    let used = packed_symbols(&main).unwrap();
    assert!(used.is_empty() || used.iter().eq(["finch_files_birds_pages"]));
    assert!(packed_symbols(&packed).unwrap().is_empty());
    let options = LinkOptions::new(target, dir.join("birds")).with_system_libs(false);
    link_objects(&[&main, &packed], &options, dir)
        .unwrap()
        .output_path
}

#[test]
fn a_program_reads_the_files_that_it_carries() {
    let dir = tempfile::tempdir().unwrap();
    // The contents end with zeros, have no end mark and contain a byte of each kind.
    let every: Vec<u8> = (0..=255).chain([0, 0, 0]).collect();
    let files: [(&str, &[u8]); 4] = [
        ("style.css", b"body {}"),
        ("images/größe.png", &every),
        ("empty", b""),
        ("images/a", b"a"),
    ];
    let program = link(dir.path(), READER, &files);
    // Run it from an empty folder. Nothing else may be needed.
    let away = tempfile::tempdir().unwrap();
    let done = Command::new(program)
        .args(["style.css", "images/größe.png", "empty"])
        .current_dir(&away)
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
    let text = String::from_utf8(done.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let style: u32 = b"body {}".iter().map(|&b| u32::from(b)).sum();
    assert_eq!(
        lines[..4],
        [
            "empty 0 0",
            "images/a 1 0",
            "images/größe.png 259 32640",
            &format!("style.css 7 {style}"),
        ]
    );
}

#[test]
fn a_large_file_takes_no_memory_until_it_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let large = vec![7_u8; 100 << 20];
    let program = link(dir.path(), READER, &[("large", &large), ("small", b"abc")]);
    let run = |name: &str| {
        let done = Command::new(&program).arg(name).output().unwrap();
        assert!(done.status.success(), "{done:?}");
        let text = String::from_utf8(done.stdout).unwrap();
        let peak: i64 = text.lines().last().unwrap().parse().unwrap();
        (text, peak)
    };
    let (small, without) = run("small");
    assert!(
        small.starts_with("large 104857600 0\nsmall 3 294\n"),
        "{small}"
    );
    assert!(
        without < 40 << 10,
        "{without} KiB for a file that nobody read"
    );
    let (read, _) = run("large");
    assert!(read.starts_with("large 104857600 734003200\n"), "{read}");
}

#[test]
fn files_that_nothing_uses_are_not_in_the_program() {
    let dir = tempfile::tempdir().unwrap();
    let large = vec![7_u8; 4 << 20];
    let program = link(
        dir.path(),
        "int main(void) { return 0; }",
        &[("large", &large)],
    );
    assert!(std::fs::metadata(program).unwrap().len() < 1 << 20);
}

#[test]
fn every_target_gets_its_own_kind_of_object_from_any_host() {
    for target in TARGETS {
        let bytes = packed_object(target, "finch_files_birds_pages", &[("a", b"xyz")]).unwrap();
        let file = object::File::parse(bytes.as_slice()).unwrap();
        let (format, architecture) = match target {
            SupportedTarget::MacOsArm64 => {
                (object::BinaryFormat::MachO, object::Architecture::Aarch64)
            }
            SupportedTarget::LinuxArm64 => {
                (object::BinaryFormat::Elf, object::Architecture::Aarch64)
            }
            SupportedTarget::LinuxX64 => (object::BinaryFormat::Elf, object::Architecture::X86_64),
        };
        assert_eq!((file.format(), file.architecture()), (format, architecture));
        let symbol = file
            .symbols()
            .find(|s| s.name().unwrap().ends_with("finch_files_birds_pages"))
            .unwrap();
        assert!(symbol.is_global() && symbol.is_definition());
        let section = file
            .section_by_index(symbol.section_index().unwrap())
            .unwrap();
        // On macOS the segment decides that nobody can write.
        if target == SupportedTarget::MacOsArm64 {
            assert_eq!(section.segment_name().unwrap(), Some("__TEXT"));
        } else {
            assert_eq!(section.kind(), object::SectionKind::ReadOnlyData);
        }
        assert_eq!(
            section.data().unwrap(),
            packed_table(&[("a", b"xyz")]).unwrap()
        );
        assert_eq!(section.relocations().count(), 0);
    }
}

#[test]
fn the_same_files_give_the_same_bytes_in_any_order() {
    let one = packed_table(&[("b", b"2"), ("a", b"1")]).unwrap();
    assert_eq!(one, packed_table(&[("a", b"1"), ("b", b"2")]).unwrap());
    assert_ne!(one, packed_table(&[("a", b"1"), ("b", b"3")]).unwrap());
    assert!(packed_table(&[("a", b"1"), ("a", b"2")]).is_err());
    assert_eq!(packed_table(&[]).unwrap().len(), 24);
    // The table knows its own length.
    assert_eq!(one[8..16], (one.len() as u64).to_le_bytes());
}
