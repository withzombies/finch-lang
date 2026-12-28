//! The one list of the compiler's diagnostic codes.
//!
//! Each entry gives a code its constant and a one-line summary. A code keeps
//! its number and its meaning: add a new entry for a new rule instead of
//! reusing one. The test below reads every crate's sources and fails on a
//! code that is written there and missing here, or listed here and written
//! nowhere. Lint codes (`L0001`...) are in `finch-lint` and the MIR verifier's
//! (`MIR001`...) in `finch-mir`.
//!
//! ```
//! use finch_diagnostics::{Diagnostic, codes};
//!
//! let error = Diagnostic::error("unterminated block comment").with_code(codes::E0007);
//! assert_eq!(error.code, Some(codes::E0007));
//! assert_eq!(codes::summary(codes::E0007), Some("A block comment is not closed."));
//! ```

use crate::diagnostic::DiagnosticCode;

macro_rules! codes {
    ($($id:ident, $summary:literal;)+) => {
        $(#[doc = $summary] pub const $id: DiagnosticCode = DiagnosticCode(stringify!($id));)+

        /// Every code with its summary, in ascending order.
        pub const ALL: [(DiagnosticCode, &str); [$(stringify!($id)),+].len()] =
            [$(($id, $summary)),+];
    };
}

/// What a code reports, or `None` for a code that is not in the catalog.
pub fn summary(code: DiagnosticCode) -> Option<&'static str> {
    let at = ALL
        .binary_search_by_key(&code, |(listed, _)| *listed)
        .ok()?;
    ALL.get(at).map(|(_, summary)| *summary)
}

