# RFC 0011: Random values, repeatable generators and sampling

**Status:** Implemented. See [Sampling and identifiers](../../guide/src/stdlib/random-and-identifiers.md) for seeded generators, bounded draws, sampling, and the distinction between reproducible and OS-backed values.

## The first five minutes

Pick one name, roll a die and sample a team. There is no
global generator to seed or lock. For a repeatable test, construct
a generator with a seed and use the same operations.

```finch,ignore
import random

func main() -> Result<Void, RandomError> {
    let names = ["Ada", "Bo", "Cam", "Dee"]
    print(random.choice(names)?)
    print(random.int(in: 1..<7)?)

    let game = Rng.seeded(UInt64(42))
    let replay = Rng.seeded(UInt64(42))
    let team = game.sample(names, count: 2)?
    precondition(team == replay.sample(names, count: 2)?)
    print(team.join(", "))
    return .ok(())
}
```

`choice` returns a value, so the first line prints a name. `sample`
chooses distinct **positions**. Two equal names can both appear if
they occupied different positions. `shuffled` returns a new array.
The input is unchanged.

## Why this deserves a module

The [OS entropy functions](../../stdlib/crypto/crypto.finch)
are part of `crypto`. They provide bytes, a word, bounded integers
and hex text. This example prints `true`, `7` and `0`.

```finch
import crypto

func main() {
    print(crypto.randomInt(in: 5..<5).isErr)
    print(crypto.randomInt(min: 7, maxExclusive: 8).unwrapOr(0))
    print(crypto.randomBytes(0).unwrapOr([]).count)
}
```

Both OS and seeded draws now use [checked interval bounds](../../stdlib/crypto/crypto.finch).

1. `randomInt(in:)` reads the [range endpoints](0012-ranges.md) directly.
   Even a billion-element interval takes no traversal.
2. The old `randomInt(min:maxExclusive:)` trapped while computing the
   signed width of `(-9223372036854775807 - 1)..<1`. Both width and
   offset use the unsigned ordering below.

## One source method, reusable behavior

A source returns a 64-bit word. Default trait methods are Finch’s
mixins. Every implementation gets the same distributions. No new
syntax, inheritance, injected members or extra prelude names.

A deliberately predictable source implements just one method. The alias,
generic helper and default `coin` work together and print `false` then `true`.

```finch
trait RandomSource {
    func nextU64() -> UInt64
    func coin() -> Bool {
        (self.nextU64() >> UInt64(63)) != UInt64(0)
    }
}

class TestWords {
    var next: UInt64
}

impl RandomSource for TestWords {
    func nextU64() -> UInt64 {
        let word = self.next
        self.next = self.next &+ UInt64(1)
        return word
    }
}

typealias TestRng = TestWords

func twoFlips<R: RandomSource>(_ rng: R) -> [Bool] {
    [rng.coin(), rng.coin()]
}

func main() {
    let rng: TestRng = TestWords(next: UInt64(9223372036854775807))
    let flips = twoFlips(rng)
    print(flips[0])
    print(flips[1])
}
```

The test generator advances by one to cross the high-bit boundary.
It is useful for a test that must see both sides of a comparison.
Real sources should produce uniform words. Custom sources must
advance after a rejection. Finch cannot prove statistical quality
or termination for a broken implementation.

### Mix and match

The library supplies two small classes implementing
`RandomSource`. Each has a static `seeded(_ seed: UInt64)` factory.
`typealias` gives beginners a short name and lets application code
choose a generator in one place.

```finch,ignore
import random

typealias SimulationRng = Xoshiro256PlusPlus

func makeSchedule<R: RandomSource>(_ jobs: [String], using source: R) -> [String] {
    source.shuffled(jobs)
}

func main() {
    let jobs = ["scan", "index", "render"]
    let one = SimulationRng.seeded(UInt64(7))
    let two = SmallRng.seeded(UInt64(7))
    print(makeSchedule(jobs, using: one).join(", "))
    print(makeSchedule(jobs, using: two).join(", "))
}
```

| Name | Implementation | Reason to choose it |
| --- | --- | --- |
| `Rng` | `pub typealias Rng = Xoshiro256PlusPlus` | Default for a game or simulation. Four words of mutable state. |
| `SmallRng` | `pub typealias SmallRng = SplitMix64` | One word of state for small experiments and seed expansion. |
| A local alias | Any concrete source | Select once, pass it through named generic parameters. |

