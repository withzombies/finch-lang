# PostgreSQL text parameters need a cast

**Status** — Open. Nothing is decided. It follows the
[row streaming](rfcs/open/streaming-queries.md), which changes the same driver.

Reported by Wisps on 23 December 2026. We read the code, and did not run the statements
ourselves yet.

## The problem

The driver tells PostgreSQL that every `.text` parameter has the type `text`
(`pgParamOid` in `stdlib/postgres/messages.finch`). PostgreSQL does not convert `text` to
other types on its own. With a column `id UUID`, Wisps got these results from PostgreSQL 17:

| Statement | Result |
| --- | --- |
| `INSERT INTO birds VALUES (?)` | column "id" is of type uuid but expression is of type text (42804) |
| `SELECT id FROM birds WHERE id = ?` | operator does not exist: uuid = text (42883) |
| Either one with `CAST(? AS uuid)` | Works |

The same should hold for enum, date and `jsonb` columns.

## A proposal to test

Send `.text` without a type, so that the server infers it. **Keep the declared types of
numbers, Booleans and blobs.** For those, inferring is worse. Wisps tried statements without
declared types in `psql`:

| Statement | Inferred | Consequence if numbers had no type |
| --- | --- | --- |
| `WHERE n < ?` on a `BIGINT` | `bigint` | The value `9.5` fails. With a declared `float8` it works. |
| `SELECT ?`, `SELECT ? = ?`, `coalesce(?, ?)` | `text` | A number comes back as text |
| `SELECT abs(?)` | `double precision` | An integer comes back as a float |
| `WHERE length(name) = ?` | `integer`, 4 bytes | The driver sends 8 bytes today |

**What would stop working for text.** Nothing tells the server the type here, so these would
need a cast that they do not need today:

| Statement | Error |
| --- | --- |
| `SELECT to_json(?)` | could not determine polymorphic type |
| `SELECT 1 WHERE ? IS NULL` | could not determine data type of parameter $1 |

**What inferred the column's type**, as wanted: `INSERT` with several rows, `id = ?`,
`id IN (?, ?)`, `name LIKE ? ESCAPE '!'` (as `text`), `SET n = n + ?` and
`CASE WHEN n > ? THEN n ELSE ? END`.

## Before deciding

- Run all rows above through the driver, on a real server, with prepared statements that are
  used again with values of other types.
- Look at what pgx, tokio-postgres, the JDBC driver (`stringtype=unspecified`) and asyncpg do.
- The alternative is a value that names its type. It breaks nothing, and each caller has to
  know about it.
