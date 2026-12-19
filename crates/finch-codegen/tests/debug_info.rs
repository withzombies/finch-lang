//! Verify target object layouts without needing a cross-linker.

use finch_abi::SupportedTarget;
use finch_codegen::{CodegenOptions, EntryMode, OptLevel, compile_module, host_target};
use finch_diagnostics::{SourceMap, Span};
use finch_mir::{MirBuilder, MirModule, MirType};
use object::{Object, ObjectSection};

fn check_object(target: SupportedTarget) -> Result<(), Box<dyn std::error::Error>> {
    let mut sources = SourceMap::new();
    let mut mir = MirModule::new("bird");
    for name in ["first", "second"] {
        let source = format!("func {name}() {{\n    return\n}}\n");
        let file = sources.add_file(format!("project with spaces/{name}.finch"), &source);
        let span = Span::from_offsets(file, 0, source.len() as u32);
        let mut builder =
            MirBuilder::new_function(mir.next_func_id(), name, vec![], MirType::Void, span);
        builder.ret(Span::from_offsets(file, 20, 26));
        mir.add_function(builder.finish());
    }

    for opt in [OptLevel::None, OptLevel::Speed] {
        let options = CodegenOptions::for_target(target)
            .with_entry_mode(EntryMode::Library)
            .with_source_map(sources.clone())
            .with_opt_level(opt);
        let compiled = compile_module(&mir, &options)?;
        let object = object::File::parse(compiled.object_bytes.as_slice())?;
        let debug = opt == OptLevel::None;
        for name in [
            ".debug_info",
            ".debug_line",
            ".debug_abbrev",
            ".debug_ranges",
        ] {
            let section = object.section_by_name(name);
            assert_eq!(section.is_some(), debug, "{target:?} {name}");
            if let Some(section) = section {
                assert!(!section.data()?.is_empty());
                if name != ".debug_abbrev" {
                    assert!(section.relocations().count() >= 2, "{target:?} {name}");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn native_line_information_only_in_debug_objects() -> Result<(), Box<dyn std::error::Error>> {
    check_object(host_target()?)
}

#[cfg(feature = "cross-compile")]
#[test]
fn emits_dwarf_for_both_linux_targets_and_apple_arm64() -> Result<(), Box<dyn std::error::Error>> {
    for target in [
        SupportedTarget::MacOsArm64,
        SupportedTarget::LinuxArm64,
        SupportedTarget::LinuxX86_64,
    ] {
        check_object(target)?;
    }
    Ok(())
}
