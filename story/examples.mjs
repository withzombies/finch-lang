// These are real, versioned passages. The captions are editorial. A "before"
// panel is the code in question, not part of Ryan's original message.
export const examplesByRecord = {};
function show(records,title,when,...panels) {
  for (const id of records.split(" ")) {
    examplesByRecord[id]={title,when,panels:panels.map(([id,label,note])=>({id,label,note}))};
  }
}
const transferring=[
  ["send","The parameter","`sending` asks the caller to give up a box and every alias to that box."],
  ["alias","Rejected","After `consume(first)`, the sender can’t read `alias.value`. This is the invalid program from the language server test."],
  ["no-alias","Accepted","Return the result of the call. Neither binding is used after transfer."]
];
show("web-17 web-18 web-19 a-13","What sending came to mean","later",...transferring);
show("audit","What can the first task still read?","reference",
  ["shared-trip","Share","Both calls can read the same `Trip`. Finch derives `Send` because its fields are a `String` and an `Int`."],
  ["send","Hand off","The parameter `sending Box` asks for an exclusive transfer."],
  ["alias","Rejected","Giving away `first` also invalidates `alias`. Reading it on the last line is an error."]);
show("lsp","An error the editor could now catch","after",transferring[1],transferring[0],transferring[2]);
show("web-65 web-66","How the Rust import eventually worked","later",
  ["export","Select exports","The manifest gives `rust_stats` a Finch name, `stats`. Only the listed operations cross the bridge."],
  ["rust","Rust","The original Rust function takes three signed integers and computes `10 + 4 × 2 + 8 × 3`."],
  ["interop","Finch","The generated C ABI wrapper makes `weighted_sum` callable as `weightedSum`. Finch also gets an opaque handle for the accumulator."]);
show("stdlib","What was ping doing in a library?","before",
  ["ping","Before","The first public helper hard-coded a ping packet and returned a single byte. It read like a socket test."],
  ["line","After","The caller supplies the line. The library handles its terminator, writes the payload and returns the reply."]);
show("seamless","How the book explained imports","before",
  ["layers","Three layers","The old reference separated built-in modules from modules written in Finch."],
  ["unified","One library","The revised guide distinguishes what’s in the prelude from what needs an import."]);
show("library","Two imports that stood out","before",
  ["old-codecs","Earlier guide","These were the two imports at the top of the codecs chapter. The capital letters looked out of place next to `io` and `sync`."],
  ["new-codecs","Revised guide","The public reference now pairs lowercase `json` with the common `codec` traits. The demonstration format `Tiny` left the public library."]);
show("a-110 a-112 a-115","How this looks in the guide","later",
  ["server-config","ServerConfig","The trait list requests synthesis. Both `port` and `debugMode` have defaults, so a JSON record can omit them. It still has to supply `host`."]);
show("native","Turning a float into its bits","before",
  ["float","Before","The bytes library tested a number against itself to spot NaN. It took a reciprocal to distinguish positive and negative zero."],
  ["float-bits","After","Finch keeps the small public API. Two built-in operations handle the representation."],
  ["float-mir","Compiler","The Rust compiler lowers `toBits()` to a single `FloatToBits` operation in the intermediate representation."]);
show("sql","One contract, several backends","after",
  ["sql","SqlExecutor","A generic caller can issue queries through a common trait. Individual drivers supply their SQL dialect and execution behavior."]);
show("transport","The layer underneath a query","after",
  ["transport","WireTransport","A driver can ask for bytes through three operations. A test transport, a proxy and a socket can supply different implementations."],
  ["upgrade","WireUpgrader","A separate operation can transform a connection that’s already running."]);
show("tls","TLS over a replaceable byte stream","after",
  ["tls","TLS adapter","Read, write and close come from the supplied transport. The TLS layer uses those operations without requiring a concrete socket."],
  ["upgrade","Database driver","A SQL wire protocol can negotiate an upgrade partway through a connection."]);
show("process","What counts as success?","after",
  ["command","Two calls","`run` returns process output even for a nonzero exit. `runChecked` turns that exit status into an error."]);
show("mocks","What the verification build was running","before",
  ["fake","Before","The conditional implementation invented response headers. A passing check here told us little about a real HTTP exchange."],
  ["boundary","After","The unsupported operating system call now returns an explicit error. Shared code outside the call can be checked independently."]);
show("real","Two lookups for the same name","after",
  ["dns","DNS racer","Both resolver requests start with `par let`. Compare this with the syntax Gemini sketched for two dashboard lookups."]);
show("archiver","The first runnable archiver","after",
  ["live","The entry point","The application supplies its HTTP client, filesystem, database, logger and tracer. Tests can substitute their own implementations."],
  ["limits","Initial defaults","A small sample was enough for the first run. The page budget would soon turn into a bug."]);
show("linux platform","One scheduler, two ways to wait","after",
  ["reactor","Operating systems","A compile-time selection gives the scheduler the same `OsPoller` name on macOS and Linux. The implementations use different kernel interfaces."]);
show("live","The settings behind the field test","before",
  ["limits","Defaults","The original example stopped after six resources and one level of links."],
  ["budget","The counter","Every accepted URL increased `scheduled`. Five assets could take every remaining slot after the first HTML page."]);
