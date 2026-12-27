# RFC 0038: Let a library ask a type for its fields

**Status:** Implemented on 25 December 2026, after Ryan accepted question 86. See
[ask a type for its fields](../../guide/src/stdlib/codecs.md#ask-a-type-for-its-fields).
*Today* describes the compiler at `b752845d`, before the change. The names of an enum's
cases, question 87, are not part of it.

**Different from the text:** a type that already had a static `visitFields` of its own gets
no error. `Bird.visitFields(…)` calls the type's own, and a library that asks `T.visitFields(…)`
gets the list. This is how `encode` and `decode` already behave.

## Summary

A library that maps a struct to something else needs the names of its fields before there is a
value: a database library for `SELECT name, size FROM birds`, a form for its inputs, a
description of an API for its schema. Finch has no way to ask. `wisp_orm` finds out by decoding
the struct from made-up values, and that stops at the first enum without a default.

The compiler already writes `decode` from the list of fields. **We propose that it writes one more
function from the same list**, `Decode.visitFields`. It tells a visitor the name and the type of
each field and whether it has a default. Nobody has to add anything to a struct, and a program that
never asks does not pay.

```finch,ignore
struct Bird: Encode, Decode { let name: String; let size: Size; let age: Int = 0 }

Bird.visitFields(columns)   // field<String>("name"), field<Size>("size"), field<Int>("age")
```

## Motivation

The trick with made-up values looks like this, much shortened. The decoder says yes to everything
and writes down what it is asked for:

```finch
enum Size: Encode, Decode {
    case small
    case large
}
struct Bird: Encode, Decode { let name: String; let size: Size; let age: Int = 0 }

class Names { var all: [String] = [] }
struct Lister { let names: Names }

impl Decoder for Lister {
    func record(_ name: String) -> Result<Lister, DecodeError> { .ok(self) }
    func integer() -> Result<Int, DecodeError> { .ok(0) }
    func string() -> Result<String, DecodeError> { .ok("") }
    func optional<T: Decode>() -> Result<T?, DecodeError> { .ok(nil) }
}
impl RecordDecoder for Lister {
    func field<T: Decode>(_ name: String) -> Result<Field<T>, DecodeError> {
        self.names.all = self.names.all.appending(name)
        let value: Result<T, DecodeError> = T.decode(from: Lister(names: Names()))
        return value.map { v in Field.present(v) }
    }
    func keys() -> [String] { self.names.all }
}

func fieldsOf<T: Decode>(_ sample: (T) -> Void) -> [String] {
    let names = Names()
    let made: Result<T, DecodeError> = T.decode(from: Lister(names: names))
    if let error = made.err() { print(f"stopped: {error}") }
    return names.all
}

func main() { print(f"{fieldsOf { (bird: Bird) in }!r}") }
```

It prints:

```text
stopped: invalid value: case
["name", "size"]
```

`age` is missing. The empty text is not the name of a `Size`, so `decode` ends there. The same
happens with every type that checks what it reads, such as an e-mail address.

`wisp_orm` does this for each model. It tries six texts, then an empty list and an empty record
(`crates/wisp_orm/src/cells.finch` in the Wisps repository). If nothing fits, the author of the model writes the list by hand:

```finch,ignore
static func columns() -> Result<[String], sql.SqlError> { .ok(["id", "name", "size"]) }
```

That list can forget a field. The library then reports it when it reads the first row, not when
the program is compiled. The made-up values also reach the author's own code: a handwritten `decode` that logs or
counts does so for a bird that does not exist. (A library can still choose to call the `decode` of a
field's type to learn how it is written, and `wisp_orm` will. It then refuses every question and
makes up nothing.)

## Guide-level explanation

*This is how the guide could explain it.*

Every type that is `Decode` can tell which fields it has. Give it a visitor:

```finch,ignore
class Columns { var names: [String] = [] }

impl FieldVisitor for Columns {
    func field<T: Decode>(_ name: String, hasDefault: Bool) {
        self.names = self.names.appending(name)
    }
}

let columns = Columns()
let isRecord = Bird.visitFields(columns)   // true
// columns.names is ["name", "size", "age"]
```

The visitor learns the type as `T`, so it can ask further. `T.visitFields(…)` answers `true` for a
struct with a synthesized `decode` and calls the visitor once for each field, in the order of the
declaration. **`false` means that the type has no list to give**: a number, a text, a list, an enum, or a type
whose `decode` is written by hand. The visitor is not called then.

If you write `decode` by hand and want libraries to know the fields, write `visitFields` as well:

```finch,ignore
impl Decode for Email {
    static func decode<D: Decoder>(from decoder: D) -> Result<Email, DecodeError> { … }
}   // Email.visitFields answers false. It is one value and has no fields.

impl Decode for Period {
    static func decode<D: Decoder>(from decoder: D) -> Result<Period, DecodeError> { … }
    static func visitFields<V: FieldVisitor>(_ visitor: V) -> Bool {
        visitor.field<CivilDate>("first", hasDefault: false)
        visitor.field<CivilDate>("last", hasDefault: false)
        return true
    }
}
```

## Reference-level explanation

```finch,ignore
pub trait FieldVisitor {
    /// One field: its name in the encoded form and its declared type.
    func field<T: Decode>(_ name: String, hasDefault: Bool)
}

pub trait Decode {
    static func decode<D: Decoder>(from decoder: D) -> Result<Self, DecodeError>
    /// Call `visitor` for each field and return `true`, or return `false` if
    /// this type has no list of fields.
    static func visitFields<V: FieldVisitor>(_ visitor: V) -> Bool { false }
}
```

- **Synthesis.** Where the compiler writes `decode` for a struct, it writes `visitFields` with one
  call for each stored field. Name, order and default come from the same list as in `decode`, so the
  two cannot differ. A struct without fields returns `true` and makes no call.
- **Enums** return `false`. Their cases are not fields. See *Future possibilities*.
- **Optional fields** arrive as `T?` with `hasDefault: true` only if a default is declared. That is
  the existing rule: `null` is accepted, and omission needs `= nil`.
- **No value is made, and no default is evaluated.** The visitor gets no value of the default, because
  a default can be any expression.
- **Types that contain themselves** are safe. `struct Bird: Decode { let young: [Bird] }` has a
  finite number of types, and the compiler makes one function for each. A visitor that follows every
  type has to remember where it was, since only it knows how deep it wants to go.
- **Parallel use.** The function has no state. Several tasks can call it, each with its own visitor.
  It waits only if the visitor does.
- **Cost.** Nothing at run time for a program that does not call it: the linker removes unused
  functions since December 2026. The compiler makes the function only when something calls it for
  that type, as with every generic function. A call costs one call for each field.
- **Existing code.** A handwritten `impl Decode` compiles unchanged and answers `false`. A library
  that moves from made-up values to `visitFields` no longer finds the fields of a handwritten
  `decode`. Such a type then has to write its own `visitFields`. No model in Wisps is affected.

## Drawbacks

- `Decode` becomes the place for something that does not decode. The names are those of the encoded
  form, which is why it belongs there and not to every struct.
- A type can say something else in its handwritten `visitFields` than its `decode` reads. Nothing
  can check that.
- A library can now depend on field names more easily, so renaming a field can break more. This is
  already true for JSON and SQL.

## Rationale and alternatives

**Do nothing.** Models with a required enum keep a list by hand, and each library invents its own
made-up values.

**A trait of its own**, requested in the header: `struct Bird: Encode, Decode, Fields`. A library
could then require it, and a missing list would be an error when compiling, not a `false` at run
time. That is a real advantage. But each model gets one more word whose absence is reported from
inside a library, and a struct could be `Fields` without `Decode`, with names that no format uses.
We prefer the shorter header.

**Give the names to the decoder**, as Rust does: `decoder.record("Bird", fields: ["name", "size"])`.
It is enough for `SELECT`. It does not say the types, so a table or a schema cannot be made, and
every handwritten decoder has to change.

**Return a list of descriptions**, `[FieldInfo]` with a name and a text for the type. Simple to
print, but a text cannot be asked further. A library would compare names of types, which are not unique.

**Answer nothing instead of `false`**, as Wisps first suggested. A type with a handwritten `decode`
would look like a struct without fields, and the library would write `SELECT FROM birds`. The
answer has to be explicit.

**Reflection at run time**, as in Go or Java. It keeps the descriptions of all types in every
program and moves mistakes to run time. Finch decides these things when it compiles.

**A code generator outside the compiler.** It has to understand Finch's types and defaults again,
and its output can be old.

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Rust**, serde | [`deserialize_struct`](https://docs.rs/serde/latest/serde/trait.Deserializer.html) gets the name of the struct and its field names before it reads | The derived decoder knows the list and can pass it on. Without types it is not enough for a schema |
| **Rust**, serde-reflection | [Decodes made-up values](https://docs.rs/serde-reflection/latest/serde_reflection/) to find the fields. It finds "only one variant" of an enum at a time, and a type with checks needs sample values first | The same trick as in `wisp_orm`, with the same two weak places, in a mature library |
| **Rust**, schemars | [A second derive](https://docs.rs/schemars/latest/schemars/) beside serde's, which reads serde's attributes. The schema "should" match | Two derived lists can differ. We make both from one |
| **Kotlin** | Each serializer has a [`SerialDescriptor`](https://kotlinlang.org/api/kotlinx.serialization/kotlinx-serialization-core/kotlinx.serialization.descriptors/-serial-descriptor/) with names, the descriptors of the elements and `isElementOptional`. Handwritten ones have to supply it, and it "is not type-checked statically" | The closest to this proposal: the list belongs to the codec. We do not force handwritten codecs to have one |
| **Swift** | The synthesized `CodingKeys` are ["purposefully `private`"](https://github.com/swiftlang/swift/issues/50432). The request to list them has been open since 2018 | People need it, and work around it with an enum by hand |
| **Go** | [`reflect.Type`](https://pkg.go.dev/reflect#Type) has `NumField` and `Field(i)`, and stops the program if the type is not a struct | Useful enough that most libraries for SQL and JSON rest on it. "Not a struct" should be an answer and not a crash |
| **Python** | [`dataclasses.fields`](https://docs.python.org/3/library/dataclasses.html) takes the class, no instance needed | The same need in a language that decides at run time |

## Verification

- For every struct in the tests of the codecs, the visited names equal the keys that `Encode` writes,
  in the same order.
- A struct with a required enum, a type with checks, a generic struct, a nested struct and one that
  contains itself.
- `hasDefault` is true exactly for the fields that JSON may leave out.
- Rejected: `field` with a type that is not `Decode`, and a second `visitFields` beside a synthesized one.
- A deliberate mistake in the compiler, the last field left out, has to fail the first test.
- The size of a program that does not call it stays the same.
- `wisp_orm` without made-up values passes its tests on three databases. If it still needs
  `columns()` for a model with a synthesized `decode`, the design has failed.

## Plan

1. The trait method with its default, `FieldVisitor`, the synthesis and the tests. A section in the
   chapter on [codecs](../../guide/src/stdlib/codecs.md).
2. `wisp_orm` uses it and drops the made-up values. This is work in Wisps.

## Answered questions

- **86. A method of `Decode`, and not a trait of its own that each struct has to name?** Yes
  (Ryan, 25 December 2026). Nothing to write in a struct, and it cannot differ from `decode`. The
  price is that a type without a list is found at run time.
- **87. Should an enum also tell the names of its cases now?** Not now (Ryan, 25 December 2026). It
  needs an answer for cases with values, and no library has asked for it yet.

## Future possibilities

- **The cases of an enum**, for the choices in a form, a `CHECK` in a table or the options of a
  command.
- **Descriptions**, if Finch ever has notes on fields, such as a length or a help text.

## What was checked

- **Run on `b752845d`, macOS arm64:** the program under *Motivation* and its output. The proposed
  traits, written by hand under the name `Fields`, with a nested struct, an enum and a struct that
  contains itself. They compile and list all fields.
- **Read:** how the compiler writes `decode`
  ([records.rs](../../crates/finch-mir/src/lower_hir/records.rs)), the pages in *Prior art*, and the
  code of `wisp_orm` that makes up values.
- **Asked:** the authors of `wisp_orm`, the only user that we know of. The visitor's `T: Decode` is
  enough for the kinds of its columns, and `false` at run time is acceptable: it becomes an error at the
  first use of the model.
- **Not checked:** the time that the compiler needs for the extra functions, and the other
  libraries that could use it.
