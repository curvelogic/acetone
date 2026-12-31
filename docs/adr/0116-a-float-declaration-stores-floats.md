# ADR-0116: A float declaration stores floats, and 1 equals 1.0 under UNIQUE

*Status: accepted (Phase 14, `acetone-3r0z.1`, `acetone-3r0z.2`) · Date: 2026-12-30 · Amends: ADR-0066, ADR-0101 · Amended by: ADR-0130 (a property of a node with several labels), ADR-0136 (a key property must have a type)*

## Context

ADR-0066 let a property declared `float` hold an integer, so that `SET n.x = 1`
is not refused. Import turned the integer into a float (ADR-0101); Cypher and
the library stored it as it came. In a key that made two identities of one
number: `CREATE (:N {id: 1})` and `CREATE (:N {id: 1.0})` made two nodes, and a
match on either found both. A discriminator did the same to relationships.

`UNIQUE` compared encoded values, so `1` and `1.0` did not collide, though
queries, `DISTINCT` and grouping take them for one value.

## Decision

1. **Saving stores a float where the schema declares one**: in a property, a
   key column or a discriminator, whoever wrote the integer. `Transaction` does
   it at `save`, by the schema that the save leaves. An integer that no float
   equals is refused, as import refuses it.
2. **Keys and discriminators without a declared type stay type-exact**: there
   `1` and `1.0` are two identities.
3. **What is stored is found by either number.** An earlier version may have
   stored an integer in a float key, and declaring `float` over integers is
   still allowed. A write, a delete or an import that names such a node or
   relationship by either number reaches the one stored and keeps its key, and
   `CREATE` of it is refused as a duplicate. So no write makes a second beside
   it. If the transaction also deletes the stored one, the write is a
   replacement, and has the float. A key with more than four whole numbers in
   float columns is looked for as given, as all floats and as all integers.
4. **A moved relationship keeps its discriminator as stored**, in `rekey` and
   `rename-rel-type`, since converting it could join two relationships. Taking
   a side of a merge conflict stores what that branch holds.
5. **`fsck` lists each integer stored under a float declaration**, as an
   advisory with its repair: set the property again, `rekey` the node to the
   float, or delete the relationship and create it again.
6. **`UNIQUE` compares values as `DISTINCT` does**, at write, import,
   declaration and merge, with an index and without: `1` equals `1.0`, in lists
   too, and `0.0` equals `-0.0`. NaN equals nothing. It differs from `DISTINCT`
   in that alone, and in that a date, time or byte string equals only its own
   type.

## Consequences

- `PropertyType::matches` still admits an integer for `float`, since reads and
  checks meet stored ones; seeks go on probing both numbers.
- A graph that relied on `1` and `1.0` being two values of a `UNIQUE` property
  is now in breach, and one that keyed nodes on integers past 2^53 under a
  `float` key can add no more of them. It should declare the key `int`.
- An integer that no float equals, stored before in a property since declared
  `float`, makes `save` refuse any write of its node or relationship, `rekey`
  and `rename-rel-type` included, until the property has another value or is
  declared `int`. Keeping it would leave every later write to decide again
  whether the value is new. In a key it is kept, since its node could not
  otherwise be written or deleted.
- Until the statement ends, the query that writes an integer still sees one:
  `CREATE (n:N {id: 1}) RETURN n.id` gives `1`, and the next query `1.0`.
- A merge can still bring an integer key from one branch beside the equal float
  from the other. `fsck` lists the integer.
- No stored format changes. `migrate` leaves integers alone.