Use [xoshiro256++ 1.0](https://prng.di.unimi.it/xoshiro256plusplus.c)
with four consecutive outputs of [SplitMix64](https://prng.di.unimi.it/splitmix64.c)
as its initial state. Start the latter at the supplied seed, including
zero. Reject an all-zero four-word state if a raw state API is ever
added. Use fixed-width wrapping arithmetic. A simple alias has the
same identity and behavior as its target. For recorded experiments
store the concrete algorithm, seed and sequence of requested
operations. The choice of distribution affects replay too.

These sources are for ordinary sampling. Use the OS-backed functions
in `crypto` for credentials, tokens, keys and nonces. A predictable
generator must never flow into a key factory via an implicit default.
[Python separates ordinary random sampling](https://docs.python.org/3/library/random.html)
from [secret generation](https://docs.python.org/3/library/secrets.html).
[Go](https://pkg.go.dev/math/rand/v2) also separates a source of
words from the operations built on it. [Rust’s default RNG](https://docs.rs/rand/latest/rand/rngs/struct.StdRng.html)
illustrates why a specific algorithm name matters for replay.

## The small API

`random.create() -> Result<Rng, RandomError>` reads a seed once
from the OS. Reuse that generator in a loop. Each top-level convenience
function creates a fresh generator for its call, so entropy failure is
visible. Validate deterministic arguments before requesting entropy.
An empty sample, a singleton interval and a shuffle of zero or one
items need no entropy. `Rng.seeded` never needs the OS.

| Method on a generator | Result | Contract |
| --- | --- | --- |
| `nextU64()` | `UInt64` | Only requirement. One logical word. |
| `coin()` | `Bool` | One word’s high bit. |
| `unit()` | `Float64` | Top 53 bits divided by 2⁵³. Includes zero and excludes one. |
| `int(in: 1..<7)` | `Result<Int, RandomError>` | Half-open. Use `int(through: 1...6)` for a closed range. |
| `choice(items)` | `Result<T, RandomError>` | One uniformly chosen position. Empty input yields `.emptyPopulation`. |
| `shuffled(items)` | `[T]` | Fisher–Yates on an owned copy. |
| `sample(items, count: k)` | `Result<[T], RandomError>` | Partial shuffle, drawing without replacement. |
| `bytes(n)` | `Result<[UInt8], RandomError>` | Little-endian words. Discard unused bytes of the last word. |

Give the module-level versions the same labels and one `Result`
layer, including `random.coin()` and `random.shuffled(items)`.
For a source you supply, the infallible methods return bare values.
Implement generic methods on the trait using named type parameters.
Draw an index from `0..<remaining`, swap it with the last remaining
element and shorten the active prefix. For sampling, emit the chosen
element in draw order. For a large input and small sample an index
map can avoid a full copy, provided it produces identical results
from the same words. Keep reservoir sampling of streams and weighted
distributions for a second pass.

**Reject** a negative byte count, a request larger than the allocation
limit, a sample count outside `0...items.count` or an empty or inverted
integer range. Return typed errors before consuming a word. Report
entropy failures explicitly. Never fall back to a clock seed. Apply
the same 64 MiB per-call limit as the existing byte API. A source
missing `nextU64()` fails conformance checking.

## Fair bounds without overflow

Imagine a source with eight equally likely values, 0 through 7.
Taking the remainder by three gives three ways to get 0 or 1 but
only two ways to get 2. Reject 0 and 1 first. The remaining six
values give each outcome twice.

1. Map signed bounds into ascending unsigned keys by reinterpreting
   their bits and flipping the sign bit. Reject empty input before
   subtraction. For half-open bounds, subtract the keys in `UInt64`.
   For closed bounds, handle the complete domain by returning a
   word with the sign bit flipped, then use `hi - lo + 1` elsewhere.
2. For width one return the only possible value. For any other
   positive width `w`, reject words below `(UInt64(0) &- w) % w`.
   The accepted interval contains a multiple of `w` values. This
   is the useful idea already present in `crypto.randomInt`.
3. Add `word % w` to the lower unsigned key, then undo the sign-bit
   transform. Use bit-preserving conversion, never an overflowing
   signed cast. Share this pure calculation with `crypto`. The
   entropy source and its failure handling stay separate.

Use the [endian helpers](0003-endianness.md) for the byte conversions.
Keep all source state local to its owner. Assigning another name to
a class aliases the same position. Construct another source from
the seed to start over. In parallel simulations, derive seeds in
input order before spawning, then construct one generator per child.
Scheduling should not decide which child gets the next word.

## Acceptance

- With seed zero the first two words of SplitMix64 are
  `0xe220a8397b1dcdaf` and `0x6e789e6aa1b965f4`. The expanded xoshiro256++
  stream begins `0x53175d61490b23df`, `0x61da6f3dc380d507`.
  Compare both in debug and release on all targets.
- Feed a scripted source the words just below and exactly at the
  threshold. Count draws. For a tiny deck, enumerate every legal
  index sequence and check every permutation appears once.
- Round-trip empty and partial byte blocks. A failed OS seed must
  produce a visible error. Test alias sharing, replay with an
  independent generator and task isolation.
- The [Kani checks](../kani-regressions.md) cover the accepted width
  and signed translation. They do not measure generator quality.
  Keep a native regression for the wide interval and require zero
  traversal calls for range access.
