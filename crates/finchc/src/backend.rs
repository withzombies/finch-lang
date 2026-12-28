//! Shared boundary between checking a Finch package and emitting an object.
//! The CLI, package builder and doctests select a product and build profile.
//! All use the same lowering flags, entry-point convention and verified MIR.

mod constants;

use std::collections::BTreeSet;

use finch_abi::SupportedTarget;
use finch_codegen::{
    CodegenError, CodegenOptions, CompiledObject, EntryMode, OptLevel, compile_verified,
};
use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, SourceMap, Span, codes};
use finch_mir::{Borrow, LowerOptions, VerifiedModule, lower_marked_package};
use finch_sema::{ImportGraph, SemaOutput};
use finch_syntax::places::Marks;

use crate::testing::fuzz::Constants;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Product {
    Library,
    Binary,
    Tests,
}

#[derive(Debug)]
pub struct LoweringError {
    pub source_map: SourceMap,
    pub diagnostics: DiagnosticBag,
}

/// Own only what remains live after checking. The HIR, lookup tables and
/// semantic summaries can be freed before Cranelift starts allocating.
pub struct LoweredProgram {
    pub(crate) mir: VerifiedModule,
    pub(crate) options: CodegenOptions,
    source_map: SourceMap,
    build_seed: u64,
}

/// Check only when building an executable. A library may contain helpers
/// named `main` and tests have their own generated entry point.
pub(crate) fn require_entry(mut sema: SemaOutput) -> Result<SemaOutput, LoweringError> {
    if sema.package.entry_point().is_some() {
        return Ok(sema);
    }
    let root = sema.package.modules.get(&sema.package.root_module);
    let site = root.and_then(|module| {
        module
            .functions
            .iter()
            .find(|f| f.name == "main")
            .map(|f| f.span)
            .or_else(|| {
                module
                    .files
                    .first()
                    .map(|&file| Span::from_offsets(file, 0, 0))
            })
    });
    let mut diagnostic = Diagnostic::error("an executable needs `func main()` in its root module")
        .with_code(codes::E0379)
        .with_help("define a non-generic `func main()` without parameters and use `process.args()` for command-line arguments");
    if let Some(span) = site {
        diagnostic = diagnostic.with_primary_label(span, "no matching entry point here");
    }
    sema.diagnostics.emit(diagnostic);
    Err(LoweringError {
        source_map: sema.source_map,
        diagnostics: sema.diagnostics,
    })
}

impl Product {
    /// Only a test build reads `@Test` imports and `*_tests.finch` files.
    pub fn graph(self) -> ImportGraph {
        match self {
            Self::Tests => ImportGraph::Tests,
            Self::Library | Self::Binary => ImportGraph::Production,
        }
    }

    /// The lowering of a native build. The interpreter starts from the same
    /// options and changes what a comparison needs.
    pub fn lower_options(self, release: bool) -> LowerOptions {
        LowerOptions {
            debug_assertions: !release,
            optimize: release,
            borrow: Borrow::All,
            test_mode: self == Self::Tests,
            holds_changes: false,
        }
    }

    /// Test builds synthesize a harness in place of `main`. Only library
    /// objects omit the native entry point.
    pub fn lower(
        self,
        sema: SemaOutput,
        target: SupportedTarget,
        release: bool,
    ) -> Result<LoweredProgram, LoweringError> {
        self.lower_with(sema, target, release, &self.lower_options(release), None)
    }

    /// A test program that holds changes of itself. All else is as in the usual
    /// one, also the order of its dictionaries.
    pub fn lower_changed_tests(
        sema: SemaOutput,
        target: SupportedTarget,
        release: bool,
    ) -> Result<LoweredProgram, LoweringError> {
        let options = LowerOptions {
            holds_changes: true,
            ..Self::Tests.lower_options(release)
        };
        Self::Tests.lower_with(sema, target, release, &options, None)
    }

