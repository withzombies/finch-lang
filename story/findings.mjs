// The report records when a finding was written up. An earlier prompt, test,
// or inspection may be what exposed it. These labels keep that distinction.
import assert from "node:assert/strict";
export function prepareFindings(source) {
  function issue(tab,method,title,problem,fix,evidence,trace) {
    return {tab,method,title,problem,fix,evidence,trace};
  }
  const editions=[
    ["First report","proof-log",[
      issue("Two spans","Kani · counterexample","The order of two empty locations mattered",
        "Diagnostics merge source locations. Two dummy spans should always produce the same empty location. The tests used identical dummies, so neither order looked wrong.",
        "Kani supplied a dummy file ID with a real range. Checking for two dummy IDs first makes both orders return the canonical empty span.",
        "#### 1. `Span::merge`",["A = dummy 0…0","B = dummy 0…4,294,967,295","A + B → B     B + A → A","A + B → A     B + A → A"]),
      issue("Lost allocations","Miri + C ABI audit","Two allocations with nowhere to go",
        "A decoder and a string routine allocated their answers before checking whether the caller had supplied somewhere to put them. With no output pointer, both lost the allocation.",
        "Check the output pointer first. Allocate only if the caller can receive the answer. The regression tests ran under both Miri borrowing models.",
        "#### 6. Two Real Heap",["Codec result","Output pointer = null","allocate → skip write → leak","skip write → no allocation"]),
      issue("Service errors","Kani · bounds check","An error could be larger than its slot",
        "The service factory needed room for a result. The original size calculation ignored where the error started. A small test error fit and hid the problem.",
        "Size the buffer for the larger of the result and the complete error payload, including its offset. Check the calculation over symbolic sizes.",
        "#### 3. Unchecked Outcome",["State or startup error","Offset + width matters","space = result size","space ≥ offset + error size"]),
      issue("Buffer header","Miri · pointer provenance","The right address with the wrong reach",
        "In a test, a pointer came from just the header of an inline buffer. Accessing the elements after it stepped outside the field the pointer was allowed to access.",
        "Derive the pointer from the whole allocation, then cast to the header type. The trailing payload stays within reach.",
        "#### 9. Narrowed Field",["One allocation","Header beside elements","[header]   × elements","[header      elements]"]),
      issue("ARM64","Instruction checks","Could a context switch change a register?",
        "The Rust tools couldn’t execute raw assembly. A green thread still had to wake up with its original stack and registers.",
        "A decoder let the team check the emitted instructions. A hardware test filled registers with known values, switched tasks, clobbered the registers and switched back.",
        "4-Layer AArch64",["ARM64 context switch","20 register values","Save → switch → clobber","Switch back → compare all 20"])
    ]],
    ["Editor","editor",[
      issue("File boundaries","LSP tests + Kani","The red lines reached the report",
        "Separate example files defined helpers with the same name. The language server combined them into one program and objected. Compiling either file alone worked.",
        "Isolate independent scripts and test project discovery. Three new harnesses joined a 115-test language server suite.",
        "#### 15. LSP",["Two independent scripts","Both define sortedStrings","1 module → duplicate name","2 scripts → no collision"]),
      issue("Doc comments","Parser tests","Where did the field documentation go?",
        "The expression parser read past a field’s default value. While looking for the rest of the expression it consumed the documentation for the next field.",
        "The parser now keeps a following declaration’s doc comments attached to that declaration.",
        "Parser swallowing",["Default value","/// Next field","comment consumed by expression","comment stays with field"])
    ]],
    ["Runtime","mocks",[
      issue("Real code","Ryan’s review + Kani","The check took a shortcut",
        "An OS call can be outside the model checker’s reach. A test-only substitute had also removed ordinary logic that the tools could check.",
        "Keep the OS call at the boundary. Factor the production logic into smaller functions and exercise those same functions under Kani and Miri.",
        "#### 17. Eliminating",["Test path","Native path","different implementations","same production function"]),
      issue("Shared ARC","Concurrent Redis and HTTP tests","Even a constant had a race",
        "The bytes in a module-level `let` stayed constant. Every task retaining or releasing the string could still update its reference count.",
        "The compiler emits `MakeShared` for module values that need ARC. Concurrent users now reach a shared count.",
        "#### 18. Concurrent",["let HEADER = \"PING\\r\\n\"","Same bytes, two tasks","two writes to a local count","shared count before publication"]),
      issue("Guard page","Hardware guard page","A compressor outgrew the stack",
        "One compression frame needed about 190 KiB. The first green-thread stack had 64 KiB. The protected page caught the overflow during native execution.",
        "Reserve 1 MiB of virtual stack for a runtime task. Physical pages are committed as the task touches them.",
        "#### 19. Hardware",["Compression frame ≈ 190 KiB","Guard page","64 KiB → guard hit","1 MiB reserved → frame fits"]),
      issue("Linux","Kani + Linux tests","Cancellation can beat a completion",
        "An `io_uring` completion can arrive after a task has been cancelled. The runtime still has to identify the operation and manage its buffers safely.",
        "The Linux port added bounded checks for completion and cancellation, alongside ARM64 instruction checks and tests with live I/O.",
        "#### 25. `io_uring`",["Task requests I/O","Cancel ↔ completion","caller may leave first","track the outstanding operation"])
    ]],
    ["Wakeups","cores",[
      issue("Idle workers","Ryan’s CPU observation + runtime tests","One worker got the whole wake-up call",
        "During a burst of tasks, each notification picked the same idle worker. Further signals to that worker merged into one. The rest of the pool could stay asleep.",
        "Skip workers already signalled and wake another idle worker. Blocking native calls also need to tell the scheduler when to hand work off.",
        "#### 27. M:N Scheduler",["Three new tasks","Three idle workers","wake 1   wake 1   wake 1","wake 1   wake 2   wake 3"])
    ]],
    ["Lint","lint",[
      issue("Checking the checker","Verification ledger","The linter needed its own tests",
        "Runtime tests cannot tell you whether a lint warning can be suppressed by mistake. Suppression rules and rule IDs have their own invariants.",
        "The ledger added `finch-lint` as the thirteenth crate with seven harnesses for its first nine rules. These ran as smoke tests.",
        "| `finch-lint`",["Compiler + tooling","Kani harness inventory","490 harnesses across 12 crates","497 harnesses across 13 crates"])
    ]],
    ["Bytes","throughput",[
      issue("UTF-8","Profiler + verification ledger","One allocation per character",
        "A sample of the live crawl showed the decoder building tiny strings, one character at a time. The HTTP code also kept creating new connections.",
        "Native UTF-8 conversion and reusable HTTP handles cut that work. The report added coverage for the new byte conversions and handle resets.",
        "rt_string_from_utf8_array",["HTTP response","UTF-8 body","decode each character separately","convert a complete byte buffer"])
    ]],
    ["Ownership","memory",[
      issue("ARC","Leak profiling + regression tests","The compiler paid for a borrowed value",
        "Fixing string concatenation didn’t cure the leak. For some calls the compiler treated a borrowed argument as if the runtime had taken ownership. The extra claim stayed alive.",
        "Classify calls by which arguments they consume. Release overwritten destinations and check the array and UTF-8 loops for zero live allocations.",
        "ARC Borrowed Runtime Args",["Runtime call","A borrowed argument","extra retain → leaked claim","borrow → caller releases once"])
    ]],
    ["Pipelines","report",[
      issue("Ready sources","Harness review + Kani","The merge could overflow before it wrapped",
        "The merge rotates through ready sources. Its index calculation added an offset before reducing the number of sources. A very large starting index could overflow the addition.",
        "Reduce the start index first. The pipeline report lists 13 direct checks and 16 tests under each Miri model, separately from the workspace table.",
        "proof_stream_merge_rotation",["Round-robin selection","n sources, offset k","(start + k) % n","(start % n + k) % n"]),
      issue("Cursor test","Miri · both borrowing models","The bug was in the test",
        "A cursor test captured the output by shared reference in a closure. Inside the closure a raw pointer tried to write to the same output.",
        "Move the output into the closure. Both Stacked Borrows and Tree Borrows then accepted that test.",
        "lifecycle_stream_cursor",["Cursor test","Closure capture","shared capture + write","local output + write"])
    ]]
  ];
  assert.equal(editions.length,source.revisions.length);
  source.revisions.forEach((revision,i)=>{
    const [label,step,issues]=editions[i];
    const lines=revision.rows.map(j=>source.lines[j]);
    Object.assign(revision,{label,step,issues});
    for (const entry of issues) {
      entry.line=lines.findIndex(s=>s.includes(entry.evidence));
      assert.ok(entry.line>=0,revision.sha+" "+entry.evidence);
      entry.evidence=entry.evidence.replace(/^#+ /,"").replace(/[\x60*]/g,"");
    }
  });
  return source;
}
