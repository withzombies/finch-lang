// Native Finch syntax highlighting for mdBook (Highlight.js 10.x and 11.x).
//
// Registers the `finch` language grammar on the global `hljs` object bundled by
// mdBook and highlights all `code.language-finch` blocks (including blocks that
// `book.js` skipped before this script loaded).
(function () {
    "use strict";

    // Guard against stale custom `mdbook-theme` values shared across repos on the
    // same `*.github.io` origin that would otherwise strip `.light` and leave CSS
    // theme variables undefined.
    var validThemes = ["light", "rust", "coal", "navy", "ayu"];
    var rootClasses = document.documentElement && document.documentElement.classList;
    if (rootClasses && !validThemes.some(function (t) { return rootClasses.contains(t); })) {
        var fallback = (window.matchMedia && window.matchMedia("(prefers-color-scheme: dark)").matches) ? "navy" : "light";
        rootClasses.add(fallback);
        try { localStorage.setItem("mdbook-theme", fallback); } catch (_) {}
    }

    function finchLanguage(hljs) {
        // Reserved Finch keywords from crates/finch-syntax/src/lexer/token.rs.
        // Non-Finch words such as async, await,
        // try, catch, throw, throws, defer, mutating, newtype, and type are
        // intentionally excluded.
        var KEYWORDS = {
            keyword:
                "import pub func static init struct class enum case trait impl " +
                "for associatedtype typealias where let var weak return if else " +
                "guard while in match break continue par self Self any",
            literal: "true false nil",
            built_in: "print assert precondition scoped withScope",
        };

        // Keep ordinary identifiers and calls named actor and move uncolored.
        var CONTEXTUAL_KEYWORD = {
            className: "keyword",
            variants: [
                { begin: /(?<!\.)\bactor(?=\s+[A-Z][A-Za-z0-9_]*)/ },
                { begin: /(?<!\.)\bmove(?=\s+[A-Za-z_][A-Za-z0-9_]*\s*(?:[,)]|$))/ },
            ],
            relevance: 0,
        };

        var COMMENT_TAG = {
            className: "doctag",
            begin: /\b(?:TODO|FIXME|NOTE|XXX)\b/,
            relevance: 0,
        };

        var DOC_COMMENT = hljs.COMMENT("///(?!/)", "$", {
            contains: [COMMENT_TAG],
        });

        var LINE_COMMENT = hljs.COMMENT("//", "$", {
            contains: [COMMENT_TAG],
        });

        var BLOCK_COMMENT = hljs.COMMENT("/\\*", "\\*/", {
            contains: ["self", COMMENT_TAG],
        });

        var NUMBER = {
            className: "number",
            variants: [
                { begin: /\b0[xX]_*[0-9a-fA-F][0-9a-fA-F_]*\b/ },
                { begin: /\b0[bB]_*[01][01_]*\b/ },
                { begin: /\b0[oO]_*[0-7][0-7_]*\b/ },
                {
                    begin: /\b[0-9][0-9_]*\.[0-9][0-9_]*(?:[eE][+-]?_*[0-9][0-9_]*)?\b/,
                },
                { begin: /\b[0-9][0-9_]*[eE][+-]?_*[0-9][0-9_]*\b/ },
                { begin: /\b[0-9][0-9_]*\b/ },
            ],
            relevance: 0,
        };

        var ATTRIBUTE_OR_DIRECTIVE = {
            className: "meta",
            variants: [
                { begin: /@Test\b/ },
                { begin: /#(?:expect|if|elseif|else|endif)\b/ },
            ],
        };

        // UpperCamelCase type names (excluding `Self`, which is a Finch keyword).
        var TYPE_NAME = {
            className: "type",
            begin: /\b(?!Self\b)[A-Z][A-Za-z0-9_]*\b/,
            relevance: 0,
        };

        // Ordered argument labels and parameter/field labels (`city:`, `for:`,
        // `in:`, `onExit:`, etc.). Must precede keyword matching so contextual
        // labels like `for:` and `in:` highlight as labels rather than keywords.
        var ARGUMENT_LABEL = {
            className: "attr",
            begin: /(?<!\.)\b[a-z][A-Za-z0-9_]*(?=:(?!:))/,
            relevance: 0,
        };

        // Leading-dot enum cases (`.ok`, `.err`, `.nfc`, `.noFlight`, ...).
        var ENUM_CASE = {
            className: "symbol",
            begin: /(?<![A-Za-z0-9_)\]"?!.])\.[a-z][A-Za-z0-9_]*\b/,
            relevance: 0,
        };

        // Member access (`.copy`, `.count`, `.print`, `.for`) so member names
        // are not mis-highlighted as keywords or prelude built-ins.
        var MEMBER_ACCESS = {
            begin: /(?<=[A-Za-z0-9_)\]"?!])\.[a-z_][A-Za-z0-9_]*\b/,
            relevance: 0,
        };

        // Function declarations (`func name(...)`, `func name<T>(...)`).
        var FUNC_DECL = {
            beginKeywords: "func",
            end: /[(<{\n]/,
            excludeEnd: true,
            contains: [
                hljs.inherit(hljs.TITLE_MODE, {
                    begin: /[A-Za-z_][A-Za-z0-9_]*/,
                }),
            ],
        };

        // Escape sequences inside standard and raw strings.
        var ESCAPE_STD = {
            begin: /\\(?:["'\\nrt0]|u\{[0-9a-fA-F]{1,8}\}|.)/,
            relevance: 0,
        };
        var ESCAPE_RAW1 = {
            begin: /\\#(?:["'\\nrt0]|u\{[0-9a-fA-F]{1,8}\})/,
            relevance: 0,
        };
        var ESCAPE_RAW2 = {
            begin: /\\##(?:["'\\nrt0]|u\{[0-9a-fA-F]{1,8}\})/,
            relevance: 0,
        };

        // Balanced nested parentheses inside string interpolation expressions
        // such as `"total: \(quote(for: paris))"`.
        var INTERP_PARENS = {
            begin: /\(/,
            end: /\)/,
            keywords: KEYWORDS,
            contains: [],
        };

        var INTERP_FIELD = {
            className: "subst",
            begin: /\{/,
            end: /\}/,
            keywords: KEYWORDS,
            contains: [],
        };

        var FIELD_ESCAPE = { className: "escape", begin: /\{\{|\}\}/ };

        var INTERP_STD = {
            className: "subst",
            begin: /\\\(/,
            end: /\)/,
            keywords: KEYWORDS,
            contains: [],
        };

        var INTERP_RAW1 = {
            className: "subst",
            begin: /\\#\(/,
            end: /\)/,
            keywords: KEYWORDS,
            contains: [],
        };

        var INTERP_RAW2 = {
            className: "subst",
            begin: /\\##\(/,
            end: /\)/,
            keywords: KEYWORDS,
            contains: [],
        };

        // String literals (ordered longest-delimiter first).
        var STRING = {
            className: "string",
            variants: [
                {
                    begin: /##"""/,
                    end: /"""##/,
                    contains: [INTERP_RAW2, ESCAPE_RAW2],
                },
                {
                    begin: /#"""/,
                    end: /"""#/,
                    contains: [INTERP_RAW1, ESCAPE_RAW1],
                },
                {
                    begin: /\bf"""/,
                    end: /"""/,
                    contains: [ESCAPE_STD, FIELD_ESCAPE, INTERP_FIELD],
                },
                {
                    begin: /"""/,
                    end: /"""/,
                    contains: [INTERP_STD, ESCAPE_STD],
                },
                {
                    begin: /##"/,
                    end: /"##/,
                    illegal: /\n/,
                    contains: [INTERP_RAW2, ESCAPE_RAW2],
                },
                {
                    begin: /#"/,
                    end: /"#/,
                    illegal: /\n/,
                    contains: [INTERP_RAW1, ESCAPE_RAW1],
                },
                {
                    begin: /\bf"/,
                    end: /"/,
                    illegal: /\n/,
                    contains: [ESCAPE_STD, FIELD_ESCAPE, INTERP_FIELD],
                },
                {
                    begin: /"/,
                    end: /"/,
                    illegal: /\n/,
                    contains: [INTERP_STD, ESCAPE_STD],
                },
            ],
        };

        var INTERP_INNER = [
            INTERP_PARENS,
            STRING,
            NUMBER,
            ATTRIBUTE_OR_DIRECTIVE,
            CONTEXTUAL_KEYWORD,
            TYPE_NAME,
            ARGUMENT_LABEL,
            ENUM_CASE,
            MEMBER_ACCESS,
        ];
        INTERP_PARENS.contains = INTERP_INNER;
        INTERP_STD.contains = INTERP_INNER;
        INTERP_FIELD.contains = [INTERP_FIELD].concat(INTERP_INNER);
        INTERP_RAW1.contains = INTERP_INNER;
        INTERP_RAW2.contains = INTERP_INNER;

        return {
            name: "Finch",
            aliases: ["finch"],
            keywords: KEYWORDS,
            contains: [
                DOC_COMMENT,
                LINE_COMMENT,
                BLOCK_COMMENT,
                STRING,
                NUMBER,
                ATTRIBUTE_OR_DIRECTIVE,
                FUNC_DECL,
                CONTEXTUAL_KEYWORD,
                TYPE_NAME,
                ARGUMENT_LABEL,
                ENUM_CASE,
                MEMBER_ACCESS,
            ],
        };
    }

    function registerAndHighlight() {
        var root = typeof window !== "undefined" ? window : globalThis;
        var hljs = root && root.hljs;
        if (!hljs || typeof hljs.registerLanguage !== "function") {
            return;
        }

        if (typeof hljs.getLanguage !== "function" || !hljs.getLanguage("finch")) {
            hljs.registerLanguage("finch", finchLanguage);
        }

        if (typeof document === "undefined") {
            return;
        }

        // Rust-book-style hidden doctest lines: optional leading spaces/tabs
        // followed by `#` alone or `# ` / `#\t`. Never matches Finch
        // directives (`#if`, `#elseif`, `#else`, `#endif`, `#expect(...)`) or
        // raw string literals (`#"..."#`, `##"..."##`).
        var HIDDEN_DOCTEST_LINE = /^[ \t]*#(?:[ \t].*)?$/;

        function isFinchCodeBlock(block) {
            if (!block || !block.classList) {
                return false;
            }
            if (block.classList.contains("language-finch")) {
                return true;
            }
            var classes = (block.className || "").split(/\s+/);
            for (var i = 0; i < classes.length; i++) {
                if (classes[i].indexOf("language-finch,") === 0) {
                    return true;
                }
            }
            return false;
        }

        function normalizeFinchClasses(block) {
            var classes = (block.className || "").split(/\s+/);
            var changed = false;
            for (var i = 0; i < classes.length; i++) {
                var token = classes[i];
                if (token.indexOf("language-finch,") === 0) {
                    block.classList.remove(token);
                    block.classList.add("language-finch");
                    var modifiers = token.slice("language-finch,".length).split(",");
                    for (var j = 0; j < modifiers.length; j++) {
                        var mod = modifiers[j].trim();
                        if (mod) {
                            block.classList.add(mod);
                        }
                    }
                    changed = true;
                }
            }
            if (changed) {
                block.classList.add("language-finch");
            }
        }

        function stripHiddenDoctestLines(block) {
            var raw = block.textContent;
            if (typeof raw !== "string" || raw.indexOf("#") === -1) {
                return;
            }
            var lines = raw.split(/\r?\n/);
            var kept = [];
            var stripped = false;
            for (var i = 0; i < lines.length; i++) {
                if (HIDDEN_DOCTEST_LINE.test(lines[i])) {
                    stripped = true;
                } else {
                    kept.push(lines[i]);
                }
            }
            if (stripped) {
                block.textContent = kept.join("\n");
            }
        }

        var highlightAll = function () {
            var candidates = document.querySelectorAll(
                'code[class*="language-finch"]'
            );
            for (var i = 0; i < candidates.length; i++) {
                var block = candidates[i];
                if (!isFinchCodeBlock(block)) {
                    continue;
                }
                if (
                    block.parentElement &&
                    block.parentElement.classList &&
                    block.parentElement.classList.contains("header")
                ) {
                    continue;
                }
                if (block.classList && block.classList.contains("editable")) {
                    continue;
                }
                if (block.dataset && block.dataset.finchHighlighted === "true") {
                    continue;
                }

                normalizeFinchClasses(block);
                stripHiddenDoctestLines(block);

                if (typeof hljs.highlightElement === "function") {
                    if (block.dataset) {
                        delete block.dataset.highlighted;
                    }
                    hljs.highlightElement(block);
                } else if (typeof hljs.highlightBlock === "function") {
                    hljs.highlightBlock(block);
                }

                if (block.classList) {
                    block.classList.add("hljs");
                }
                if (block.dataset) {
                    block.dataset.finchHighlighted = "true";
                }
            }
        };

        // Highlight any blocks already in the DOM (e.g., after book.js ran).
        highlightAll();

        // Also catch blocks if this script ever executes before DOM parsing completes.
        if (document.readyState === "loading") {
            document.addEventListener("DOMContentLoaded", highlightAll, {
                once: true,
            });
        }
    }

    registerAndHighlight();
})();
