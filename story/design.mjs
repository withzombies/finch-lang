// The design map follows the historical book session. Each star links to the
// proposal, Ryan's reply, and the record of what changed. Only the short
// "rule" descriptions are narration. Quoted passages are checked at build time.
const recordId = n => typeof n === "number" ? "a-" + n : n;

function star(key, name, asked, proposal, record, prompt, rule) {
  return { key, name, asked: recordId(asked), proposal, record: recordId(record), prompt, rule };
}

// Some features started with a direct instruction from Ryan.
const idea = (key, name, record, prompt, rule) => star(key,name,null,null,record,prompt,rule);

export const groups = [
  {
    name: "Everyday Finch",
    features: [
      idea("bindings","Let and var","decisions","Definitely keep let and var.",
        "Use `let` for a binding that stays put and `var` for one that can be assigned again."),
      idea("keywords","A small vocabulary","decisions","`sending` is good and i'd like to avoid adding any more keywords if we can.",
        "A new keyword had to earn its place. One-field structs covered `newtype`, and typed service calls covered actors."),
      star("classes","Classes",12,"Reference semantics, no inheritance, no implicit sharing.",
        13,"Classes definitely reference semantics and no inheritance and no sharing",
        "Class instances have identity and cannot be shared across tasks. They don’t inherit from other classes."),
      idea("values","Values and identity","decisions",
        "I want to keep the Swift struct vs class difference where struct has value semantics and class has class semantics.",
        "Copy a struct and you get a value. Copy a class reference and both names point to the same instance."),
      idea("labels","Argument labels","decisions",
        "Ideally we'd keep swift's caller side labels doTheThing(withCollection: arr) and also the ability to elide them on the definition side with _.",
        "Parameter names label a call by default. A leading `_` lets callers omit the label."),
      idea("optional","Unwrapping optionals","decisions",
        "I like the ? and I really like guard else blocks for unwrapping the optional (and shadowing the old name so we can't access it and we don't have a bunch of variables)",
        "After `guard let` succeeds, the unwrapped value takes over the optional’s name."),
      star("modules","Module boundaries",12,
        ["Whether directories correspond directly to modules.", "Whether private means module-private or file-private."],
        13,"Directories do correspond to modules\nprivate means whichever one makes it easiest and fastest to compile",
        "A directory defines a module. Declarations stay private to it unless marked `pub`."),
      star("overloads","Overloading",12,
        "Avoid it initially. Argument labels describe calls, not overload resolution.",
        13,"Function overloading is no, we can just do different argument labels.",
        "Ordered argument labels are part of the function name. Parameter types alone can’t distinguish two functions."),
      idea("suffix","The file extension","extension",0,
        "The early Gemini sketches used `.fnch`. Source files now end in `.finch`."),
      star("trailing","Trailing closures",39,
        "Adopt **option 1** and generalize multiple trailing closures across the language.",
        40,0,"Write the first trailing block without a label. Label later blocks in declaration order, as in `scoped { … } onExit: { … }`."),
      star("prelude","The prelude",41,
        "I'd make `scoped` a **compiler-supported standard library function**, automatically available through Finch's prelude.",
        42,0,"Five functions are available without imports. They are `print`, `assert`, `precondition`, `scoped` and `withScope`.")
    ]
  },
  {
    name: "Types",
    features: [
      star("where","Constraints",55,"I'd support a deliberately small subset of `where`.",
        56,0,"Use inline bounds for ordinary generic parameters. Keep `where` for associated type equalities and bounds."),
      idea("impl","Implementing traits",13,"Extensions yes impl",
        "A separate `impl Trait for Type` supplies methods. This lets a local type implement a trait from another module."),
      star("closures","Escaping closures",45,
        ["**Option A — Explicit `@escaping`, like Swift**","**Option C — Allow escaping by default**","**My recommendation is A.**"],
        46,"For closures, i'd prefer not adding more syntax. If we pick C we can avoid adding more syntax. Maybe the compiler can handle making them non-escaping?",
        "Ordinary closures can be stored. The compiler infers whether they escape and checks captures used by parallel tasks."),
      idea("traits","Traits and generics","decisions",
        "To start, I would prefer only one way to do things, so the `some SpecificTrait` shorthand isn't going to work. Additionally, I know I mentioned protocols but we should refer to them as Traits everywhere.",
        "Finch uses traits and named generic parameters. The book dropped the `some` shorthand."),
      star("copy","Updating a struct",14,
        "**My recommendation is to eliminate `mutating`, keep struct receivers immutable, and favor explicit reassignment.**",
        "copy",0,"A method can return a replacement value. `user.copy(active: true)` changes one field and keeps the rest."),
      star("copy-access","Who may copy?", "copy",
        "I've proposed that synthesized `copy` inherit constructor visibility, preventing callers from bypassing validation with something like `port.copy(value: 0)`.",
        "channels",0,"The generated `copy` method follows constructor visibility. An explicit initializer suppresses both generated operations."),
      star("defaults","Default trait methods",50,
        "Writing every database operation twice would be frustrating. This is actually a great use case for **traits with default implementations**.",
        51,0,"A trait can provide a method body. A conforming type can replace it with its own implementation."),
      star("wrappers","Distinct types",53,
        "A single-field struct already gives us everything we need for trait conformance.",
        "newtype",0,"A one-field struct can give a user ID its own type. Forwarding is explicit and there is no `newtype` keyword."),
      star("associated","Associated types",58,
        ["D. Keep declarations explicit with a more descriptive keyword","**I'd lean toward A for Finch.**"],
        59,0,"Ryan picked the fourth spelling, `associatedtype Item`. The implementation can infer the binding from its method signatures."),
      star("init","Public construction",105,
        ["A. Primary constructors","B. Struct modifier","C. Infer everything"],
        106,0,"Finch can infer a public constructor and `copy` when private fields have defaults and there’s no explicit initializer."),
      star("let-default","Immutable defaults",116,
        ["A. Fixed value","B. Constructor fallback (recommended)"],
        117,0,"For a generated constructor, the declared default supplies a missing argument. An explicit initializer treats that field as initialized.")
    ]
  },
  {
    name: "Data and errors",
    features: [
      idea("rust","Rust imports","decisions","I really want to be able to easily wrap rust crates and make them wholy or partly available as finch imports.",
        "A `finch.toml` entry exposes a Rust crate or selected exports. A generated wrapper carries typed arguments through the C ABI."),
      star("result-methods","Mapping errors",66,"I'd also like to introduce a general-purpose `mapError` method on `Result`, independent of the service design.",
        67,"We should also add those result methods","Use `mapError` to translate a service failure into a domain error without disturbing a successful value."),
      star("propagate","Chaining after a call","throw","I'd reserve `?.` exclusively for optional chaining and require parentheses for the other interpretation.",
        "result",1,"`(fetchUser()?).name` propagates a failure and then accesses a field. `user?.name` follows an optional reference."),
      star("errors","Errors as values","decisions",
        "I'm leaning toward `Result<T, E>` with postfix propagation, eliminating `try` and `catch`.",
        "throw","yes lets eliminate try and catch.",
        "Errors travel as values. `match` handles a failure, and postfix `?` propagates it."),
      star("result","Spelling a result","throw",
        "**I'm leaning toward `Report ! DbError`.** It keeps the error type explicit without nesting generic brackets.",
        "result",0,"The explicit `Result<Report, DbError>` won. There’s one spelling for success and failure, with both types visible."),
      star("encoders","Encoding data",21,
        "I actually think we can get everything you're describing **without exposing compile-time reflection at all.**",
        22,"Yes I think that works great.",
        "A value describes its fields through `Encode`. A library’s `Encoder` chooses how to write them."),
      star("never","Impossible errors",69,
        "`Never` could actually be expressed as an enum with no cases.",
        70,0,"An empty enum can’t supply an error. An infallible service factory returns `.ok(value)` in a `Result<T, Never>`."),
      star("strings","String equality",107,
        ["Option A — Exact UTF-8 equality (recommended)","Option B — Swift-style canonical equality"],
        108,0,"Exact UTF-8 bytes determine equality. Iteration counts grapheme clusters, and normalization is explicit."),
      star("derive","Opting into synthesis",111,
        ["A. Empty implementation","B. Bodyless implementation","C. Explicit placeholder","D. Swift-style declaration"],
        112,0,"Listing `Encode` or `Debug` on the type asks the compiler to generate it. A handwritten implementation can customize the behavior."),
      star("json","Missing JSON fields",114,
        ["**Option A — Require every field.** My preference.","**Option B — Allow omission for defaulted fields.**"],
        115,0,"Only a field with a declared default may be omitted. Explicit `null` needs an optional. Duplicate and unknown keys fail."),
      star("fields","Partial updates",118,
        "B. A standard library `Field<T>` enum (recommended)",
        119,0,"A handwritten decoder can tell a missing key from a value of `nil` with `Field<T>`. Static trait methods construct the decoded value.")
    ]
  },
  {
    name: "Ownership",
    features: [
      star("arc","Why ARC?","web-31","You never have to stop green threads, emit GC stack maps, or write concurrent stack scanners.",
        "start","/init Finch will be an M:N colorless, reference counted, memory and data race safe, and ergonomic language that interops with rust.",
        "Counting references avoids a tracing pass across every sleeping stack. The tradeoffs include extra work on assignment and a separate policy for cycles."),
      star("cycles","Collecting cycles","web-37",0,"details",
        "There's a lot in that gemini conversation we didn't capture like cycle handling, RC to ARC promotion (and demotion), sysmon, c/ffi, newtype protocol conformance, ergonomics around starting the greenthreads, etc.",
        "The book explored Bacon–Rajan trial deletion. Subtract the internal edges in a suspect group. A remaining outside reference can still keep the group alive."),
      star("sending","Transferring ownership","web-19","`sending` is about **transferring ownership across green threads**, not about mutability.",
        "decisions","`sending` is good and i'd like to avoid adding any more keywords if we can.",
        "A transfer gives the receiving task exclusive access. Every alias on the sending side becomes unusable."),
      star("acquire","Failed acquisition",94,"Option A — Keep `scoped` completely generic",
        95,0,"Every normal return arms cleanup, including `nil` and `.err`. The library decides how to handle a refused acquisition."),
      star("send","Sharing safely","decisions",
        "I'd infer both automatically, expose `Send` as a compiler-checked trait for generic bounds, and keep `Acyclic` an internal compiler property for now.",
        13,"For Send and Acyclic yeah lets infer both and keep Acyclic internal",
        "The compiler derives what can safely cross tasks. Generic code can require `Send`. Cycle proofs stay internal."),
      star("resources","Resource lifetimes",28,
        "**I think RC-first ownership is much more aligned with what you're trying to build with Finch.**",
        "ownership",0,"A resource can live in a reference-counted class. Ordinary assignments share its lifetime without introducing move-only types."),
      star("weak","Breaking cycles",33,
        "I'd explore **supporting `weak` exclusively on stored properties** and leaving weak closure captures out initially.",
        34,0,"A class can keep a weak link to its parent. Reading the optional yields a strong value while the parent lives."),
      star("scoped","Reliable cleanup",38,
        ["A. Finally","B. RAII","C. A standard library scoped cleanup primitive"],
        39,0,"`scoped` pairs a body with an exit action. It gives library authors a way to release a lock even during cancellation."),
      star("counts","Reference counts",90,
        "**I'd revise my recommendation to Option C, with lazy demotion for eligible buffers.**",
        91,0,"Shared buffers use atomic counts. On an exclusive mutation the runtime can switch an eligible buffer back to cheaper local counting."),
      star("exit","Safe exit actions",96,
        ["Option A — Compiler inference","Option B — Explicit trait guarantees"],
        97,0,"The compiler follows calls made by `onExit` to reject operations that could block, suspend, spawn or fail."),
      star("drop","Final cleanup",98,
        "I'd recommend **Option A, a restricted `Drop` trait for classes**.",
        99,0,"The runtime invokes `Drop` once at the last strong release for classes it can prove meet the cycle restrictions.")
    ]
  },

  {
    name: "Concurrency",
    features: [
      star("parallel","Starting two calls","web-25",0,"decisions","I'm a big fan of the `par let` syntax.",
        "Two independent calls can start together. Reading a binding waits for its result. Their enclosing scope owns both tasks."),
      idea("scheduler","Work stealing","decisions","Ideally we'd support some greenthread queue stealing if we end up blocking in a CFFI forever. I want to support M:N asap.",
        "Many green threads share a pool of OS threads. If a worker gets stuck in a foreign call, another worker can take its queued work."),
      idea("targets","Native targets","decisions","We will have only 3 supported platforms, starting with arm64 mac, then arm64 linux, then x64 linux.",
        "Start with Apple silicon, then bring up Linux on arm64 and x86-64. A shared compiler can reuse the front end across all three."),
      star("cancel","Sibling cancellation","result",
        "The remaining error-handling decision is whether `par let` with `?` cancels siblings immediately on failure or waits until the result is first read. I favor immediate cancellation.",
        "cancel",0,"A failing `par let` with `?` immediately signals its siblings to cancel, even if its result is never read."),
      star("globals","Shared state",60,
        ["Option A. Module-level synchronized handles","Option B. Explicit dependency injection"],
        61,"I like A, but also B is just inherit to the design (and how people SHOULD use it) but A shoudl be available.",
        "Prefer explicit dependencies. Process-wide bindings are limited to constants, atomics and service handles."),
      star("actors","Actor-style isolation",64,
        "**My inclination is to make closure-based services the standard library primitive.**",
        65,0,"A `Service<State>` has a single owner. Its callers submit typed closures that run on that owner’s task."),
      star("startup","Service startup",68,
        "We could require every service factory to return a `Result`.",
        69,0,"One startup contract covers both fallible and infallible factories. Starting the service can itself fail."),
      star("mutex","Updating a mutex",71,
        ["Option A. Replacement and reply tuples","Option B. Explicit update enum","Option C. Separate operations for different intentions"],
        75,0,"A mutex owns its data. `read` snapshots it, `update` returns the previous value and `withLock` can return a separate reply."),
      star("locks","Locking several values",81,
        "`sync.withLocks(a, b)` supports two mutexes.",
        82,1,"`sync.withLocks` grew to support 2–10 mutexes. A stable acquisition order avoids cycles among the locks."),
      star("suspend","Waiting inside locks",81,
        "**Allow suspension inside mutex closures universally. Provide runtime diagnostics for excessive lock duration, contention, and deadlocks.**",
        82,0,"A mutex body can suspend. The runtime diagnoses waits and deadlocks. Mandatory cleanup still must finish without parking."),
      {
        ...star("atomic","Atomic counters",119,
          ["Option A — Return the new value","Option B — Return the previous value","Option C — Return both (recommended)"],
          120,0,"The first decision gave `fetchAdd` one job. Add to the counter and return the old value."),
        revision: star("atomic","Atomic counters",120,
          "Option B is settled. `fetchAdd` returns the previous value, consistent with `Mutex.update`.",
          121,0,"Finch kept `fetchAdd` for the previous value and added `add` for the new value. Either method increments just once.")
      }
    ]
  },
  {
    name: "Streams and time",
    features: [
      idea("children","Scoped tasks","decisions","withScope is a good design, go's go routines and sending it off into the aether is a bad design.",
        "Use `withScope` for a dynamic number of children. The parent waits for them to finish before the scope ends."),
      star("scope","A scope for iteration",84,"Option A — Make Iterable scope-aware",
        85,0,"Only `for` implicitly supplies a traversal scope. A direct call to `cursor(in:)` passes it explicitly."),
      star("timeout-error","Timeout errors",135,"Option B — Typed error enum",
        136,0,"A timeout and an error from the operation are different outcomes. A typed enum keeps them distinct."),
      idea("channels","Internal channels","channels",
        "I'm also a fan of the channels being a stdlib implementation detail. Do we handle most design patterns with that channel design?",
        "The standard library can use channels internally. Application code uses scoped tasks and ordinary iteration."),
      star("cursors","Stateful iterators",18,
        ["Option C — Iterators are classes","I'd prototype **Option B** first, allowing its position type to accommodate a task-local cursor when necessary."],
        19,0,"A cursor is a class. Two bindings to one cursor advance the same position, even when the compiler removes an allocation."),
      star("buffer","Backpressure",83,
        ["Option B. Dedicated operations","Option C. Lossless by default, minimal explicit alternatives"],
        84,0,"Iteration pulls on demand. `buffer(capacity:)` waits for room. `latest()` allows a faster producer to replace a pending snapshot."),
      star("select","Choosing ready work",125,
        ["Option A — Eliminate the need for select","Option B — Library-level selection"],
        126,0,"Finch left out a dedicated `select` keyword. Existing library operations cover different kinds of selection."),
      star("parmap","Parallel results",127,
        ["Option A — Ordered only","Produces `A, B, C, D`.","Produces `B, D, C, A`.","**Option A initially.**"],
        "parmap","what it should definitely be B, D, C, A because we can start acting earlier. We're supposed to be fast and concurrent!",
        "`parMap` yields completed work immediately. A slow first item can’t hold back three ready results."),
      star("merge","Merging streams",131,
        ["One pending item per source by default.","Deliver immediately from any ready source."],
        132,"i think it should definitely be unordered by default.",
        "`streams.merge` runs all sources concurrently, bounds pending work and rotates among ready sources."),
      star("single","One shared request",133,
        ["Option A — Cancel immediately and allow replacement","Option B — Finish the shared operation","Option C — Cancel and wait for cleanup"],
        134,0,"Multiple callers can share a fetch. If the last waiter leaves, cancel the fetch and let a replacement start."),
      star("timeout","The deadline race",139,
        "**My revised recommendation is Option A.** The strongest argument is that a timeout is generally a mechanism for limiting how long we're willing to wait.",
        140,0,"The first published outcome wins. If the operation finishes before the timer actually acts, the caller gets the result.")
    ]
  }
];

