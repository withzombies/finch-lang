// Titles for the exchanges between the original presentation landmarks.
// Keys are source identifiers. Public links to the original landmarks stay stable.
const titles = {};
function index(prefix, rows) {
  for (const line of rows.trim().split("\n")) {
    const [key,...title] = line.split(" ");
    titles[prefix+key] = title.join(" ");
  }
}
index("web-", `
3 A runtime with Swift’s feel
4 Better types for Go?
5 What else looks like Borgo?
7 When a C function blocks
8 The cost of a small stack
9 How Go pays that cost
10 Can the stack stay put?
11 Why Go moved its stacks
12 Keep pointers off the stack
13 Values without interior pointers
14 Which parts of Swift?
15 What can two tasks share?
16 Catch a race at compile time
17 Handing off a mutable value
18 Sending across a function call
19 Does sending mean constant?
20 Sharing a cache
21 A lock around a slow call
22 Could we have built it earlier?
23 Starting a green thread
24 Gemini sketches a dashboard
26 What does par compile to?
27 How a sleeping task wakes
28 A server with two jobs
29 Does an actor need syntax?
30 Counting the runtime costs
32 When counts need atomics
33 A value leaves its first task
34 Eliding redundant retains
35 A shared child in a local array
36 Gemini introduces trial deletion
38 A cycle changes owners
40 One copy of a generic function?
41 Keeping compilation fast
42 Writing down function boundaries
43 Who may implement a trait?
44 How to grow a small stack
45 A safe stack for foreign calls
46 Adding a trait after the fact
47 The layout of any Trait
48 Mutating a boxed value
49 Can this trait value travel?
50 Following every alias
51 What are we giving up?
52 The nearest existing languages
53 The first compiler roadmap
54 A header and an instruction set
55 Sketching a minimal runtime
56 How an object describes itself
57 A copy that waits for a write
58 Can every call suspend?
59 A task parks inside a lock
63 Moving the scheduler to Rust
64 Making sockets wake a task
66 Taking the bridge design along
`);
index("a-", `
5 A book we can change
12 The first list of open questions
14 Can a method change my struct?
17 What’s still undecided?
18 Iteration, reflection and copying
20 Two names for one cursor
21 How much reflection do we need?
22 A codec without reflection
24 What the book still leaves open
25 Resources and global state
26 Who owns the handle?
27 Sharing an open file
28 What does counting leave unsolved?
30 Two readers, two positions
31 Put 74 patterns on trial
32 How weak links might work
33 The observer problem
35 Leave weak captures out
36 Eight awkward patterns
37 Cleaning up after cancellation
38 Is this just try and finally?
39 A function for cleanup
40 Trailing closures in order
41 Where does scoped come from?
42 Five functions at hand
43 What does acquire mean?
44 Sharing cleanup machinery
45 Which proposals need syntax?
47 What if a connection escapes?
48 Why invalidate a live connection?
49 Let the last owner return it
50 Inside the database library
51 Default methods in traits
52 Wrappers and forwarding
53 What does a new type buy?
55 Keeping where small
56 Associated types without guesswork
58 A declaration that feels unfinished
60 A home for shared state
61 More than one application root?
62 Give the service a lifetime
63 Does Service already do this?
64 Send an operation to the owner
66 How can a service fail?
67 Translate the error at the boundary
68 Do we need a second factory?
69 The opposite of Optional
70 An error that cannot happen
71 Replacing a value under lock
72 Why return a tuple?
73 What does this Boolean mean?
74 Comparing lock APIs
75 Put a name on the outcome
76 Waiting while holding a mutex
77 Two rules for suspension
78 Locking two accounts
79 How many locks are enough?
80 Skip variadic generics
81 We still need a decision
82 Let the runtime diagnose the wait
83 A consumer falls behind
84 Make buffering explicit
85 Where a loop gets its scope
86 One cursor contract
87 Check the earlier choices
88 A chain and a merge
89 Can a shared buffer become local?
90 Back to Gemini’s array
91 Wait until the next write
92 A permit arrives during cancellation
93 Keep a committed grant
94 A failed acquisition
95 Cleanup gets the original value
96 Proving cleanup won’t wait
97 Follow the calls
98 What may run at final release?
99 A restricted Drop
100 The odd look of pub init
101 A private field in a public struct
102 Where Swift draws the line
103 Defaults for hidden fields
105 One more round of constructors
107 What does a string count?
108 Bytes for equality, clusters for people
109 How to customize serialization
110 Leave room for a handwritten codec
111 Four ways to ask for synthesis
112 Put the trait on the type
113 Trying Swift’s JSON decoder
114 Strict by default
116 Preserve the constructor’s rules
117 A default as a fallback
118 Missing, null or present?
119 A field with three states
122 Can an error type be inferred?
123 Haven’t we settled this?
124 Back to the pattern review
125 Does Finch need select?
126 Library operations instead
127 When the first job finishes last
130 Reading from many streams
131 Sources and workers
132 Bound the parallel work
133 A thousand callers, one fetch
134 The last waiter leaves
135 Two ways to time out
136 Give timeout its own case
138 What if the timer is late?
139 Comparing timeout policies
`);
index("", `
first-pass How much to build first?
gemini-link Bringing in the Gemini conversation
channels Where channels belong
init I don’t like the bare pub init
ordering Make ordering explicit
target Set a target for the first build
approval The plan I approved
vim Finch in Vim
gap-audit What did the compiler decide?
backfill Put those decisions in the book
jetbrains Next stop, RustRover
panic-lints What if the compiler panics?
icons A tiny Finch for each file
lsp From colors to understanding
stdlib Why is the library so small?
guide A new book for users
seamless One API on either side of the bridge
proof-plan Checking unsafe Rust
proofs A proof for every unsafe site
assembly How do we check assembly?
highlight Finch colors in the book
references Retire the old references
coming-from Four paths into Finch
doctest Run every example
findings What did the checks catch?
proof-log A record of the fixes
tests No unchecked Finch blocks
library Bring the batteries
batteries What ships with the language?
pages A home for the book
native Which side should do the work?
sql One API, three databases
transport Swap the transport too
tls Add TLS without changing the driver
process A child process and a shell
platform Untangling CPU and OS
real Examples that use the internet
proof-update Keep the proof record current
live Did it archive a real site?
no-cap Let the crawler run
http-generic That’s a very long type
http-guide A client you can read
crawler-style Could Finch express this better?
throughput What’s holding up the crawl?
stream-speed Why wait for every page?
pipeline Fetch, compress, write
nesting A staircase of conditionals
par-style Where did par let go?
worklist-call A better name for a queue
worklist Is crawl too specific?
oneTBB What else can we learn from TBB?
walkthrough Reading the crawler line by line
showcase Make the examples earn their place
audit Does Finch need Sync?
`);

