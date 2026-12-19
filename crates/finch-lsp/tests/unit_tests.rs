#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Cursor;
use std::path::Path;
use std::process::{Command, Stdio};

use finch_diagnostics::{BytePos, SourceMap, Span};
use finch_lsp::analysis::FINCH_KEYWORDS;
use finch_lsp::position::{
    apply_range_edit, byte_pos_to_utf16, file_uri_to_path, path_to_file_uri, span_to_range,
    utf16_pos_to_byte_offset_str, utf16_to_byte_pos,
};
use finch_lsp::protocol::{IncomingMessage, Position, Range, RequestId};
use finch_lsp::transport::{TransportError, read_message, write_frame};
use finch_lsp::{ExitStatus, Server};
use serde_json::json;

#[test]
fn utf16_conversions_ascii_bmp_astral_and_zwj_emoji() {
    let mut sm = SourceMap::new();
    // Line 0: ASCII + CRLF
    // Line 1: BMP multibyte ("café") + LF
    // Line 2: Astral emoji ("🦀" = 4 UTF-8 bytes, 2 UTF-16 code units) + LF
    // Line 3: ZWJ + skin-tone emoji ("👩🏽‍💻" = U+1F469[2] + U+1F3FD[2] + U+200D[1] + U+1F4BB[2] = 7 UTF-16 code units)
    let src = "let a = 1\r\nlet café = 2\nlet crab = \"🦀!\"\nlet dev = \"👩🏽‍💻x\"\n";
    let fid = sm.add_file("unicode.finch", src);
    let file = sm.get(fid).unwrap();

    // Line 0: `let a = 1`
    let pos_1 = BytePos::new(src.find('1').unwrap() as u32);
    assert_eq!(byte_pos_to_utf16(file, pos_1), Position::new(0, 8));
    assert_eq!(utf16_to_byte_pos(file, Position::new(0, 8)), pos_1);

    // Line 1: `let café = 2` -> 'é' is 2 UTF-8 bytes, 1 UTF-16 code unit.
    let e_off = src.find('é').unwrap() as u32;
    assert_eq!(
        byte_pos_to_utf16(file, BytePos::new(e_off)),
        Position::new(1, 7)
    );
    // Mid-UTF-8-char byte offset clamps to the enclosing character start (col 7).
    assert_eq!(
        byte_pos_to_utf16(file, BytePos::new(e_off + 1)),
        Position::new(1, 7)
    );
    let after_e = e_off + 'é'.len_utf8() as u32;
    assert_eq!(
        byte_pos_to_utf16(file, BytePos::new(after_e)),
        Position::new(1, 8)
    );
    assert_eq!(
        utf16_to_byte_pos(file, Position::new(1, 8)),
        BytePos::new(after_e)
    );

    // Line 2: `let crab = "🦀!"`
    // Before 🦀: `let crab = "` -> 12 ASCII chars -> UTF-16 col 12.
    let crab_off = src.find('🦀').unwrap() as u32;
    assert_eq!(
        byte_pos_to_utf16(file, BytePos::new(crab_off)),
        Position::new(2, 12)
    );
    // '🦀' occupies 2 UTF-16 code units, so '!' is at col 14.
    let bang_off = crab_off + '🦀'.len_utf8() as u32;
    assert_eq!(
        byte_pos_to_utf16(file, BytePos::new(bang_off)),
        Position::new(2, 14)
    );
    assert_eq!(
        utf16_to_byte_pos(file, Position::new(2, 14)),
        BytePos::new(bang_off)
    );
    // Mid-surrogate-pair UTF-16 column (13) clamps cleanly to start of '🦀' without panicking.
    assert_eq!(
        utf16_to_byte_pos(file, Position::new(2, 13)),
        BytePos::new(crab_off)
    );

    // Line 3: `let dev = "👩🏽‍💻x"`
    // Prefix `let dev = "` = 11 UTF-16 code units.
    // `👩🏽‍💻` = 7 UTF-16 code units, so `x` starts at col 18!
    let dev_emoji = "👩🏽‍💻";
    assert_eq!(dev_emoji.encode_utf16().count(), 7);
    let emoji_off = src.find(dev_emoji).unwrap() as u32;
    assert_eq!(
        byte_pos_to_utf16(file, BytePos::new(emoji_off)),
        Position::new(3, 11)
    );
    let x_off = emoji_off + dev_emoji.len() as u32;
    assert_eq!(
        byte_pos_to_utf16(file, BytePos::new(x_off)),
        Position::new(3, 18)
    );
    assert_eq!(
        utf16_to_byte_pos(file, Position::new(3, 18)),
        BytePos::new(x_off)
    );
    assert_eq!(
        utf16_pos_to_byte_offset_str(src, Position::new(3, 18)),
        x_off as usize
    );

    // Span covering the emoji itself maps to exact UTF-16 range (3, 11)..(3, 18).
    let emoji_span = Span::from_offsets(fid, emoji_off, x_off);
    assert_eq!(
        span_to_range(file, emoji_span),
        Range::new(Position::new(3, 11), Position::new(3, 18))
    );

    // Out-of-bounds clamping never panics.
    assert_eq!(
        utf16_to_byte_pos(file, Position::new(999, 999)),
        BytePos::new(file.byte_len())
    );
    let _ = byte_pos_to_utf16(file, BytePos::new(u32::MAX));
}

#[test]
fn incremental_range_edit_handles_emoji_and_utf16() {
    let mut doc = "let s = \"👩🏽‍💻 hello\"\n".to_string();
    // Replace "hello" (starts at UTF-16 col 9 + 7 + 1 = 17, ends at 22) with "finch".
    apply_range_edit(
        &mut doc,
        Range::new(Position::new(0, 17), Position::new(0, 22)),
        "finch",
    );
    assert_eq!(doc, "let s = \"👩🏽‍💻 finch\"\n");
}