show("whole-site","A stylesheet used to cost a page","before",
  ["budget","Before","One counter covered HTML, scripts, stylesheets and images. It only took six URLs to stop the example."],
  ["assets","After","Only a non-asset consumes the page budget. Repeated URLs still go through the same deduplication check."],
  ["raised","Defaults","The page limit rose to 1,000, with a separate depth limit of 64. Zero concurrency selects unbounded scheduling here."]);
show("no-cap","The default concurrency setting","before",
  ["limits","Four","The first example supplied a fixed concurrency limit."],
  ["raised","Unbounded","The changed configuration uses `0` for unbounded concurrency. The separate HTML page budget still applies."]);
show("http-generic","The same client in one line","after",
  ["simple","New call","Header injection and retries moved into a named factory. The archiver only needs to supply its user agent."],
  ["factory","Library default","The earlier three attempts and 150 ms delay became defaults the library can reuse."],
  ["http","Original code","This was the full return type and construction in the earlier project."]);
show("http-guide","Find the mock inside the wrappers","before",
  ["mock","Book example","Follow `inner: mock`. The request goes through retry and header wrappers, then reaches the mock. A 503 and a 200 explain the assertion of two calls."],
  ["middleware","Revised guide","The shared helper now takes a transport. A test can supply the mock while the live caller supplies a network implementation."]);
show("crawler-style","What made the example hard to scan","before",
  ["headers","Before","Following an HTML link required nested conditionals, two URL parses and a loop."],
  ["append","After","A helper now owns the origin check. The loop makes the policy for assets and pages visible."]);
show("cores","Where the parallelism went","before",
  ["persist","The loop","The original write phase walked the fetched items one at a time."],
  ["concurrent","Parallel writes","A task per resource exposes more work to the scheduler. The scope waits for those writes."],
  ["waking","Scheduler fix","The runtime keeps looking when a sleeping worker has already been notified. A burst can now wake different workers."]);
show("lint","A loop the project needed to catch","before",
  ["persist","Sequential","The crawler iterated by index and handled filesystem work inside the loop. This is the kind of pattern the sequential-work lint was meant to catch."],
  ["concurrent","Scoped","The rewrite gives independent writes to child tasks and joins them before leaving the scope."]);
show("throughput disk stream-speed pipeline","Why the directory stayed empty","before",
  ["blocked","Two phases","The first call has to return the entire crawl before the next line can start persisting the archive."],
  ["write","Streaming","The write happens as soon as one item finishes preparation. Other downloads can still be in flight."],
  ["timed","Measurements","Each saved resource carries separate network, CPU and disk measurements."]);
show("memory","Following a value past a call","after",
  ["arc","Compiler fix","The compiler inserts cleanup when the call returns, releasing borrowed arguments and then handling the previous value at the destination. This was one of the fixes prompted by the memory trace."]);
show("nesting","Inside a single branch","before",
  ["nested","Before","This path was already inside a loop when it acquired a permit, started a task and updated a shared collection. The unbounded path repeated much of that work."],
  ["split","First rewrite","The next version splits a wave of URLs into two halves. This removed nested task management but left a manual scheduling algorithm."],
  ["pipeline","Final rewrite","The program can describe its stages and let a shared task pool schedule them."]);
show("par-style","Hashing and gzip read the same bytes","before",
  ["stages","Sequential","Two independent calculations were written as consecutive assignments."],
  ["overlap","Parallel","Each computation starts independently. Building the result waits for both bindings."],
  ["writes","Also on disk","A raw file and its compressed copy can be written concurrently. The next two reads wait for those writes."]);
show("queue worklist-call","The left and right split","before",
  ["split","The awkward part","The program split the wave by hand, joined the two halves, then concatenated the results. A newly discovered URL didn’t fit neatly into this structure."],
  ["worklist","A worklist","A feeder lets the fetch stage add links as it works. Two more stages prepare and write the pages."],
  ["pipeline","Error handling","The later `tryParMap` version carries failures along the same pipeline."]);
show("pool oneTBB yes","One pool for a changing amount of work","before",
  ["split","Starting point","The recursion encoded a scheduling decision directly in the application."],
  ["worklist","After the rewrite","`tasks.withPool` sets a shared limit. A page can feed links back into the worklist as earlier pages reach the next stage."]);
show("report","The pipeline they shipped","after",
  ["worklist","Fetch to disk","One pool covers all three stages. Once the crawler can feed itself, the program no longer needs to split the array into halves."]);
show("walkthrough","What the code review changed","after",
  ["encode","JSON","The finished code builds a typed manifest and passes it to `json.encode` in one call."],
  ["manifest-type","Synthesis","The declaration supplies both `Encode` and `Decode` for the complete record, including its array of entries."],
  ["join","Log fields","An index loop and manual string concatenation became a `fmt.joinMapped` operation."],
  ["cli","CLI","The parser starts from a command declaration. Defaults, help and validation live beside each option."],
  ["manifest","Old encoder","The first version encoded each entry separately, then manually assembled the rest of the object."]);
show("showcase","The crawler, in its own language","after",
  ["pipeline","Final code","A worklist discovers more links. Two fallible, parallel stages prepare and write each page. The caller consumes batches of up to 50 for the database."],
  ["split","An earlier version","A hand-written divide-and-conquer loop used to do the scheduling."],
  ["encode","Manifest","The same synthesis decisions from the Astra session now handle the archive’s own metadata."]);