    /// A test program that notes which `marks` it comes to, or how often.
    pub fn lower_marked_tests(
        sema: SemaOutput,
        target: SupportedTarget,
        release: bool,
        marks: &Marks,
    ) -> Result<LoweredProgram, LoweringError> {
        let options = Self::Tests.lower_options(release);
        Self::Tests.lower_with(sema, target, release, &options, Some(marks))
    }

    fn lower_with(
        self,
        sema: SemaOutput,
        target: SupportedTarget,
        release: bool,
        lower: &LowerOptions,
        marks: Option<&Marks>,
    ) -> Result<LoweredProgram, LoweringError> {
        let sema = if self == Self::Binary {
            require_entry(sema)?
        } else {
            sema
        };
        let mir = match lower_marked_package(&sema.package, lower, marks) {
            Ok(module) => module,
            Err(diagnostics) => {
                return Err(LoweringError {
                    source_map: sema.source_map,
                    diagnostics,
                });
            }
        };
        let entry = match self {
            Self::Library => EntryMode::Library,
            Self::Binary | Self::Tests => EntryMode::RuntimeMain,
        };
        // A server needs a seed that nobody can know. A developer needs one
        // that repeats a failure.
        let build_seed = crate::hash_seed::of_build(&sema.source_map, self, target, release);
        let repeats = !release || self == Self::Tests;
        let options = CodegenOptions::for_target(target)
            .with_hash_seed(repeats.then_some(build_seed))
            .with_opt_level(if release {
                OptLevel::Speed
            } else {
                OptLevel::None
            })
            .with_entry_mode(entry);
        Ok(LoweredProgram {
            mir,
            options,
            source_map: sema.source_map,
            build_seed,
        })
    }
}

impl LoweredProgram {
    /// An example with a `main` is a test too, also in a release build.
    pub(crate) fn into_test(mut self) -> Self {
        self.options.hash_seed = Some(self.build_seed);
        self
    }

    /// The texts and numbers that the code in `files` holds or compares with.
    pub fn constants(&self, files: &BTreeSet<FileId>) -> Constants {
        constants::constants(self.mir.as_module(), files)
    }

    /// Keep source locations in user binaries. Text dumps and doctests
    /// use virtual or machine-specific paths and omit them.
    pub fn emit(self) -> Result<CompiledObject, CodegenError> {
        compile_verified(&self.mir, &self.options.with_source_map(self.source_map))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::check_loaded_project;
    use crate::project::load_project_for;
    use finch_codegen::{SupportedTarget, compile_module, packed_symbols};
    use finch_sema::{PackageInput, PackedModule, SemaConfig, check_package};
    use std::num::NonZeroUsize;

    #[test]
    fn a_product_and_a_profile_decide_the_lowering_and_the_import_graph() {
        for product in [Product::Library, Product::Binary, Product::Tests] {
            let tests = product == Product::Tests;
            let graph = if tests {
                ImportGraph::Tests
            } else {
                ImportGraph::Production
            };
            assert_eq!(product.graph(), graph);
            for release in [false, true] {
                let options = product.lower_options(release);
                assert_eq!(options.debug_assertions, !release);
                assert_eq!(options.optimize, release);
                assert_eq!(options.borrow, Borrow::All);
                assert_eq!(options.test_mode, tests);
            }
        }
    }

    #[test]
    fn verified_and_raw_emission_agree_until_a_caller_changes_mir()
    -> Result<(), Box<dyn std::error::Error>> {
        let sema = finch_sema::check_source("test.finch", "func main() { print(42) }");
        assert!(sema.is_ok());
        let mir = finch_mir::lower_typed_package(&sema.package, &LowerOptions::default())
            .map_err(|bag| format!("{:?}", bag.diagnostics()))?;
        let options = CodegenOptions::host()?;
        let verified = compile_verified(&mir, &options)?;
        let raw = compile_module(mir.as_module(), &options)?;
        assert_eq!(verified.object_bytes, raw.object_bytes);

        let mut edited = mir.into_module();
        edited.functions[0].blocks[0].terminator = None;
        assert!(matches!(
            compile_module(&edited, &options),
            Err(CodegenError::MirVerification(_))
        ));
        Ok(())
    }

    /// A program that reads two folders of files that it carries.
    fn with_two_packed_folders() -> PackageInput {
        let source = "import birds.pages\nimport birds.sounds\n\n\
            func size(root: fs.Root) -> Int { root.readString(\"a\").unwrapOr(\"\").count }\n\n\
            func main() { print(size(root: sounds.root()) + size(root: pages.root())) }\n";
        let mut input = PackageInput::single_file("main.finch", format!("import fs\n{source}"));
        input.packed_modules = ["pages", "sounds"]
            .map(|name| PackedModule {
                name: format!("birds.{name}"),
                package_name: "birds".to_owned(),
                symbol: finch_abi::packed::symbol("birds", name),
                manifest: "finch.toml".to_owned(),
            })
            .into();
        input
    }

    fn assert_same_object_with_any_threads(
        name: &str,
        product: Product,
        sema: SemaOutput,
        release: bool,
    ) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let program = product
            .lower(sema, SupportedTarget::host()?, release)
            .map_err(|error| format!("{:?}", error.diagnostics))?;
        let object = |threads| -> Result<Vec<u8>, Box<dyn std::error::Error>> {
            let options = program.options.clone();
            let options = options.with_source_map(program.source_map.clone());
            let options = options.with_threads(NonZeroUsize::new(threads).ok_or("none")?);
            Ok(compile_verified(&program.mir, &options)?.object_bytes)
        };
        let one = object(1)?;
        for threads in [2, 16] {
            let same = object(threads)? == one;
            assert!(same, "{name}, release: {release}, {threads} threads");
        }
        Ok(one)
    }

