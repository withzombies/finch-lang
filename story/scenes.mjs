/*
 * The titles and short introductions are narration. Quoted text comes from
 * the records at build time. A string selects an exact passage, a number
 * selects a paragraph, and no selector means the entire message.
 */
export const chapters = [
  { id: "gemini", name: "The spark", source: "Gemini", setting: "Gemini on the web", icon: "spark" },
  { id: "astra", name: "Designing Finch", source: "Astra", setting: "Astra", icon: "book" },
  { id: "swarm", name: "The swarm", source: "Gemini", setting: "Gemini in Antigravity", icon: "swarm" }
];

export const scenes = [
  {
    record: "web-1",
    milestone: "First prompt",
    title: "The first question",
    intro: "I was looking for a language I could use. I thought someone might have built it already.",
    answer: 0
  },
  {
    record: "web-2",
    title: "What if any call could wait?",
    intro: "I wanted to wait for data without having to mark every function up the chain as async.",
    answer: "In a language with a green-threaded runtime (like Go, Crystal, or Inko), **every normal function call is already an implicit `await`**."
  },
  {
    record: "web-6",
    title: "How hard could it be?",
    intro: "Six exchanges in, I’d gone from asking what existed to asking why something didn’t.",
    answer: "**The engineering bill is massive.** Combining a native compiler, a production-grade GC or ARC, a preemptive green-thread scheduler, and a rich trait/ADT type system is a multi-year, multi-million-dollar effort."
  },
  {
    record: "web-25",
    title: "Six words for parallelism",
    intro: "Two lookups could start together. This early sketch still had `try` and `throws`.",
    asked: "web-24",
    context: ["par let profile = try fetchProfile(userId)", "par let orders  = try fetchOrders(userId)"],
    answer: 0
  },
  {
    record: "web-31",
    title: "Why not ARC?",
    intro: "A tracing collector would have to find live references on thousands of small stacks. So I asked about counting references instead.",
    asked: "web-30",
    context: "Stopping the world to scan 100,000 parked stacks kills tail latency.",
    answer: "You never have to stop green threads, emit GC stack maps, or write concurrent stack scanners."
  },
  {
    record: "web-37",
    title: "Two objects keeping each other alive",
    intro: "A holds B and B holds A. Both counts stay at one. Gemini proposed a way to find that cycle.",
    asked: "web-36",
    context: "you can run a lightweight **trial-deletion cycle collector** (the Bacon-Rajan algorithm, used in Nim's ORC and PHP).",
    followup: true,
    answer: 0
  },
  {
    record: "web-39",
    title: "Which values could form a cycle?",
    intro: "Gemini also proposed skipping the collector when a cycle is impossible.",
    asked: "web-36",
    context: "**Static acyclicity filtering:** At compile time, the compiler inspects every type's fields.",
    followup: true,
    answer: 0
  },
  {
    record: "web-60",
    title: "A handoff, please",
    intro: "By question 60 we’d talked through memory, errors and even how a sleeping task wakes up. I wanted to take that work with me.",
    answer: "This document defines the architecture, invariants, and rationale for a **native-compiled, memory-safe, data-race-free programming language** targeting the sweet spot between Go and Rust."
  },
  {
    record: "web-61",
    title: "By the way, call it Finch",
    intro: "The design had a runtime and a memory model before it had a name. Keep an eye on that file extension.",
    answer: 1
  },
  {
    record: "web-62",
    title: "A runtime in Rust",
    intro: "The language needed a scheduler, memory management and a way to call native code. We’d been sketching those pieces in C.",
    answer: 0
  },
  {
    record: "web-65",
    title: "Can we borrow Rust’s libraries?",
    intro: "Rust and Finch don’t share a stable binary interface. Gemini sketched a wrapper that could translate calls between them.",
    answer: "A small Rust proc-macro crate (`finch-bindgen`) generates both `extern \"C\"` shims and a Finch `.meta` file during `cargo build`:"
  },
  {
    record: "start",
    milestone: "Astra handoff",
    title: "From chat to a repository",
    intro: "I opened Astra with a rough design. This is the first prompt with a timestamp, so the project clock starts here.",
    prompt: "/init Finch will be an M:N colorless, reference counted, memory and data race safe, and ergonomic language that interops with rust.",
    update: 1, answer: "`AGENTS.md` now records the language goals and the first compiler milestone."
  },
  {
    record: "book",
    title: "A book before a compiler",
    intro: "I took the Gemini conversation to Astra. We’d use the book as a place to make decisions before writing the compiler.",
    answer: 0
  },
  {
    record: "details",
    title: "Ten more chapters",
    intro: "The first draft had missed some of the hardest parts, including how Finch would manage memory and call other languages.",
    prompt: "It's okay to be technical the book is just a way for us to iterate on the technical design before we implement it.",
    answer: 0
  },
  {
    feature: "values", checkpoint: true,
    title: "One way to do things",
    intro: "This was my first long list of decisions. It covered argument labels, optionals, traits and how copying should work.",
    answer: "Struct value semantics, class identity semantics, `let` and `var`."
  },
  {
    feature: "errors",
    title: "What happens on failure?",
    intro: "I liked Swift’s syntax, but I was on the fence about exceptions.",
    answer: 0
  },
  {
    feature: "result",
    title: "The longer spelling wins",
    intro: "I’d asked for a shorter way to write a return type. Seeing the options changed my mind.",
    answer: ["`Result<T, E>` is the only result notation.","Postfix `?` propagates errors."]
  },
  {
    feature: "cancel",
    title: "Three words on failure",
    intro: "Two lookups start together. If one fails, how long should we keep the other running?",
    answer: 0
  },
  {
    feature: "send",
    title: "Sharing needs a proof",
    intro: "ARC tracks lifetime. `Send` answers a separate question. Can two tasks safely use the same value?",
    answer: "I’ll update the book with the settled choices and work through two details that affect the rest of the design."
  },
  {
    feature: "copy",
    title: "Keep the original",
    intro: "I wanted to change one field without rewriting the entire value.",
    answer: 0
  },
  {
    feature: "cursors",
    title: "Who moves the cursor?",
    intro: "Astra preferred keeping the iterator’s position separate. I wanted a cursor that could remember where it was.",
    answer: 0
  },
  {
    record: "extension",
    title: "One missing vowel",
    intro: "Remember Gemini’s `.fnch` files? The name stuck. The spelling got a small upgrade.",
    answer: 0
  },
  {
    feature: "resources",
    title: "Who closes the file?",
    intro: "Two variables can refer to the same open file. I wanted the last reference to determine its lifetime.",
    answer: 0
  },
  {
    feature: "weak",
    title: "Let the parent go",
    intro: "A parent and child could keep each other alive forever. A weak link back to the parent could break that cycle.",
    answer: 0
  },
  {
    feature: "closures",
    title: "Could the compiler tell?",
    intro: "A library may keep a closure after the call returns. Astra proposed marking that in the function signature.",
    answer: 0
  },
  {
    feature: "wrappers",
    title: "One less keyword",
    intro: "A user ID and an order ID might both contain an integer. I still wanted the compiler to tell them apart.",
    answer: "Removed `newtype` from the language design. Ordinary structs cover the pattern."
  },
  {
    feature: "associated",
    title: "I like D",
    intro: "A was a compact trait header. D spelled out what the cursor produces with a new keyword.",
    answer: "Settled on `associatedtype`."
  },
  {
    feature: "actors",
    title: "An actor without a keyword",
    intro: "Astra offered a choice. We could send an actor a message, or send it the operation to perform.",
    answer: 0
  },
  {
    feature: "init",
    title: "A constructor you don’t write",
    intro: "A bare `pub init` looked unfinished. I asked for more options, then turned down an attribute too.",
    answer: 0
  },
  {
    feature: "json",
    title: "What if a key is missing?",
    intro: "We wanted strict decoding. The tricky case was a field whose declaration already supplied a default.",
    answer: ["Missing fields use declared defaults."]
  },
  {
    feature: "atomic", checkpoint: true,
    title: "Add four. Get what back?",
    intro: "Astra tried the same counter in Go, Rust and Swift. None of the three returned the same thing.",
    answer: 0
  },
  {
    feature: "atomic", revised: true,
    title: "Actually, I’m not so sure",
    intro: "One turn later I reopened the decision. Now `add` returns the new value and `fetchAdd` returns the old one.",
    answer: 0
  },
  {
    feature: "parmap", checkpoint: true,
    title: "Why wait for A?",
    intro: "Four jobs start in order. B finishes first and A finishes last. Astra recommended keeping the original order.",
    answer: 0
  },
  {
    record: "patterns",
    title: "Put the rules to work",
    intro: "We’d tried the design against 74 programming patterns. Now we needed to check that the examples still agreed.",
    prompt: "Great now we can rewrite the patterns section with all the decisions.",
    answer: 0
  },
  {
    feature: "timeout",
    title: "The timer lost the race",
    intro: "The deadline passes, but the timer is late. Should a result that’s already waiting be thrown away?",
    answer: "Settled on **Option A — first published outcome wins**."
  },
  {
    record: "commit",
    checkpoint: true,
    title: "The first commit",
    intro: "The book now covered 74 patterns in 50 chapters. Our first commit had the design, a plan and the bird logo.",
    answer: [0, 2]
  },
  {
    record: "plan",
    title: "Back to Gemini",
    intro: "I opened Antigravity with the book in the repository. The first target was a native program on Apple silicon.",
    prompt: [0, 1], answer: "I read the core Finch introduction, summary, compiler overview, design decisions, and the first part of the implementation plan."
  },
  {
    record: "continue",
    title: "Carbon plans. Neon builds.",
    intro: "I kept the planning pass separate. Once the plan was ready, I could send pieces of it to workers in parallel.",
    update: 2,
    answer: "This session is currently set to **Gemini 4 Carbon**. When starting `/swarm`, switch the model to **Gemini 4 Neon** (or specify Neon workers in your `/swarm` prompt so the coordinator pins every spawned worker with `model: \"Gemini 4 Neon\"`)."
  },
  {
    record: "brief",
    title: "A prompt for a prompt",
    intro: "I approved the plan. Then I asked Gemini to write the instructions for its own team.",
    answer: "Fan out many parallel Neon workers across Waves 0–4 from implementation_plan.md using `workspace: \"share\"` for parallel crate/module authors and `workspace: \"inherit\"` for independent TDD/verifier agents."
  },
  {
    record: "launch",
    milestone: "Swarm launch",
    title: "The swarm goes live",
    intro: "I sent the brief back as a `/swarm` command. One agent started building, another checked its work, and a third watched for stalls.",
    prompt: "/swarm Execute the approved Finch compiler, runtime, standard library, Rust interop bridge, and examples plan",
    answer: 0
  },
  {
    record: "goal",
    title: "Eight at once",
    intro: "One more instruction. Six agents split the compiler and runtime between them. Two others reviewed the work.",
    update: 3, answer: "Wave 1 is now running in parallel across 8 Gemini 4 Neon workers:",
    workers: ["syntax", "mir-core", "bindgen", "verifier-fe", "rt-memory", "rt-sched", "rt-sync", "verifier-rt"]
  },
  {
    record: "goal",
    title: "Inside the build",
    intro: "No new prompt for the next three hours. While the tests ran, the agents found a shutdown deadlock, fixed it and ran the examples.",
    timeline: [
      { update: 7, label: "The runtime comes together", quote: "Wave 1 is 100% merged and verified on `main` at `aacdcc9`" },
      { update: 9, label: "A working compiler backend", quote: "Wave 2 (`finch-sema` and `finch-codegen`) is merged on `main` at `52af323` with 353/353 tests passing." },
      { update: 15, label: "The first examples run", quote: "`examples-core` finished writing all 5 core examples (`hello_42` and `actor_and_locks` already pass standalone native execution)" },
      { update: 17, label: "Nine fixes land", quote: "`architect` landed all 9 fixes on `main` (`1b82247`)" },
      { update: 19, label: "The final report", quote: "all 9 standalone Mach-O arm64 example programs (`examples/`) are implemented, merged onto `main` (`3861e83`), and verified across all four quality gates" }
    ]
  },
  {
    title: "A working compiler",
    record: "goal", update: 19, demo: true,
    milestone: "Compiler",
    intro: "Gemini reported 531 passing tests and nine standalone Mac programs. Here are two of them, with output recorded from a native run."
  },
  {
    record: "project",
    title: "One tool for a whole project",
    prompt: "We should build a `finch` executable also, which acts like a `cargo`. It should build a finch project, run the tests, format the source code, etc.",
    answer: "I've fanned out two more parallel Gemini 4 Neon workers (`finch-fmt` and `finch-pkg`) to build the Cargo-style **`finch`** executable",
    result: "Project tool", artifact: "terminal",
    outcome: "The new `finch` command could create, build, run, test and format a project. The compiler stayed available as `finchc`.",
    commit: "00e21a7", landed: 68323
  },
  {
    record: "reader",
    title: "One book for readers",
    answer: "Both books are now unified into a single 28-chapter book — **The Finch Programming Language**",
    result: "New guide", artifact: "guide",
    outcome: "The tutorials and library reference now lived together. The original design book became a historical archive.",
    commit: "d3892f1", landed: 70265
  },
  {
    record: "bridge", screenshot: true,
    title: "RustRover lost an import",
    prompt: "the LSP or rustrover doesn't know how to handle rust bridge imports",
    answer: "Found the root cause of the RustRover squiggles and dispatched both fixes right now",
    result: "Rust bridge fix", artifact: "bug",
    outcome: "RustRover used one slash after `file:`. The language server learned that spelling and found the crate in `finch.toml`.",
    commit: "e4ae4a1", landed: 72147
  },
  {
    record: "editor",
    screenshot: true,
    title: "Those red squiggles were wrong",
    answer: 0,
    result: "Editor fix", artifact: "bug",
    outcome: "The language server was mixing separate examples into one program. It learned to check standalone files in isolation.",
    commit: "6a7f0a3", landed: 77045
  },
  {
    record: "mocks",
    title: "Check the real code",
    answer: "Good catch — there are **two distinct things** going on in `finch-rt`: genuine tool boundaries that Miri/CBMC physically cannot execute, and **bad fake-mock stubs** that a Wave 1 worker added in `batteries_sys/` which we are stripping out right now.",
    result: "Verification fix", artifact: "shield",
    outcome: "The team separated OS calls from the underlying HTTP and SQLite routines. Miri and Kani could then check the same routines Finch uses.",
    commit: "457ce99", landed: 87614
  },
  {
    record: "archiver",
    title: "Build something I’d use",
    answer: "I caught `@w2-live-examples` right before it wrote its first file and pivoted it to build and document **`web_archiver`** as the flagship **Part VII** book project",
    result: "New project", artifact: "folder",
    outcome: "The swarm built a Finch app that saved web pages for offline reading. Running it surfaced problems all the way down to the compiler.",
    commit: "75f117e", landed: 87564
  },
  {
    record: "linux",
    title: "A second platform",
    milestone: "Linux arm64",
    answer: "I just fanned out two parallel workers (`@linux-uring-core` and `@linux-io-docker`) to bring up **`aarch64-unknown-linux-gnu` in Colima Docker using `io_uring` across every I/O layer**",
    result: "Linux port", artifact: "chip",
    outcome: "Finch went from Mac executables to Linux arm64 binaries. The new runtime used `io_uring` for I/O, and the archiver ran on both platforms.",
    commit: "02b0ba4", landed: 89357
  },
  {
    record: "whole-site",
    title: "One page isn’t a website",
    asked: "live", context: "`domains/reserved/index.html` + 5 CSS/JS/icon assets",
    answer: "`defaultConfig()` defaulted to `maxPages: 6, maxDepth: 1` and counted CSS/JS/image sub-resources toward `maxPages`",
    result: "Crawler fix", artifact: "folder",
    outcome: "A page and five assets could exhaust the old budget. Now the crawler counts pages separately and follows links inside the starting web root.",
    commit: "3969a00", landed: 91151
  },
  {
    record: "cores",
    title: "Why only two cores?",
    checkpoint: true,
    answer: 0,
    result: "Runtime fix", artifact: "chip",
    outcome: "A burst of work kept waking the same worker. The scheduler learned to wake other idle workers and hand off work during blocking calls.",
    commit: "ee16666", landed: 92157
  },
  {
    record: "lint",
    title: "Catch it next time",
    answer: "I just spun up `@finch-lint` to build **`finch lint`** (and `finchc lint`) in a dedicated `crates/finch-lint` crate over Finch's AST + typed HIR",
    result: "New tool", artifact: "terminal",
    outcome: "`finch lint` started with nine checks, including one for sequential work inside loops.",
    commit: "02ea459", landed: 92819
  },
  {
    record: "disk",
    title: "The empty output folder",
    prompt: "it doesn't seem to be writing any files",
    answer: "`web_archiver` was running a **two-phase batch pipeline**: it buffered all 1,000 fetched pages in memory during `runStreamingCrawl` and didn't enter `persistArchive` (writing to `out/`) until request #1,000 finished",
    result: "Design change", artifact: "folder",
    outcome: "Each downloaded page could go straight to disk while the rest of the crawl continued.",
    commit: "0ddf768", landed: 94818
  },
  {
    record: "memory",
    title: "The leak was in the compiler",
    answer: "Running `/usr/bin/leaks --atExit` caught that **95.4% of `BufferHeader` allocations were never freed**",
    result: "Memory fix", artifact: "bug",
    outcome: "A three-page test exposed leaked buffers. The compiler now tracks which runtime calls borrow values and releases overwritten results.",
    commit: "669f087", landed: 96453
  },
  {
    record: "queue",
    title: "The missing piece",
    prompt: "i feel like were missing some language or stdlib feature to make the code super easy to understand for this crawler. like a streaming work queue or channel or collection iterator that we can parmap over.",
    answer: "A crawler isn't just mapping a static array — **each finished item discovers 0..N new items** that feed back into the pool",
    result: "Library design", artifact: "flow",
    outcome: "We needed a worklist. Each page could add new links while other workers were already fetching, compressing and writing files."
  },
  {
    record: "pool",
    title: "One shared budget",
    intro: "One limit for fetching, processing and saving. Gemini offered three designs.",
    asked: "worklist",
    context: "Design 2 — Intel TBB `parallel_for_each` `Feeder` / K8s `WorkQueue` (`streams.unfoldPar` / `streams.worklist`)",
    prompt: "the intel one seems best. i like how conposable it feels. does it solve all our issues?",
    answer: 0
  },
  {
    record: "yes",
    title: "Two words to start the rewrite",
    intro: "Gemini proposed fixing five unfinished features, adding the shared pool and rewriting the crawler.",
    asked: "oneTBB", context: "Want me to fan out the swarm and build all of this?",
    answer: "Wave A is underway with 3 parallel `Gemini 4 Neon` workers in disjoint shared worktrees",
    result: "New pipeline", artifact: "flow",
    outcome: "The archiver became a three-stage pipeline. Finch gained shared task pools, self-feeding worklists and parallel streams.",
    commit: "fb15899", landed: 106795
  },
  {
    record: "report", update: 2, finale: true,
    title: "Finch takes flight",
    milestone: "Field test",
    answer: 0,
    result: "Live IANA crawl", artifact: "trophy",
    outcome: "Gemini’s final run of the archiver fetched 167 resources and streamed 332 files to disk in 3.01 seconds."
  }
];


