# Local RC, atomic RC, and copy-on-write

*Design proposal from exchanges 31–35, 54–57, and 62.* ARC in Finch means
the compiler manages reference counts automatically. In the shorthand
“RC to ARC,” the second term means **atomic** reference counting. Both
modes are automatic. A Finch programmer writes `[String]` either way.

The reference implementation for concurrent tests uses atomic counts
everywhere. This chapter specifies a second implementation to compare
against it. Both must give the same ownership and isolation results.
The [language memory model](parallel.md#what-other-tasks-can-observe)
constrains observable behavior. Internal reference counts may use
weaker ordering only with a proof that publication, access and
destruction preserve those guarantees. A retain alone supplies no
application synchronization.

## A physical object, a logical owner

A local object belongs to one **task**. Its owners may include ten locals
and twenty fields in that task. It stays local when the worker changes
provided the scheduler synchronizes the handoff. A shared object admits
concurrent **count** operations. Access to its payload still follows
`Send`, isolation, and synchronization rules. Even the all-atomic
implementation must track task confinement separately if it enables
[local cycle collection](cycles.md). An atomic counter does not authorize
a collector to walk another task's payload.

| State | Legal transition | Required evidence |
| --- | --- | --- |
| Local(n) | Local(n ± 1) | This task has exclusive access to the counter. |
| Local(n) | Shared(n) | Finish graph promotion before making any new owner visible. |
| Local(n) | In transit, then Local(n) | Transfer every external owner of the local subgraph together. |
| Shared(n) | Shared(n ± 1) | Operate atomically through an owned reference. |
| Shared(1) | Local(1) | The remaining owner proves exclusive access at an eligible buffer's in-place mutation. |
| Either mode at one | Dead | Last release wins once. No retain from zero. |

A transit record owns the value until delivery. Local members are dormant
in the queue. They can only be touched after synchronized adoption by a
single task, including the task responsible for discarding an undelivered
message. Runtime queue nodes themselves require synchronization.

## Two candidate headers

On a 64-bit target the compact sketch puts a signed count at offset 0 and
an eight-byte descriptor pointer at offset 8. Positive means local,
negative means shared, zero means dead. A descriptor aligned to eight
bytes leaves three low bits for two color bits and a buffered flag. The
compiler and runtime must agree about pointer provenance, masking,
alignment, and layout. A 16-byte header does not align an arbitrary
payload. Allocate with a checked alignment and pad to the payload offset.

The sign sketch hides a problem. Loading the sign non-atomically while
another task updates that same word atomically is a conflicting access
under the [Rust atomic memory model](https://doc.rust-lang.org/std/sync/atomic/).
To resolve that without adding a third header word, the macOS arm64
implementation in `finch-abi` and `finch-rt` adopts the **always-atomic
signed word** variant in a 16-byte `#[repr(C)]` `ObjHeader`:

```text
ObjHeader (16 bytes, 8-byte aligned):
  offset 0: count: AtomicIsize            // +n = Local(n), -n = Shared(n), 0 = Dead
  offset 8: tagged_desc: AtomicPtr<TypeDesc> // 8-byte-aligned TypeDesc* | (buffered << 2) | color (2 bits)

BufferHeader (40 bytes, 8-byte aligned; null handle = empty buffer):
  offset  0: header: ObjHeader            // embedded at offset 0 for uniform ARC calls
  offset 16: len: usize                   // initialized elements or UTF-8 bytes
  offset 24: cap: usize                   // allocated capacity
  offset 32: foreign_borrows: AtomicUsize // active pinned FFI borrows blocking CoW reuse & demotion
```

Every mode check reads `count` atomically (`AtomicIsize`), avoiding
mixed atomic/non-atomic data races while keeping the compact 16-byte
header. The `tagged_desc` field requires 8-byte alignment on `TypeDesc`
and masks/repacks the low 3 bits (2 Bacon–Rajan cycle-color bits and 1
`buffered` suspect-list bit) via strict-provenance `map_addr` operations.
`BufferHeader` places `ObjHeader` at offset 0 so any non-null CoW buffer
(`String`, `Array`, `Dictionary`, `Set`) passes uniformly to ARC entry
points, while `foreign_borrows` records active FFI borrow pins. A
separate-mode-word layout and comparative measurements against an
all-atomic baseline remain open performance experiments.

For shared counts use checked atomic increments and decrements. A retain
starts from a live claim. Candidate orderings are relaxed for retain,
release for decrement, and an acquire fence on the final decrement before
destruction. Review the release sequence against the
[Rust ARC drop example](https://doc.rust-lang.org/nomicon/arc-mutex/arc-drop.html).
Check overflow before committing the increment. Publication still needs a
separate release/acquire handoff through a queue or lock.

## Generated descriptors

```text
TypeDesc = size, align, payload_offset, flags,
           destroy_fields, visit_strong, promote_children
flags    = shareable, can_cycle, reaches_cycle, variable_size
```

Given `Node { id: Int, label: String, next: Node? }`, the visitor enumerates
the label buffer and the present next pointer. Destruction releases those
same owned edges once. The scalar needs neither operation. For an array,
iterate the initialized prefix. For an enum, switch on the active tag. For
an existential, dispatch through its witness. Acyclic objects can still
have children that need promotion. Never infer an empty promotion hook
from an empty cycle hook.

## Promotion at publication

A helper three calls deep creates a name. A caller puts the name in a
list, keeps the list, and starts a child.

```finch
let names = loadNames()
par let encoded = encode(names)
print(names.count)
return encoded
```

Suppose the list has one claim, its first string has two local claims,
and a second string is already shared. Prepare the child capture by
retaining the list. Promote the list at count two and the first string at
count two. Leave the second string alone. No element retain is implied by
copying a list handle. Publish the completed task box last. Dropping either
list handle now uses the shared path, including in old callers compiled
before the compiler knew the list would be shared.

```text
make_shared(root):
    require a shareable graph and exclusive access to its local part
    work = [root]
    while work has an entry:
        x = pop(work)
        if x is empty, already shared, or visited: continue
        record x as visited
        append all strong heap children of x to work
    for each visited x:
        change mode to Shared, keeping the count
    return to the publication site
```

Complete discovery before converting. Preallocate scratch space or fail
without partially promoting a graph. Mask cancellation during conversion.
The root remains owned. Drain local collector state first if needed.
Disallow promotion of a graph with unsupported shared cycles. A shared
container must promote every subsequently inserted local child before
making it reachable by another task. This invariant justifies skipping an
already shared subtree. Synchronized containers implement their own insert
barriers. A visitor must never race their mutation.

## Mixed graphs and exclusive sends

For the signed encoding, the proposed runtime entry points map as follows.
`rt_rc_inc` adds one locally or subtracts one atomically when shared.
`rt_rc_dec_acyclic` subtracts one locally or adds one atomically when shared.
The shared final release sees an old value of −1. `rt_rc_dec_cyclic` adds
candidate tracking only in the isolated case. These operations require the
[synchronized mode test](counts.md#two-candidate-headers) described above.

A local array of shared strings can resize locally. Copying one element
retains that string atomically. Destroying the array releases each element
in its own mode. Appending to a shared array first creates a private
buffer unless uniqueness is proven. Its existing elements may stay shared.

An exclusive send does **not** imply that all reachable storage moves
exclusively. A local `Buffer` can contain a string copied into the sender's
log. The isolation checker tracks the buffer, but can ignore the string
because it is shareable. If the string still has local counts, both tasks
would later release it non-atomically. Promote such shareable leaves
before the transfer, or prove that **all** their claims move. A conservative
implementation promotes every reachable shareable allocation whose aliases
it cannot account for. Already shared children remain shared.

## Demotion and regained uniqueness

**Decision.** Use lazy demotion for eligible private copy-on-write
buffers in the optimized runtime. When an in-place update proves
exclusive access, the remaining owner switches that buffer back to
local counting. Its children keep their own modes. Reads, retains
and releases never trigger demotion.

This adopts the refinement from exchange 35. Exchanges 32–33 kept
promoted objects in atomic mode for life. Keep the all-atomic runtime
as the correctness baseline.

### Check on demand

Suppose two tasks share a private array buffer. The signed encoding
uses `-2` for two owners and `-1` for one owner in atomic mode.

| Event | Action |
| --- | --- |
| A releases its claim | Atomically change `-2` to `-1`. A has given up its claim and must never inspect the buffer again through it. |
| B only reads | Keep using the buffer. No uniqueness check or change of mode is needed. |
| B drops its claim next | Perform the ordinary atomic release. If the old count was `-1`, destroy once after synchronization. |
| B copies its handle next | An ordinary atomic retain takes `-1` to `-2`. |
| B requests in-place mutation next | If the buffer is eligible, exclusive and has room, B changes `-1` to `+1` and updates it in place. |

These are alternative paths after A's release. A must never write
`+1` after observing that its decrement left `-1`. B could already
have freed the buffer. No callback, scan or notification is required.

**When is a count of one sufficient?** For a private CoW buffer, require
that every independent user holds a counted claim, the caller exclusively
controls the handle being updated, and no uncounted borrow or other
route to acquire a claim remains. Finch's [weak fields](weak.md) target
classes. They cannot refer directly to an array's backing allocation.
For this restricted representation an atomic acquire load observing
`-1` can establish uniqueness. Prior owners must finish access before
their release decrements. Keep access exclusive through the update.
The same argument must cover all header accesses before switching to
plain counting. Reapply the publication barrier before sharing again.

**Counterexample.** Two tasks share one `[String]` buffer. A particular
string may have a count of one because only one array slot owns it.
Both tasks can read that slot. Neither can demote the string through
that shared slot. First obtain exclusive access to the owning path or
copy the element into a separate handle and account for that claim.
Check each allocation independently.

### One reader finishes, then the writer appends

```finch
func sum(_ values: [Int]) -> Int {
    var total = 0
    for value in values { total += value }
    return total
}

var values = [10, 20]
par let before = sum(values)
print(before)
values = values.appending(30)
print(sum(values))
```

Expect `30` then `60` under every strategy. The call passes an array
value to the child. The parent retains its own value. For this trace
give the test buffer spare capacity and assume the runtime shares its
storage. The array literal makes no public promise about capacity.

| Point | Owners of the original buffer | What the writer knows |
| --- | --- | --- |
| Before spawning | Parent | The buffer can start in local mode. |
| After publication | Parent and child, plus any temporary copies | The parent must preserve the child's snapshot. |
| After the join | Parent, plus any surviving aliases | Joining ended this reader. Other claims still matter. |
| At the append | Parent alone if the uniqueness check succeeds | Demote the eligible buffer and append in the same storage. |

Now add `let saved = values` before spawning and `print(sum(saved))`
after the append. Expect a final `30`. If `saved` still points at the
original buffer, the append must preserve that storage. The same rule
applies if another child is still reading. A failed optimization check
takes the copy path and the program remains valid.

### Three implementation choices

1. **Copy after sharing.** Always make a fresh local buffer on the
   first mutation of shared storage. This is the simplest reference
   path. Later edits to the new buffer can use local counting.
2. **Reuse without demotion.** If the caller has exclusive access to its
   handle, prior releases are synchronized, and no route can create a
   competing access, mutate a unique CoW buffer but keep atomic counting.
3. **Lazy demotion (chosen).** Keep exclusive access throughout the
   transition. Synchronize with prior releases, verify one strong claim
   and switch the eligible buffer to local counting.
   Descendants keep their modes. Republish through the normal barrier.

Use the first two choices as performance comparisons. The second
isolates the benefit of avoiding a copy from the benefit of using
local counts. For `values = values.appending(30)` the
compiler may consume the old slot internally only if there is no
observable use of the old value on any path. Avoid creating a temporary
second claim just to test uniqueness. Finish evaluating the new element
before committing the update. Require spare capacity, exclusive access
and synchronization with prior releases. If exclusivity is unclear,
copy. A buffer at capacity needs replacement storage even if unique.

An array of strings adds another cost. If a reused buffer stays in
shared mode, inserting a new local string must preserve the
[promotion invariant](#promotion-at-publication). Otherwise the next
publication could skip the shared array and miss a local descendant.
When the outer buffer is demoted, new strings can stay local. The
next publication must walk the buffer again, promoting those strings
and skipping descendants that stayed shared.

### Evidence required for demotion

Restrict eligibility to private copy-on-write
buffers with no weak handles, interior borrows, callbacks, pins, pending
foreign operations, or collector entries. The last remote release must
finish all object access before giving up its claim. A weak upgrade or
concurrent access through a protected shared slot can invalidate a count
observation. A load of one, even with acquire ordering, cannot rule those
out. Compare [two Rust designs](comparisons.md#regaining-uniqueness).
If the runtime cannot establish exclusion, keep the original buffer
in atomic mode and copy for mutation. Require the exclusion argument
for each supported buffer representation before enabling its fast path.

On **macOS arm64**, `finch-rt` implements this gate in
`try_demote_unique_cow_buffer` for `Array`, `Dictionary`, and `Set`
mutations: before mutating in place or transitioning `Shared(1) -> Local(1)`
(`-1` to `+1`), it checks `foreign_borrows.load(Ordering::Acquire) == 0`,
verifies the buffer is not buffered as a cycle suspect, and performs an
`Acquire` load of `ObjHeader::count`. While any foreign call holds a pin
(`rt_buffer_borrow_pin` / `rt_buffer_borrow_unpin`), `foreign_borrows > 0`
forces copy-on-write allocation and blocks lazy demotion until the FFI
borrow ends. Unit and end-to-end tests verify these invariants on macOS
arm64; comparative throughput and atomic-operation benchmarks against the
all-atomic baseline remain open.

**Tests.** Retain an old alias before spawning, drop on both workers in
both orders, promote a diamond once, move a buffer with an aliased string,
try mutation with an outstanding foreign borrow, and demote then republish.
Compare final values, destructor counts, and allocation balance with the
all-atomic implementation. Compare one append followed by immediate
republication with a long local phase that repeatedly copies and
releases handles. Record allocations, bytes copied, promotion visits,
atomic operations and elapsed time. Many writes to a unique integer
buffer can involve very few retains. A write count alone cannot
estimate the benefit of demotion.
