//! Reads as much of a SQLite statement as the runtime has to know about it.

/// A byte of a keyword, of a name or of a number.
fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || byte >= 0x80
}

/// Whether the statement can begin again at any time. `sqlite3_stmt_readonly` is not
/// enough, since it also says yes to `COMMIT`, `SAVEPOINT` and `ATTACH`.
pub(super) fn can_repeat(sql: &[u8]) -> bool {
    const READS: [&[u8]; 5] = [b"SELECT", b"WITH", b"VALUES", b"EXPLAIN", b"PRAGMA"];
    sql_tokens(sql)
        .find(|token| *token != b";")
        .is_some_and(|word| READS.iter().any(|read| word.eq_ignore_ascii_case(read)))
}

/// Separate keywords, quoted tokens and punctuation, skipping SQLite
/// whitespace and comments. Doubled quote escapes form adjacent quoted
/// tokens, which also keeps every embedded semicolon inside a token.
pub(super) fn sql_tokens(mut sql: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        loop {
            sql = sql.trim_ascii_start();
            if let Some(rest) = sql.strip_prefix(b"--") {
                sql = rest.splitn(2, |&b| b == b'\n').nth(1).unwrap_or_default();
                continue;
            }
            if let Some(rest) = sql.strip_prefix(b"/*") {
                let end = rest.windows(2).position(|w| w == b"*/")?;
                sql = &rest[end + 2..];
                continue;
            }
            if let Some(rest) = sql.strip_prefix(b"\xef\xbb\xbf") {
                sql = rest;
                continue;
            }
            let (&first, rest) = sql.split_first()?;
            let len = match first {
                b'\'' | b'"' | b'`' | b'[' => {
                    let quote = if first == b'[' { b']' } else { first };
                    rest.iter()
                        .position(|&b| b == quote)
                        .map_or(sql.len(), |i| i + 2)
                }
                _ if is_word(first) => sql.iter().take_while(|&&b| is_word(b)).count(),
                _ => 1,
            };
            let (token, tail) = sql.split_at(len);
            sql = tail;
            return Some(token);
        }
    })
}

/// The table that the first statement inserts into, without its quotes. `None`
/// for a statement that is no `INSERT` or `REPLACE`.
pub(super) fn insert_target(sql: &[u8]) -> Option<&[u8]> {
    let is = |token: &[u8], word: &str| token.eq_ignore_ascii_case(word.as_bytes());
    let mut tokens = sql_tokens(sql).skip_while(|&t| t == b";").peekable();
    // After WITH the statement follows behind tables that are in parentheses.
    let has_tables = tokens.next_if(|&t| is(t, "WITH")).is_some();
    let mut depth = 0_usize;
    loop {
        match tokens.next()? {
            b"(" => depth += 1,
            b")" => depth = depth.saturating_sub(1),
            b";" => return None,
            _ if depth > 0 => {}
            // `replace` is also a function, and can be a name.
            t if (is(t, "INSERT") || is(t, "REPLACE"))
                && tokens.peek().is_some_and(|&t| is(t, "INTO") || is(t, "OR")) =>
            {
                break;
            }
            _ if has_tables => {}
            _ => return None,
        }
    }
    tokens.find(|&t| is(t, "INTO"))?;
    let mut name = tokens.next()?;
    if tokens.next_if(|&t| t == b".").is_some() {
        name = tokens.next()?;
    }
    Some(match name {
        [b'\'' | b'"' | b'`' | b'[', inner @ .., _] => inner,
        _ => name,
    })
}

#[cfg(test)]
mod tests {
    use super::insert_target;

    #[test]
    fn insert_target_is_the_table_of_the_statement() {
        let cases = [
            ("INSERT INTO birds VALUES (1)", Some("birds")),
            (
                "; -- x\n insert or ignore into main . [my birds] DEFAULT VALUES",
                Some("my birds"),
            ),
            ("REPLACE INTO \"b2\"(n) VALUES (1)", Some("b2")),
            ("INSERT INTO v\u{f6}gel_2 SELECT 1", Some("v\u{f6}gel_2")),
            (
                "WITH x AS (SELECT 'INSERT INTO y'), replace(n) AS (SELECT 1) INSERT INTO z SELECT * FROM x",
                Some("z"),
            ),
            (
                "WITH x AS (SELECT 1) SELECT replace('a', 'b', 'c') FROM x",
                None,
            ),
            ("WITH x AS (SELECT 1) UPDATE t SET n = 1", None),
            ("UPDATE birds SET n = 1", None),
            ("DELETE FROM birds; INSERT INTO birds VALUES (1)", None),
            (
                "CREATE TRIGGER a AFTER INSERT ON b BEGIN INSERT INTO c VALUES (1); END",
                None,
            ),
            ("INSERT", None),
            ("", None),
        ];
        for (sql, table) in cases {
            assert_eq!(
                insert_target(sql.as_bytes()),
                table.map(str::as_bytes),
                "{sql}"
            );
        }
    }
}