index("readme-",`
1 Explain Finch in a README
2 Why would I pick this language?
`);
index("assets-",`
1 A bird for the book
2 The front page of the repository
3 Two kinds of type are enough
4 Put the design goals first
5 Show the syntax, too
`);
index("review-",`
1 Can we actually build this?
2 Keep the timeout, bound the work
3 A child fails during a socket read
4 Four slots or a thousand?
5 What the programmer can count on
6 Can a listener give away a socket?
7 A new use for sending?
8 A socket is still a reference
9 What’s a usable alias?
10 Doesn’t ARC do that?
11 Two names for one socket
12 So what’s the problem?
13 A closure can be copied
14 Doesn’t the count just become atomic?
15 Is there a race?
16 Show me where it breaks
17 Two decisions about sockets
18 Three jobs with the same type
19 Can this closure be shared?
20 How much work can cleanup do?
21 What an unlock is allowed to do
22 A cycle nobody can reach
23 Didn’t Gemini already solve this?
24 Put the handoff in the tests
25 Assignment can run user code
26 What does the old value see?
27 The view from two tasks
28 A single order for atomics
29 An addition that depends on timing
30 Arithmetic that can return nil
31 What if we just stop at the limit?
32 The identity of a cursor
33 One position, two references
34 Who closes the cursor?
35 A break shouldn’t kill my cursor
36 One stream fails to open
37 An error is a result too
38 Does a timeout create another task?
39 A deadline on this task
40 Did the service run the order?
41 When it’s unsafe to retry
42 Cancel one operation
43 An enum for cancellation
44 One handle can stop several jobs
45 A cancelled subscription holds a connection
46 Let go of the callback
47 A stale load finishes last
48 Who can extend a type?
49 Eight questions left
50 Is nil the same as deleting a key?
51 How many question marks?
52 Two values, one JSON null
53 Which brace starts the if?
54 When exactly does par let wait?
55 Wait at the first read
56 Parent and child both fail
57 Can I pass scoped as a function?
58 When a task can’t start
`);

export function titleFor(entry) {
  return titles[entry.id];
}