// The second reading of the book revisited features that already had names.
// Preserve the earlier choice and the precise proposal that reopened it.
const byKey=new Map(groups.flatMap(g=>g.features.map(f=>[f.key,f])));
function revisit(key,from,quote,to,rule){
  const feature=byKey.get(key);
  if(!feature||feature.revision)throw Error("Unexpected feature "+key);
  feature.revision=star(key,feature.name,"review-"+from,quote,"review-"+to,0,rule);
}
revisit("parmap",2,"The new test uses four slots so it can prove exactly when a fifth item may start.",4,
  "The review kept completion order and bounded admission. Four slots made a good test. Ryan wanted a default of at least 1,024 so waiting on I/O wouldn’t waste capacity.");
revisit("sending",16,"Option A — Infer how the closure is used",17,
  "If a callback gives away one of its captures, the compiler has to know it cannot be called twice. No extra function type was needed.");
revisit("send",16,"Option C — Allow concurrent socket sharing",17,
  "A socket became a shareable handle. Cancelling one read leaves other users alone. Closing the handle affects them all.");
revisit("closures",18,"Can a stored closure be shared safely across tasks?",19,
  "A job with a constant capture and a job that mutates a local can have the same type. Look at the actual capture when it’s known. Require a guarantee if it isn’t.");