codes! {
    // Lexing and conditional compilation.
    E0000, "A character cannot start any token.";
    E0001, "An integer literal has no digits or does not fit.";
    E0002, "A floating-point literal has a malformed exponent or does not fit.";
    E0003, "A string literal or an interpolation in it is not closed.";
    E0004, "The text of a multi-line string does not start on a new line.";
    E0005, "A line of a multi-line string is indented less than its closing quotes.";
    E0006, "An escape sequence in a string is invalid or not closed.";
    E0007, "A block comment is not closed.";
    E0010, "`#else`, `#elseif` or `#endif` is out of place.";
    E0011, "A conditional compilation condition or directive is malformed.";
    E0012, "An `#if` block is not closed.";
    E0013, "A compilation condition, target OS or architecture is unknown.";
    E0014, "An f-string field is not closed or has a stray brace.";

    // Parsing.
    E0100, "A different token or declaration was expected here.";
    E0101, "A type was expected, or a function type is written wrongly.";
    E0102, "A `where` clause constraint has neither `==` nor `:`.";
    E0103, "An `impl ... for` has no trait name before `for`.";
    E0104, "A pattern was expected, or this cannot be a pattern.";
    E0105, "`weak` is used somewhere other than a stored `var` of a class.";
    E0106, "An expression was expected.";
    E0107, "An assignment target or `_` is used wrongly.";
    E0108, "`sending` is no longer a type annotation.";
    E0110, "A trailing closure sits directly in a statement header.";
    E0111, "A later trailing closure has no argument label.";
    E0112, "A propagated expression needs parentheses before member access.";
    E0113, "`move` is not on a call argument that names a whole local.";
    E0114, "An f-string field has an invalid conversion, fill, width or precision.";
    E0120, "`init` or `static let` is outside an inherent `impl Type` block.";
    E0121, "`static` or `pub` is on a declaration that cannot take it.";
    E0122, "An attribute is unknown, misplaced or has wrong test options.";
    E0123, "A computed property or a trait property is declared wrongly.";
    E0124, "An associated type in a trait is not declared with `associatedtype`.";
    E0125, "An `impl` block binds an associated type explicitly.";
    E0126, "The source is nested too deeply.";
    E0127, "A tuple index is too large.";
    E0128, "A function has more parameters than the limit.";
    E0129, "This kind of declaration cannot be inside a function.";
    E0130, "A trait has a `where` clause.";

    // Modules, names and declarations.
    E0201, "Two modules have the same name.";
    E0202, "A module imports itself.";
    E0203, "An imported module is unknown or private to another package.";
    E0204, "Module imports form a cycle.";
    E0205, "A standard library file is not in the compiler's manifest.";
    E0206, "Standard library sources are outside the compiler's checkout.";
    E0207, "A declaration that exists only for tests is used outside tests.";
    E0208, "A test file adds something to a type that only its module may give it.";
    E0209, "A declaration, generic parameter or import has the name of a built-in type.";
    E0210, "Two types or traits have the same name.";
    E0211, "Two generic parameters have the same name.";
    E0212, "A name used as a trait is not a trait.";
    E0213, "A type name is unknown or ambiguous.";
    E0214, "A module is unknown, not imported or imported only for tests.";
    E0215, "A module has no type of this name.";
    E0216, "A type is private to its module or internal to the standard library.";
    E0217, "A trait is used directly as a concrete type.";
    E0218, "Two fields or properties of a type have the same name.";
    E0219, "A `weak` property is not a `weak var` of optional class type in a class.";
    E0221, "Two cases or payload keys of an enum have the same name.";
    E0222, "Two associated types of a trait have the same name.";
    E0223, "`init` is declared outside an `impl Type` block.";
    E0224, "Two module bindings have the same name.";
    E0225, "An inherent `impl` or `static let` is outside the type's module.";
    E0226, "`init` is declared in a trait conformance `impl`.";
    E0227, "Two parameters have the same name.";
    E0228, "A variadic parameter is not the last one.";
    E0229, "A public declaration exposes a private type or trait.";
    E0230, "Two callables or constants have the same name and labels.";
    E0231, "A call matches more than one function.";
    E0232, "`spawn` is used without a scope.";
    E0233, "A function name is unknown here or in its module.";
    E0234, "A function or method is private.";
    E0235, "A Rust dependency does not export this function or method.";
    E0236, "The arguments or their labels do not fit the callee.";
    E0237, "A test that draws values takes something else too, or `tries:` stands at another test.";
    E0238, "A test has parameters without arguments or a wrong return type.";
    E0239, "A test is among the shared helpers in `tests/support/`.";
    E0240, "An associated type name is provided by several traits.";
    E0241, "A type has no associated type of this name.";
    E0242, "A direct bound is in a `where` clause instead of on the parameter.";
    E0243, "A `where` equality involves no associated type.";
    E0244, "Two `where` equalities contradict each other.";
    E0245, "Resolving an associated type exceeded the work limit.";
    E0246, "An associated type projection refers to itself.";
    E0247, "An associated type of an `impl` cannot be inferred.";
    E0248, "An `impl` infers two different types for one associated type.";
    E0249, "A method's own type parameter escapes into an associated type.";
    E0250, "A type requests the same synthesized trait twice.";
    E0251, "A trait cannot be synthesized for this type.";
    E0252, "Synthesis is requested on a type that is not a struct or enum.";
    E0253, "`Decode` cannot be synthesized next to an explicit initializer.";
    E0254, "`Decode` cannot be synthesized because a private field is not in the public initializer.";
    E0255, "A field or payload does not conform to the trait being synthesized.";
    E0260, "`Send` is implemented by hand.";
    E0261, "A type that is not a class implements `Cursor`.";
    E0262, "`Drop` is implemented outside the class's module.";
    E0263, "A type that is not a class implements `Drop`.";
    E0264, "A foreign trait is implemented for a foreign type.";
    E0265, "Two implementations of a trait cover the same type.";
    E0266, "A type implements a trait and not its supertraits.";
    E0267, "An associated type of an `impl` does not satisfy its bound.";
    E0268, "An `impl` declares the same method twice.";
    E0269, "An implementation is `static` where the trait is not, or the reverse.";
    E0270, "A method's generic parameter count differs from the trait's.";
    E0271, "A method's bounds ask for more than its trait promises.";
    E0272, "A parameter type differs from the trait's.";
    E0273, "A return type or another part of a signature differs from the trait's.";
    E0274, "An `impl` lacks a requirement of its trait.";
    E0275, "A method is not in the trait, or two traits give it.";
    E0276, "`Drop.drop` is called or taken as a value.";
    E0277, "A trait method cannot be called on the trait or through `any Trait`.";
    E0278, "A call to a static trait method does not name one implementing type.";
    E0279, "A type has two iteration methods of the same name.";
    E0280, "A type that is not a struct implements a struct-only trait.";
    E0281, "A trait declares a method or property that a supertrait already has.";
    E0282, "A type implements both `Lookup` and `Indexed`.";
    E0283, "A module imports two modules whose names end in the same word.";

    // Constants, flow, expressions and types.
    E0301, "A value that must be a compile-time constant is not one.";
    E0302, "Module bindings or field defaults need each other to start.";
    E0310, "A match arm can never be reached.";
    E0311, "A `match` does not cover every value.";
    E0312, "A `let`, `var` or `for` pattern can fail to match.";
    E0320, "A function returning `Never` can finish normally.";
    E0321, "A path through a function returns no value.";
    E0322, "A `guard` body falls through.";
    E0323, "A stored field is read before it is initialized.";
    E0324, "A parameter or `let` binding is assigned again.";
    E0325, "A `let` field is assigned more than once.";
    E0326, "`self` is used before all stored fields are initialized.";
    E0327, "A variable is used before it is initialized.";
    E0328, "An initializer returns with stored fields unset.";
    E0330, "A declaration has neither a type annotation nor an initializer.";
    E0331, "A compound assignment is not defined for this target.";
    E0332, "A `return` has no value where one is required.";
    E0333, "`break` or `continue` is outside a loop.";
    E0334, "A `for` loop is given a value that cannot be iterated.";
    E0335, "Optional unwrapping is applied to a value that is not optional.";
    E0336, "An assignment target is immutable or not assignable.";
    E0337, "A value or member name is unknown here.";
    E0338, "A read-only property is assigned.";
    E0339, "A field, property, binding, constant or method is private.";
    E0340, "An assignment goes through an immutable binding.";
    E0341, "A type has no field or member of this name.";
    E0342, "A type does not support this subscript.";
    E0343, "A literal or `nil` pattern does not match the value's type.";
    E0344, "A tuple pattern does not match the value's type.";
    E0345, "An enum case pattern has the wrong number of payload arguments.";
    E0346, "A pattern names a case or a type the value does not have.";
    E0347, "A literal does not fit in its type.";
    E0348, "`nil` is used where no optional type is expected.";
    E0349, "`self` is used where there is none.";
    E0350, "An enum case written `.name` has no type to belong to.";
    E0351, "An enum case is given the wrong number of payload arguments.";
    E0352, "A type has no case or static member of this name.";
    E0353, "The element type of an empty literal cannot be inferred.";
    E0354, "A prefix operator is not defined for this type.";
    E0355, "A tuple index is used on a value that is not a tuple.";
    E0356, "A binary operator is not defined for these operands.";
    E0357, "A function or method cannot be used as a value this way.";
    E0358, "A type has no method of this name.";
    E0359, "A value is called that is not a function, or a type stands where a value is needed.";
    E0360, "`?.` is used on a value that is not optional.";
    E0361, "`?` is used in a function that does not return a `Result`.";
    E0362, "`?` is applied to a value that is not a `Result`.";
    E0363, "`Never` is constructed.";
    E0364, "An initializer is private or does not exist.";
    E0365, "A private field label is used in a public initializer or `copy`.";
    E0366, "A type has no accessible synthesized `copy`.";
    E0367, "Generic arguments are miscounted or cannot be inferred.";
    E0368, "A type does not satisfy a required bound.";
    E0369, "A `where` constraint is not satisfied in a call.";
    E0370, "A type that is not `Send` is used where `Send` is required.";
    E0371, "A value has a different type than expected.";
    E0372, "A dictionary key or set element is not `Hashable`.";
    E0373, "Pattern alternatives bind different names or types.";
    E0374, "A value type contains itself and has no finite size.";
    E0375, "A type alias refers to itself.";
    E0376, "Supertraits or blanket implementations form a cycle.";
    E0377, "An expanded type is too complex.";
    E0378, "Recursive specialization of a generic keeps growing.";
    E0379, "An executable has no `func main()` in its root module.";
    E0380, "`#require` is given a value that is not an optional, a `Result` or a `Bool`.";
    E0381, "A variable shared by a closure has no initial value.";
    E0398, "An f-string field or its format does not fit the value.";

    // Isolation, ownership and cleanup.
    E0401, "`Drop` is implemented for a class that can reach a strong cycle.";
    E0402, "A module declares a `var`.";
    E0403, "A module binding holds a type that is not `Send`.";
    E0404, "A module binding holds a `Mutex`.";
    E0405, "A module binding is not a constant, an `Atomic` or a `Service`.";
    E0410, "A value is transferred while a child task has not been joined.";
    E0411, "An argument aliases a region that the same call transfers.";
    E0412, "A value cannot be moved because exclusive ownership cannot be shown.";
    E0413, "A value is moved or replaced while it is borrowed or needed on exit.";
    E0414, "`move` is applied to something that is not a whole local or parameter.";
    E0415, "Actor state or an actor's turn is used from outside the actor.";
    E0416, "An actor reply is not `Send`.";
    E0417, "A borrowed parameter or body is kept beyond the call.";
    E0418, "A value that is tied to its task changes tasks.";
    E0420, "A `Scope` escapes its `withScope` or is captured by a child.";
    E0421, "A value that is not shareable crosses a task boundary.";
    E0422, "A closure on another task writes a captured `var`.";
    E0423, "A closure on another task captures a value that is not `Send`.";
    E0424, "A callback that may run once is called again.";
    E0430, "A `scoped` value goes where its exit action cannot be checked.";
    E0431, "`self` is retained inside `Drop.drop()`.";
    E0432, "An exit action calls something that cannot be verified.";
    E0440, "A noncopyable value is stored where it cannot live.";
    E0441, "A noncopyable type is substituted for a generic parameter.";
    E0442, "Noncopyable storage is copied instead of borrowed or moved.";
    E0443, "Borrowed or noncopyable storage is retained by a callee.";
    E0444, "A borrowed body, cursor or storage escapes the call that lends it.";
    E0445, "A stream or source that belongs to one task is used on another.";
    E0446, "An exit action or implicit release does work that is not allowed there.";

    // Rust bindings.
    E0901, "A Rust binding targets an unsupported platform.";
    E0902, "A file needed for a Rust binding cannot be read or written.";
    E0903, "`finch.toml` cannot be parsed.";
    E0904, "A `[rust.*]` section of `finch.toml` is invalid.";
    E0905, "The inventory of a Rust crate cannot be inspected.";
    E0906, "A selected Rust export is not in the crate.";
    E0907, "A selected Rust export is private.";
    E0908, "A selected Rust export has an unsupported shape.";
    E0909, "A whole-crate binding meets public items it cannot bind.";
    E0910, "Several Rust items map to one Finch name.";
    E0911, "A rename in a Rust binding is invalid.";
    E0912, "An FFI contract in a Rust binding is invalid.";
    E0915, "The Rust wrapper library for a binding failed to build.";

    // Internal errors, code generation and linking.
    E9001, "MIR lowering met a program shape it does not expect (a compiler bug).";
    E9002, "The Cranelift target configuration failed.";
    E9003, "Emitting the object file failed.";
    E9004, "Cranelift rejected generated IR.";
    E9005, "Code generation met invalid MIR.";
    E9006, "A construct exceeds a limit of the backend.";
    E9007, "MIR verification failed before code generation.";
    E9008, "The target is not one of the supported platforms.";
    E9101, "The Finch runtime library is missing.";
    E9102, "A static library to link is missing.";
    E9103, "The linker was given no object files.";
    E9104, "A file needed for linking cannot be read or written.";
    E9105, "The linker driver cannot be started.";
    E9106, "The linker failed.";

    // Warnings.
    W0001, "A command line is built from formatted text instead of arguments.";
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    /// `E0102` or `W0001` starting at byte `at`.
    fn code_at(text: &str, at: usize) -> Option<&str> {
        let code = text.get(at..at + 5)?;
        let (kind, digits) = code.as_bytes().split_first()?;
        (matches!(kind, b'E' | b'W') && digits.iter().all(u8::is_ascii_digit)).then_some(code)
    }

    /// The codes written in `text` as `"E0102"` or as `codes::E0102`.
    fn written_codes(text: &str, found: &mut BTreeSet<String>) {
        for at in 0..text.len() {
            let Some(code) = code_at(text, at) else {
                continue;
            };
            let before = text.get(..at).unwrap_or_default();
            let after = text.get(at + 5..).unwrap_or_default();
            let literal = before.ends_with('"') && after.starts_with('"');
            let constant = before.ends_with("codes::")
                && !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
            if literal || constant {
                found.insert(code.to_owned());
            }
        }
    }

    fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
        let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, files);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }

    #[test]
    fn finds_codes_written_as_literals_and_constants() {
        let mut found = BTreeSet::new();
        written_codes(
            r#"with_code("E0102") codes::W0001, codes::E90011 "E12345" error[E0007] "X0001""#,
            &mut found,
        );
        assert_eq!(found.into_iter().collect::<Vec<_>>(), ["E0102", "W0001"]);
    }

    #[test]
    fn catalog_is_sorted_and_summarized() {
        for pair in ALL.windows(2) {
            assert!(pair[0].0 < pair[1].0, "{} is out of order", pair[1].0);
        }
        for (code, text) in ALL {
            assert!(code_at(code.as_str(), 0).is_some(), "{code} is malformed");
            assert!(text.ends_with('.'), "{code} needs a sentence");
            assert_eq!(summary(code), Some(text));
        }
        assert_eq!(summary(DiagnosticCode("E9999")), None);
    }

    #[test]
    #[cfg_attr(miri, ignore)] // Reads the sources of the crates, which Miri isolates.
    fn catalog_lists_exactly_the_codes_the_crates_write() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&crates).unwrap() {
            let src = entry.unwrap().path().join("src");
            if src.is_dir() {
                rust_files(&src, &mut files);
            }
        }
        assert!(files.len() > 100, "found only {} sources", files.len());

        let mut written = BTreeSet::new();
        for file in &files {
            if !file.ends_with("finch-diagnostics/src/codes.rs") {
                written_codes(&std::fs::read_to_string(file).unwrap(), &mut written);
            }
        }
        let listed: BTreeSet<String> = ALL.iter().map(|(code, _)| code.to_string()).collect();

        let unlisted: Vec<_> = written.difference(&listed).collect();
        assert!(
            unlisted.is_empty(),
            "add these codes to codes.rs: {unlisted:?}"
        );
        let unused: Vec<_> = listed.difference(&written).collect();
        assert!(
            unused.is_empty(),
            "no crate writes these codes; remove them from codes.rs: {unused:?}"
        );
    }
}