    /// The tests of the library use most of what the compiler can generate. The
    /// indexes of packed files are numbers that the compiler picks on its way.
    #[test]
    fn the_object_does_not_depend_on_the_number_of_threads()
    -> Result<(), Box<dyn std::error::Error>> {
        let library = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib");
        let graph = ImportGraph::Tests;
        for release in [false, true] {
            for module in ["tasks", "uri"] {
                let project = load_project_for(Some(&library.join(module)), None, graph)?;
                let sema = check_loaded_project(&project, graph)?.sema;
                assert_same_object_with_any_threads(module, Product::Tests, sema, release)?;
            }
            let input = with_two_packed_folders();
            let sema = check_package(&input, SemaConfig::default());
            assert!(sema.is_ok(), "{:?}", sema.diagnostics.diagnostics());
            let name = "packed files";
            let object = assert_same_object_with_any_threads(name, Product::Binary, sema, release)?;
            assert_eq!(packed_symbols(&object)?.len(), 2);
        }
        Ok(())
    }

    /// Several declarations of `core` have one place in the source. The hash
    /// maps of the compiler have another order for each of these builds.
    #[test]
    fn every_build_of_a_program_gives_the_same_object() -> Result<(), Box<dyn std::error::Error>> {
        let library = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib");
        let some = |names: &[&str]| {
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>()
        };
        let programs = [
            ("core", some(&["genericCodeTakesNativeArrays"])),
            ("uri", some(&[])),
            ("tasks", some(&["tasksWith"])),
        ];
        for (module, tests) in programs {
            let object = || -> Result<Vec<u8>, Box<dyn std::error::Error>> {
                let product = Product::Tests;
                let project = load_project_for(Some(&library.join(module)), None, product.graph())?;
                let mut sema = check_loaded_project(&project, product.graph())?.sema;
                sema.package.filter_tests(&tests);
                assert!(!sema.package.test_cases().is_empty(), "{module}");
                let program = product
                    .lower(sema, SupportedTarget::host()?, false)
                    .map_err(|error| format!("{:?}", error.diagnostics))?;
                Ok(program.emit()?.object_bytes)
            };
            let first = object()?;
            for build in 0..12 {
                assert!(object()? == first, "{module}, build {build}");
            }
        }
        Ok(())
    }
}