revisit("exit",20,"How strict should cleanup guarantees be?",21,
  "Application cleanup stays bounded. An audited runtime primitive such as unlocking may need its own internal synchronization.");
revisit("cycles",22,"Hidden references during exclusive transfer",23,
  "A dead cycle can still hold a live buffer. The original Gemini discussion already called for flushing relevant cycle candidates before an exclusive handoff.");
revisit("drop",25,"What happens when assignment triggers destruction?",26,
  "Store the replacement before releasing the old value. If the release runs a cleanup hook, it observes the new state.");
revisit("cursors",34,"When should a cursor close?",35,
  "Leaving the loop releases that loop’s reference. A caller who kept a separate reference can continue using the cursor within its lifetime.");
revisit("merge",36,"What happens when a merged stream fails to open?",37,
  "Deliver an opening failure as a result. Other sources can continue. The caller decides whether to stop.");
revisit("timeout",38,"Should timeouts create a new task?",39,
  "A timeout starts a cancellation scope on the calling task. A checked-out connection can stay where it is.");
revisit("actors",40,"What happens when a service shuts down before replying?",41,
  "The service could close before starting a request or disappear after starting it. Only the first outcome lets you safely assume the work never happened.");
revisit("timeout-error",42,"What should cancellation return?",43,
  "The cancellation API also uses a typed enum. It distinguishes an explicit cancellation from an error returned by the operation.");
