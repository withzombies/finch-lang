//! `// finch-lint: allow(...)`, which takes rule codes such as `L0001` and names
//! such as `c-style-index-loop`. [`finch_syntax::allow_comments`] says where the
//! comment can stand.

use std::collections::BTreeSet;

use finch_syntax::allow_comments::{self, AllowMap, Allowed, FileAllows};

use crate::LintCode;

pub type FileSuppressions = FileAllows<LintCode>;
pub type SuppressionMap = AllowMap<LintCode>;

impl Allowed for LintCode {
    const TOOL: &'static str = "finch-lint";

    fn all() -> Vec<Self> {
        Self::ALL.to_vec()
    }

    fn parse(name: &str) -> Option<Self> {
        Self::parse(name)
    }
}

/// Parses `// finch-lint: allow(...)` directives directly from source text.
pub fn parse_file_suppressions(source: &str) -> FileSuppressions {
    allow_comments::parse_file_allows(source)
}

/// Parses the body of a line comment (with leading `//` stripped).
pub fn parse_allow_directive(comment_body: &str) -> Option<BTreeSet<LintCode>> {
    allow_comments::parse_allow_directive(comment_body)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use finch_diagnostics::{DiagnosticBag, SourceMap};

    use super::*;

    #[test]
    fn raw_string_with_slashes_is_not_split_as_comment() {
        let line = r##"let url = #"https://example.com"#"##;
        let src = line;
        let parsed = parse_file_suppressions(src);
        assert!(parsed.line_allows.is_empty());
        assert!(parsed.file_allows.is_empty());
    }

    #[test]
    fn raw_string_with_trailing_allow_comment_parses_directive() {
        let src = r##"let url = #"https://example.com"# // finch-lint: allow(L0001)"##;
        let parsed = parse_file_suppressions(src);
        assert_eq!(
            parsed.line_allows.get(&0),
            Some(&BTreeSet::from([LintCode::L0001]))
        );

        let multi_hash = r###"let s = ##"https://example.com/#"//finch-lint: allow(L0002)"## // finch-lint: allow(L0003)"###;
        let parsed_multi = parse_file_suppressions(multi_hash);
        assert_eq!(
            parsed_multi.line_allows.get(&0),
            Some(&BTreeSet::from([LintCode::L0003]))
        );
    }

    #[test]
    fn block_comment_and_f_string_with_slashes_do_not_hide_trailing_allow() {
        let line = r#"let s = f"{x}//not_comment" /* // finch-lint: allow(L0002) */ // finch-lint: allow(L0001)"#;
        let parsed = parse_file_suppressions(line);
        assert_eq!(
            parsed.line_allows.get(&0),
            Some(&BTreeSet::from([LintCode::L0001]))
        );
        for line in [
            "let x = 1 /* // finch-lint: allow(L0001) /* // */ */",
            "let x = 1 /// finch-lint: allow(L0001)",
        ] {
            assert!(parse_file_suppressions(line).line_allows.is_empty());
        }
    }

    #[test]
    fn visitor_collects_enclosing_decl_stmt_if_and_match_spans() {
        let src = "\
func demo(_ x: Int) -> Int {
    // finch-lint: allow(L0001)
    let y = match x {
        case 0 => 1
        case _ => 2
    }
    if y > 0 {
        return y
    }
    return 0
}
";
        let mut sm = SourceMap::new();
        let fid = sm.add_file("test.finch", src.to_string());
        let mut bag = DiagnosticBag::new();
        let ast_file = finch_syntax::parse_source(fid, src, &mut bag);
        assert!(bag.is_empty(), "unexpected parse errors: {bag:?}");

        let mut asts = BTreeMap::new();
        asts.insert(fid, &ast_file);
        let map = SuppressionMap::build(&sm, &asts);
        let entry = map.get(fid).expect("file entry");
        // Line 2 (`let y = match x { ... }`) should produce an enclosing span covering the match body.
        assert!(entry.span_allows.iter().any(|(sp, rules)| {
            rules.contains(&LintCode::L0001)
                && sm.get(fid).unwrap().line_index(sp.start) == 2
                && sp.len() > 20
        }));
    }
}
