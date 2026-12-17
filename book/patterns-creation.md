# Creating objects

Start with ordinary construction. A default argument or `copy` can
cover most variations. Introduce a factory when callers need to
supply behavior or compatible products, and a builder when a group
of choices must pass validation together. Use a singleton only when
all callers should see the same instance.

## Factory Method

Let the report workflow ask its caller for the right output writer.

```finch
trait Writer {
    func write(_ report: Report) -> Result<Void, WriteError>
}

trait WriterFactory {
    associatedtype Product: Writer

    func makeWriter() -> Result<Product, WriteError>
}

func publish<F: WriterFactory>(_ report: Report, using factory: F)
    -> Result<Void, WriteError> {
    let writer = factory.makeWriter()?
    return writer.write(report)
}
```

A file factory can fail to open its destination. In that case the
workflow returns the error without attempting a write. A test factory
can supply a recorder and check that a successful open leads to one
write. Finch infers `Product` from the declared result of `makeWriter`.
Use a [named factory](construction.md) alone when callers always use
the same construction logic.

## Abstract Factory

A theme supplies a title renderer, a body renderer and a
font. Use [associated types](traits.md#who-chooses-the-item-type) to
check that both renderers can use the same font.

```finch
trait Renderer {
    associatedtype Font
    func render(using font: Font) -> String
}

trait Theme {
    associatedtype Title: Renderer
    associatedtype Body: Renderer

    func title() -> Title
    func body() -> Body
    func font() -> Title.Font
}

func page<T: Theme>(_ theme: T) -> String
    where T.Title.Font == T.Body.Font {
    let font = theme.font()
    return theme.title().render(using: font) + theme.body().render(using: font)
}
```

Infer `Title` and `Body` from the two factory methods, then check
`font()` against `Title.Font`. The two renderers can be different types.
Accept `page` when both use `ScreenFont`. **Reject** the call when the
body requires `PrintFont`. A mixed theme can still serve other callers
because the equality belongs to `page`. This checks type identity.
Two font instances of the same type can still come from different themes.

## Builder

Let callers vary one setting at a time and validate at the end.

```finch
struct ServerConfig {
    let host: String
    let port: Port
}

struct ServerBuilder {
    let host: String
    let port: Int = 8080
}

impl ServerBuilder {
    func build() -> Result<ServerConfig, PortError> {
        let port = Port.parse(self.port)?
        return .ok(ServerConfig(host: self.host, port: port))
    }
}

let base = ServerBuilder(host: "localhost")
let admin = base.copy(port: 9090).build()
let invalid = base.copy(port: 0).build()
```

The base keeps its [default](construction.md#defaults-on-immutable-fields)
of 8080. The admin configuration contains a validated port of 9090.
The last call returns `.err(.outOfRange)`. Keeping the raw integer on
the builder allows intermediate values that a finished server cannot
accept. Put the range check in [`Port.parse`](construction.md#build-a-complete-value)
so direct calls and [decoders](decoding.md#validating-a-port) agree.

**Reject** `ServerConfig(host: "localhost", port: 0)`. A caller needs
a `Port` even when the configuration's memberwise initializer is
visible. A raw integer would let callers bypass the builder's check.

## Prototype

Start two exports from one template.

```finch
struct Export {
    let title: String
    let columns: [String]
}

let standard = Export(title: "Daily", columns: ["id", "total"])
let audit = standard.copy(title: "Audit")
let extended = audit.copy(columns: audit.columns.appending("source"))
```

The first two exports retain two columns. A field holding an open file
would still point to the same file. Use a fresh [reader](resources.md#independent-read-positions)
for a second position. Deep cloning a graph needs an explicit policy.

## Singleton

Allocate one sequence of request numbers for the process.

```finch
let sequence = Atomic(0)

pub func nextID() -> Int {
    sequence.add(1)
}
```

Store the last issued ID. Since [`add`](state.md#what-should-atomic-addition-return)
returns the new value, the first caller gets 1.
Two callers get distinct numbers even in separate scopes. Prefer
passing separate handles when each server should start at 1.
A module-level service handle also needs an explicit startup call
and a scope to supervise its owner.