revisit("weak",45,"Cancelled subscriptions can retain resources indefinitely",46,
  "Explicit cancellation releases the publisher’s callback immediately. Otherwise it could keep a connection checked out until the next event.");
revisit("single",46,"A stale cache entry can come back after invalidation",47,
  "Concurrent requests share a load. Invalidation starts a new generation so a late result cannot overwrite a fresh entry.");
revisit("impl",47,"Who can add initializers to another module's types?",48,
  "The defining module controls inherent implementations. A different module can’t add an unchecked initializer to bypass validation.");
revisit("optional",50,"Optional chaining",51,
  "Chaining keeps optional results optional without adding an extra layer at every step. Existing nested optionals stay intact.");
revisit("json",51,"Nested optionals in JSON",52,
  "Two different optional values can produce the same JSON null. The review proposed reporting an error instead of silently losing the distinction.");
revisit("trailing",52,"Trailing closures in control flow",53,
  "In a condition, put parentheses around the argument or the expression. The outermost brace starts the control-flow body.");
revisit("parallel",54,"A read triggers a wait wherever it occurs.",55,
  "Creating a local closure doesn’t have to wait for the child. Its first read can wait instead. Resolve a pending capture before the closure escapes or crosses tasks.");
revisit("cancel",55,"Competing failures",56,
  "A parent and a child might fail almost simultaneously. Keep the first error published to the shared failure slot and drain the remaining work.");
revisit("scoped",56,"Can `scoped` be passed around as a function?",57,
  "An indirect call is fine when the compiler can still prove cleanup safety. A helper must preserve the same guarantees as a direct call.");
revisit("children",57,"What happens when the runtime cannot start a task?",58,
  "Control admission with explicit limits. The design treated runtime exhaustion as fatal, so an ordinary spawn did not need to return an allocation error.");

// Each row is one line of Ryan’s first design brief, in source order.
// A mention may open a question long before a later answer settles it.
export const briefStars = [
  ["traits"],["values","classes"],["bindings"],["labels"],["optional"],["parallel"],
  ["errors","result"],["modules"],["children"],["actors"],["mutex"],
  ["sending","keywords","send"],["scoped"],["scheduler"],["targets"],["rust"]
];