// Each cue ends at a recorded response or a Git commit. The replay skips
// quiet gaps, but the bee counter always follows the actual assignment log.
export const cues = [
  { record: "launch", at: 33858, title: "The first three bees", artifact: "terminal",
    outcome: "An architect started the workspace, a reviewer checked it, and a monitor watched for stalls." },
  { record: "goal", at: 34811, title: "Eight more workers", artifact: "chip",
    outcome: "Six workers split up the compiler and runtime. Two more checked the pieces as they came together." },
  { record: "goal", at: 46137, title: "A working Mac compiler", artifact: "trophy",
    outcome: "Without another prompt, the swarm built nine standalone programs. Gemini reported 531 passing tests." },
  { record: "vim", at: 65596, title: "Finch in Vim", artifact: "terminal",
    outcome: "Vim and Neovim gained highlighting, file detection and indentation for `.finch` files." },
  { record: "jetbrains", at: 66223, title: "RustRover and IDEA", artifact: "folder",
    outcome: "A TextMate bundle taught both editors to recognize and color Finch. A fallback file type covered installations without TextMate." },
  { record: "icons", at: 67083, title: "The bird on the tab", artifact: "file",
    outcome: "The Finch logo became a file icon in light and dark themes. A companion plugin supplied the editor integration." },
  { record: "lsp", at: 67822, title: "Live diagnostics", artifact: "terminal",
    outcome: "The language server reused the parser and type checker, so an editor could flag an alias after a `sending` transfer." },
  { record: "project" },
  { record: "stdlib", at: 68860, title: "Growing the library", artifact: "guide",
    outcome: "Special-purpose examples gave way to reusable functions. The new library pass covered 13 modules and 179 tests." },
  { record: "reader" },
  { record: "highlight", at: 71416, title: "Color in the guide", artifact: "guide",
    outcome: "Finch examples in the book gained syntax highlighting. A Linguist mapping also helped GitHub show the source." },
  { record: "bridge", correction: true },
  { record: "doctest", at: 72686, title: "Compile the book", artifact: "terminal",
    outcome: "The new doctest runner could check code in the guide so an example could break the build if it drifted." },
  { record: "proofs", at: 74186, title: "Checks for unsafe code", artifact: "shield",
    outcome: "A verification script and coverage test now flag runtime sites that lack a matching Kani harness." },
  { record: "editor", correction: true },
  { record: "library", at: 80142, title: "More batteries included", artifact: "folder",
    prompt: "I want to start some more batteries included libraries (ideally in native finch!).",
    outcome: "The library grew to cover logging, tracing, encodings, big integers, compression and more." },
  { record: "native", at: 84067, title: "Move the bits", artifact: "chip", correction:true,
    outcome: "A compiler operation replaced the library’s manual floating-point conversion. The public Finch function stayed put." },
  { record: "tls", at: 84687, title: "TLS over a byte stream", artifact: "flow",
    outcome: "The TLS layer could upgrade any transport implementing the byte interface." },
  { record: "process", at: 85117, title: "Child processes", artifact: "terminal",
    outcome: "Finch gained a process module with commands, pipelines, child handles and explicit control over exit-status errors." },
  { record: "sql", at: 85142, title: "One database interface", artifact: "terminal",
    outcome: "SQLite, PostgreSQL and MySQL could share one SQL interface. The application could swap drivers." },
  { record: "archiver" },
  { record: "mocks", correction: true },
  { record: "linux" },
  { record: "whole-site", correction: true },
  { record: "http-generic", at: 91618, title: "A shorter HTTP client", artifact: "flow", correction:true,
    outcome: "A named factory bundled headers, retries and the native HTTP transport behind one call." },
  { record: "cores", correction: true },
  { record: "lint" },
  { record: "disk", correction: true },
  { record: "memory", correction: true },
  { record: "nesting", at: 97030, title: "Flatten the crawler", artifact: "flow", correction: true,
    outcome: "The team simplified the example with `par let` and added a lint check for deeply nested code." },
  { record: "yes" },
  { record: "report", at: 107103 },
  { record: "walkthrough", at: 116095, title: "The crawler reshapes Finch", artifact: "flow", correction:true,
    outcome: "A review of the crawler led to four more modules, fallible streams and fixes to code generation." },
  { record: "showcase", at: 117782, title: "Back to the examples", artifact: "guide",
    outcome: "Three workers rewrote the archiver, the examples and the guide. Gemini reported all 269 code blocks passing across 40 chapters." }
];
