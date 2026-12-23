# Sampling and identifiers (`random`, `uuid`)

[API reference](../api/index.md) · [`random`](../api/random.md) · [`uuid`](../api/uuid.md)

Use `random` for a game, simulation or repeatable test. Keep keys, tokens
and nonces on the [OS-backed path in `crypto`](security-and-text.md#misuse-resistant-cryptography-import-crypto).
Seeded generators produce predictable sequences.

## Replay a choice

```finch
import random

func main() -> Result<Void, RandomError> {
    let pages = ["index", "guide", "api"]
    let game = Rng.seeded(UInt64(41))
    let replay = Rng.seeded(UInt64(41))
    let first = game.choice(pages)?
    precondition(first == replay.choice(pages)?)
    precondition(game.shuffled(pages) == replay.shuffled(pages))
    precondition(pages == ["index", "guide", "api"])
    return .ok(())
}
```

Two sources started with the same seed produce the same words on
every target. Replay also requires the same operations in the same
order. Assigning another name to the same generator aliases its current
position. To restart, construct another generator.

`Rng` aliases [Xoshiro256PlusPlus](https://prng.di.unimi.it/xoshiro256plusplus.c).
It starts with four consecutive words from [SplitMix64](https://prng.di.unimi.it/splitmix64.c).
`SmallRng` aliases `SplitMix64` itself. Both accept every `UInt64` seed,
including zero. Store the concrete algorithm and seed for a saved replay.

## Choose an operation

| Method | Return | Behavior |
| --- | --- | --- |
| `nextU64()` | `UInt64` | A single word |
| `coin()` | `Bool` | The high bit of a word |
| `unit()` | `Float64` | The top 53 bits scaled to include zero and exclude one |
| `int(in: 1..<7)` | `Result<Int, RandomError>` | A half-open interval |
| `int(through: 1...6)` | `Result<Int, RandomError>` | A closed interval, allowing both signed extremes |
| `choice(items)` | `Result<T, RandomError>` | A uniformly chosen position |
| `shuffled(items)` | `[T]` | A Fisher–Yates permutation of a copy |
| `sample(items, count: k)` | `Result<[T], RandomError>` | Distinct positions, in draw order. Equal values may appear more than once |
| `bytes(n)` | `Result<[UInt8], RandomError>` | Little-endian words with unused final bytes discarded |

For one draw use a module function such as `random.coin()` or
`random.choice(items)`. Each returns one `Result` layer and seeds a fresh
generator when needed. In a loop, call `random.create()?` once and reuse
the result. OS failure yields `.entropy(error)`. Validation, an empty
sample, a singleton interval and a shuffle of zero or one items need no
entropy.

An empty or inverted interval yields `.emptyRange`. Choosing from an
empty population yields `.emptyPopulation`. Counts outside
`0...items.count` for samples or `0...67108864` for bytes fail before
drawing a word. Integer draws use the endpoints directly. They retry
when the source word falls below the smallest threshold that leaves an
exact multiple of the interval width.

## Use one source per task

Decide the seed order before launching children so scheduling cannot
change the choices. A custom `RandomSource` supplies `nextU64()` and
inherits the remaining methods. It must advance on retries.

```finch
import random

func schedule<R: RandomSource>(_ jobs: [String], using source: R) -> [String] {
    source.shuffled(jobs)
}

func jobs(_ seed: UInt64) -> [String] {
    schedule(["scan", "index", "render"], using: Rng.seeded(seed))
}

func main() {
    let seeds = SmallRng.seeded(7)
    let a = seeds.nextU64()
    let b = seeds.nextU64()
    par let first = jobs(a)
    par let second = jobs(b)
    precondition(first == jobs(a))
    precondition(second == jobs(b))
}
```

**Reject** a source missing `nextU64()` or two tasks drawing from one
mutable generator. Each task needs its own source state.

## UUID values

`Uuid.parse(_:)` accepts the standard five groups of hexadecimal digits,
with uppercase or lowercase letters. `description()` writes canonical
lowercase text. `Uuid.fromBytes(_:)` expects exactly 16 bytes in network
order. Equality and hashing use all 128 bits.

```finch
import uuid

func main() -> Result<Void, UuidError> {
    let key = Uuid.parse("017F22E2-79B0-7CC3-98C4-DC0C0C07398F")?
    let records: Map<Uuid, String> = [key: "report"]
    let same = Uuid.fromBytes(key.bytes())?
    precondition(records[same] == .some("report"))
    precondition(key.description() == "017f22e2-79b0-7cc3-98c4-dc0c0c07398f")
    precondition(key.version() == 7)
    return .ok(())
}
```

A `Uuid` can be a field of a type with derived codecs. It is written as
lower-case text and read in either case. The same type reads a UUID column of
an SQL row. Text that is not a UUID gives `.invalidValue("Uuid")`.

```finch
import json
import uuid

struct Bird: Encode, Decode, Equatable { let id: Uuid }

func main() {
    let text = "{\"id\":\"017f22e2-79b0-7cc3-98c4-dc0c0c07398f\"}"
    let bird: Result<Bird, JsonError> = json.decode(text)
    precondition(bird.isOk)
    precondition(bird.map({ b in json.encode(b) }) == .ok(.ok(text)))
}
```

`uuid.v4()` draws all variable bits from the OS. `uuid.v7()` puts 48
bits of Unix milliseconds first and draws the other 74 variable bits
from the OS. Both return `Result<Uuid, UuidError>` and report entropy
failure explicitly. The [RFC 9562 layout](https://www.rfc-editor.org/rfc/rfc9562.html#section-5.7)
does not guarantee generation order within a millisecond or across a
clock rollback.
