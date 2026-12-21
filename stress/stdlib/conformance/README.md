# Offline conformance tests

Run `python3 -I scripts/test-conformance.py` from the repository root after
building `finchc` and `finch-rt` in release mode. Use `--suite toml` to run
one suite. Tests use the checked-in data and Python's standard library.
The [runner](../../../scripts/test-conformance.py) builds a single
[Finch client](client.finch) in both modes. Each failure identifies an
upstream filename or source line. A failed batch is retried in halves
to locate the input. A batch-only failure still fails the check.

| Suite | Source | Checks per build | License |
| --- | --- | ---: | --- |
| `json` | [JSONTestSuite, test_parsing](https://github.com/nst/JSONTestSuite/tree/1ef36fa01286573e846ac449e8683f8833c5b26a/test_parsing) | 318 | [MIT](LICENSE-json) |
| `toml` | [toml-test, version 1.0 list](https://github.com/toml-lang/toml-test/blob/96fd088448ec0f4d9f061c730ed7854399c46faf/tests/files-toml-1.0.0) | 717 | [MIT](LICENSE-toml) |
| `graphemes` | [Unicode 18.0.0 GraphemeBreakTest](https://www.unicode.org/Public/18.0.0/ucd/auxiliary/GraphemeBreakTest.txt) | 853 | [Unicode-3.0](LICENSE-unicode) |
| `normalization` | [Unicode 18.0.0 NormalizationTest](https://www.unicode.org/Public/18.0.0/ucd/NormalizationTest.txt) | 100,855 | [Unicode-3.0](LICENSE-unicode) |

## What counts as a match

- **JSON** checks the complete document before decoding a particular
  type. A valid array can fail conversion to `Int` and still pass the
  grammar test. All 188 `n_` files must fail UTF-8 or syntax validation.
  Of 95 `y_` files, Finch accepts 93 and reports `duplicateKey` for the
  two named duplicate-key cases. The 35 `i_` files leave behavior to
  the implementation. The runner lists the six Finch accepts, including
  500 nested arrays. The remaining 29 must fail with the expected kind
  of error. No cases are skipped.
- **TOML** checks the type and value of every node in each of 208 valid
  documents, both on the initial parse and after writing and parsing it
  again. It ignores table order, equivalent date and time spellings and
  NaN payloads. It preserves array order and the sign of zero. Python
  3.11 and newer also parse the emitted text with `tomllib`. The other
  509 inputs must fail UTF-8 or TOML validation.
- **Graphemes** checks every cluster boundary, the total count and a
  split into a prefix and suffix. Hex encoding keeps embedded zero bytes
  and line endings intact.
- **Normalization** checks NFC, NFD, NFKC and NFKD for each of the five
  input columns on all 20,171 lines. Each input is counted once.

The upstream cases complement the [module tests](../reference/README.md).
For example, the [JSON regression](../../../stdlib/codec/codecs_tests.finch) checks an
ignored value 100,000 levels deep and the [TOML tests](../../../stdlib/toml/toml_tests.finch)
combine dotted paths, arrays and sections at the nesting limit.

## Refreshing the data

Use local checkouts of the two projects at the revisions linked above.
Put the two Unicode files and the [Unicode license](https://www.unicode.org/license.txt)
under `ucd/`, naming the license `LICENSE`. Run from the repository root.

```sh
python3 -I stress/stdlib/conformance/prepare.py \
    --json ../JSONTestSuite --toml ../toml-test --unicode ../ucd
python3 -I scripts/test-conformance.py
```

The importer preserves JSON and TOML file bytes as base64 in gzipped
JSON Lines. It includes the typed answer for each valid TOML file.
Unicode rows retain their source line number and data columns. The
importer strips comments, directives and blank lines. Check the
uncompressed content with `gzip -cd` when reviewing changes. Update the
pins and expected counts together, and review changes to the exceptions
by name before adopting a new version.