#[test]
fn file_uri_round_trip_with_spaces_and_localhost() {
    let path = Path::new("/tmp/my finch project/src/main.finch");
    let uri = path_to_file_uri(path);
    assert_eq!(uri, "file:///tmp/my%20finch%20project/src/main.finch");
    assert_eq!(file_uri_to_path(&uri).as_deref(), Some(path));

    let localhost_uri = "file://localhost/tmp/hello%20world.finch";
    assert_eq!(
        file_uri_to_path(localhost_uri).as_deref(),
        Some(Path::new("/tmp/hello world.finch"))
    );
    assert!(file_uri_to_path("https://example.com/a.finch").is_none());
}

#[test]
fn transport_framing_edge_cases_and_error_recovery() {
    // 1. Clean EOF -> Ok(None)
    let mut empty = Cursor::new(Vec::<u8>::new());
    assert!(read_message(&mut empty).unwrap().is_none());

    // 2. Valid frame with Content-Type + lowercase content-length + leading blank lines
    let body = r#"{"jsonrpc":"2.0","id":7,"method":"shutdown","params":null}"#;
    let frame = format!(
        "\r\n\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let mut cur = Cursor::new(frame.into_bytes());
    let msg = read_message(&mut cur).unwrap().unwrap();
    match msg {
        IncomingMessage::Request(req) => {
            assert_eq!(req.id, RequestId::Int(7));
            assert_eq!(req.method, "shutdown");
        }
        other => panic!("expected request, got {other:?}"),
    }

    // 3. Missing Content-Length header
    let mut no_len = Cursor::new(b"Content-Type: text/plain\r\n\r\n{}".to_vec());
    assert!(matches!(
        read_message(&mut no_len),
        Err(TransportError::InvalidHeader(_))
    ));

    // 4. Non-numeric Content-Length
    let mut bad_len = Cursor::new(b"Content-Length: nope\r\n\r\n".to_vec());
    assert!(matches!(
        read_message(&mut bad_len),
        Err(TransportError::InvalidHeader(_))
    ));

    // 5. Oversized frame rejected before allocation
    let mut huge = Cursor::new(b"Content-Length: 999999999999\r\n\r\n".to_vec());
    assert!(matches!(
        read_message(&mut huge),
        Err(TransportError::FrameTooLarge(_))
    ));

    // 6. Malformed JSON body -> InvalidJson
    let bad_json = b"{not valid json";
    let bad_frame = format!(
        "Content-Length: {}\r\n\r\n{}",
        bad_json.len(),
        std::str::from_utf8(bad_json).unwrap()
    );
    let mut cur_bad = Cursor::new(bad_frame.into_bytes());
    assert!(matches!(
        read_message(&mut cur_bad),
        Err(TransportError::InvalidJson(_))
    ));

    // 7. Server recovers from malformed JSON frame and still processes subsequent initialize/shutdown/exit!
    let mut stream = Vec::new();
    stream.extend_from_slice(b"Content-Length: 5\r\n\r\n{bad!");
    write_frame(
        &mut stream,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        }),
    )
    .unwrap();
    write_frame(
        &mut stream,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "shutdown",
            "params": null
        }),
    )
    .unwrap();
    write_frame(
        &mut stream,
        &json!({
            "jsonrpc": "2.0",
            "method": "exit",
            "params": null
        }),
    )
    .unwrap();

    let mut reader = Cursor::new(stream);
    let mut output = Vec::new();
    let mut server = Server::new();
    let status = server.run(&mut reader, &mut output);
    assert_eq!(status, ExitStatus::Clean);
    let out_str = String::from_utf8(output).unwrap();
    assert!(out_str.contains("-32700"), "expected parse error response");
    assert!(
        out_str.contains("\"finch-lsp\""),
        "expected initialize response after recovery"
    );
}

#[test]
fn reserved_and_contextual_keyword_completions() {
    assert_eq!(FINCH_KEYWORDS.len(), 36);
    assert!(!FINCH_KEYWORDS.contains(&"sending"));
    assert!(FINCH_KEYWORDS.contains(&"actor"));
    assert!(FINCH_KEYWORDS.contains(&"move"));
    assert!(FINCH_KEYWORDS.contains(&"par"));
    assert!(FINCH_KEYWORDS.contains(&"associatedtype"));
    assert!(FINCH_KEYWORDS.contains(&"weak"));
    assert!(!FINCH_KEYWORDS.contains(&"async"));
    assert!(!FINCH_KEYWORDS.contains(&"await"));
    assert!(!FINCH_KEYWORDS.contains(&"try"));
    assert!(!FINCH_KEYWORDS.contains(&"newtype"));
}

#[test]
fn cli_binary_flags_and_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_finch-lsp");

    let ver = Command::new(bin).arg("--version").output().unwrap();
    assert!(ver.status.success());
    let ver_stdout = String::from_utf8(ver.stdout).unwrap();
    assert!(ver_stdout.starts_with("finch-lsp "));

    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_stdout = String::from_utf8(help.stdout).unwrap();
    assert!(help_stdout.contains("--stdio"));

    let bad = Command::new(bin).arg("--bogus-flag").output().unwrap();
    assert_eq!(bad.status.code(), Some(2));

    // Exit notification without prior shutdown -> exit code 1 per LSP 3.17 spec.
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        write_frame(
            &mut stdin,
            &json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
        )
        .unwrap();
    }
    let exit_status = child.wait().unwrap();
    assert_eq!(exit_status.code(), Some(1));
}
