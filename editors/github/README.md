# GitHub Syntax Highlighting for Finch

## `.finch` source files, diffs, and pull requests

The repository root [`.gitattributes`](../../.gitattributes) maps `*.finch` files for [GitHub Linguist](https://github.com/github-linguist/linguist):

```gitattributes
*.finch linguist-detectable=true
*.finch linguist-language=Swift
```

Because Finch's lexical syntax (comments, strings, types, argument labels, and declaration structure) closely matches Swift, this immediately enables syntax highlighting on GitHub for:

- `.finch` source files in the repository browser
- File diffs and pull request reviews
- Repository language detection for `.finch` files

The Swift grammar colors an f-string as plain text, including its fields.

You can verify the Git attributes locally at any time:

```sh
git check-attr -a examples/travel_quote.finch stdlib/prelude.finch
```

## Fenced ` ```finch ` code blocks

- **mdBook documentation (`guide/` and `book/`):** Already has native Finch syntax highlighting via [`theme/finch-highlight.js`](../../theme/finch-highlight.js), which registers the exact 35-keyword Finch grammar with Highlight.js (excluding non-Finch words such as `async`, `await`, `try`, `catch`, `throw`, `throws`, `defer`, `mutating`, `newtype`, and `type`).
- **GitHub-rendered Markdown (`README.md`, issues, and PR comments):** GitHub renders fenced ` ```finch ` blocks using Linguist's built-in language registry rather than repository `.gitattributes`. Native ` ```finch ` highlighting on GitHub will activate once Finch's TextMate grammar ([`editors/jetbrains/finch.tmbundle/Syntaxes/Finch.tmLanguage.json`](../jetbrains/finch.tmbundle/Syntaxes/Finch.tmLanguage.json)) is upstreamed to `github-linguist/linguist` (which requires meeting Linguist's public-repository usage threshold).
