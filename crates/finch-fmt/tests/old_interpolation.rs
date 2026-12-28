//! The formatter does not touch a file that still uses `"\(value)"`.

use finch_diagnostics::codes;
use finch_fmt::{FormatConfig, FormatError, format_source};

#[test]
fn leaves_a_file_with_the_former_interpolation_unchanged() {
    let source = "func main( ) { print(\"a \\(1)\") }\n";
    match format_source("a.finch", source, &FormatConfig::default()) {
        Err(FormatError::Syntax { diagnostics, .. }) => {
            let codes: Vec<_> = diagnostics.diagnostics().iter().map(|d| d.code).collect();
            assert_eq!(codes, [Some(codes::E0014)]);
        }
        other => panic!("expected one syntax error, got {other:?}"),
    }
}
