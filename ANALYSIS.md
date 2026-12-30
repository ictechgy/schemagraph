# Inspecting and reviewing dependencies

The examples use a `graph.json` produced by `schemagraph scan`. Analysis consumes
that snapshot without opening a database connection. Collection context and SQL
analysis coverage are separate facts: a complete catalog can contain unsupported
routine bodies.

## Preserve snapshots when updating files

`scan`, `merge`, `facts`, and `openlineage` stage file output in the destination
directory, finish and sync the file, then replace the destination atomically.
A serialization or write failure preserves the previous file. Existing file
permissions are retained; new files are private to the current user on Unix.
Output directories must already exist. Symlink, read-only, and special-file
destinations are rejected; use `-o -` for stdout and shell pipes.

An output must be distinct from every input and other output of that command.
Two output filenames in the same directory must differ by more than letter
case, so the command is safe to repeat on case-insensitive filesystems.
This also protects the source SQLite database and collected `--sql-dir` files
from `-o` or `--emit-document`, including encoded SQLite URLs and canonical path
aliases. Existing hard-link aliases are additionally rejected on Unix; on other
platforms atomic replacement preserves the content under the other hard links.
`scan --emit-document` stages both
files before publishing either. The two renames are independent, not a
multi-file transaction: a failure during publication can leave the new catalog
beside the previous graph. Retry after fixing the reported destination problem.
Stdout and shell redirection do not provide the file replacement guarantee.

## Trace a dependency

```sh
schemagraph query main.orders --depth 2
schemagraph impact main.customers --max 100 --max-visited 10000 --max-examined-edges 100000
schemagraph explain main.order_totals
schemagraph path main.order_totals main.customers --depth 16 --max-paths 8
schemagraph diagnostics
```

`explain` lists incident edges with catalog/body evidence, source locations where
available, and the SHA-256 of the original SQL body. `path` reports shortest
dependency paths and preserves parallel edge kinds. `derives-from` records value
lineage between columns; `reads` also includes columns used only in filters or
joins. `depends-on` preserves a database catalog dependency without claiming it
is a read, write, or call.

Value lineage includes both branches of `UNION` and `INTERSECT`. For `EXCEPT`,
the right branch determines which rows are excluded and contributes read
dependencies, while values retain their left-branch sources. Window partition
and order expressions contribute to the corresponding window output's lineage.

`query` and `impact` JSON reports carry top-level `format` (`schemagraph-query` or
`schemagraph-impact`) and `version` (currently `1`), so a saved file identifies
the command that produced it. New keys, including keys added inside nested
objects such as neighbors, may be added without a version change; the version
increases only when an existing key changes meaning or type. Reports written
before this header existed carry no `format` key. A
`notFound` response (`found: false`; CLI exit code 1) is a separate shape and carries
no `format`.

Each `query` and `impact` neighbor carries `distance`, every dependency edge
kind that reaches it (`edges`), and `via`: the vertex before it on a shortest
path from the subject. Direct neighbors have the subject as `via`. When several
parents are equally close, `via` is the lexicographically smallest id, so the
same graph always gives the same report. Following `via` back to the subject
reconstructs one shortest path without calling `path` for each neighbor. The
`via` vertex can be missing from a list cut by `--max`, and an incomplete
traversal only chooses among the edges it examined. `edges` is not limited to
the edge toward `via`: it collects every dependency edge kind the traversal saw
between the neighbor and an expanded vertex. A trigger that writes the subject
and fires on one of its dependents lists both `writes` and `fires`; use `path`
for the edge kinds along one specific path. `review` findings list their
impacted objects in the same form.

Check `complete`, `truncated`, `truncationReasons`, and `limitations` before
treating a missing result as evidence. `--max` limits displayed results after
traversal. The separate vertex and edge budgets can stop traversal itself.
`path` uses `--max-edges`; `query`, `impact`, and `review` use
`--max-examined-edges`. Library callers can pass cancellation flags to path and
budgeted traversal, including the cancellation-aware review entry point.

Cancellation support described here is available since v0.4.2.
For `query`, `impact`, `path`, and `review`, the first **Ctrl+C** requests a
cooperative stop and exits with status **130**. When traversal observes the stop,
its partial report includes `cancelled` in `truncationReasons` and `truncated: true`;
query, impact, and review also report `complete: false`. Cancellation during
review preparation may exit before a report is available. A second Ctrl+C exits
immediately. Loading, individual sorts, and output I/O are not preempted by the
first signal, so there is no fixed cancellation latency guarantee.

Graph version 2 includes optional object analysis, source origins, and schema
metadata. Version 1 graphs remain readable; missing analysis or lint metadata
is unavailable coverage. The JSON Schemas in [schemas/](schemas/) describe the
graph and catalog wire formats.

## Declare application entry points

```toml
retain = ["main.order_totals", "main.public_api*"]

[[suppress]]
pattern = "main.old_report"
reason = "Scheduled export still calls this view"
until = "2026-12-31"
```

```sh
schemagraph dead --config schemagraph.toml --as-of 2026-09-21 --strict
schemagraph dead --retain 'main.public_api*'
```

Retained objects protect their transitive dependency closure. Suppressions
annotate actual candidates and require a reason. Expiry evaluation requires an
explicit `--as-of` date so the same input is reproducible. Expired or unmatched
entries are reported. `--strict` uses the full unsuppressed candidate count,
including candidates hidden by the output limit.

An overloaded call that cannot be narrowed to one overload creates no `calls`
edge. The caller's analysis diagnostic lists the overloads it may reach in
`candidates`, and `dead` counts each of them as called by that caller: they
stay out of the candidates while the caller is live and follow it as
`allDependentsDead` when it is not. Liveness only flows in from a caller that
is live for another reason, so an overload never keeps itself alive by naming
itself, and overloads that only call each other ambiguously are still reported
together. The report then carries the measured limitation
`routines named by ambiguous overloaded calls: N`. `query`,
`impact`, `cycles`, and `rules` use resolved edges only. Graphs written before
this field existed have no candidates; scan again to use them. A loaded graph
keeps only candidates that name one of its vertices and reports how many it
dropped.

A diagnostic lists at most 64 candidates. When there are more, it also has
`candidatesTruncated: true` and the full count in `candidatesTotal`; the message
may not repeat the count. `dead` then treats every vertex with the same name and
the same kind of reference (relation or routine) as a candidate, in any schema
and ignoring letter case, so an overload left out of the list is never reported
as unused. In a merged graph this stays within the source of the listed
candidates. When a name may mean either kind, the list keeps at least one of
each. A graph file written before the limit keeps its full list when read and is
cut when written again.

Column resolution stops after 100,000,000 name comparisons in one view or
routine. A qualified name costs the columns of the relation it names, and `*`
costs 64 comparisons for each column it copies. The object is `partial` with one
`SG_SCOPE_LIMIT` diagnostic. Relations and calls after that point are still
recorded; columns are not, and a later `*` is not expanded. A chain of about
10,000 joins reaches the limit.

When a routine or trigger body has diagnostics that mean a dependency may be
missing and no other limitation states them, the graph gets one limitation for
that body with the count of each code, for
example `routine app.load: body analysis is partial and dependencies may be
missing (SG_DML_TARGET_SHAPE: 1); see its analysis diagnostics`. `query` and
`impact` therefore show it in `limitations`. Their `complete` still describes
the traversal only. `SG_TEMPORAL_SELF_LINEAGE`, `SG_DML_CONTROL_FLOW` and
`SG_DML_COPY` make a body partial without a missing dependency, so they do not
add one.

Commands with `--level` (for example `graph --level`) work on a projected graph,
and candidates are projected like edge ends: each moves to the vertex that
represents it at that level. A candidate with no vertex at that level is removed
without a limitation, just as an edge is not drawn when one of its ends has no
vertex there. For example, functions are object-level vertices, so in
`graph --level column` a trigger's analysis keeps its diagnostics but lists no
function candidates, the same way an edge from the trigger to a function is not
drawn at that level. In `--level object`, diagnostics with candidates on a column
or trigger move to the analysis of the object that owns it, so `dead` on a saved
object-level graph still sees every candidate. A view with triggers keeps one
`fires` edge to itself in `--level object`: the trigger vertices are gone, but
they still keep the view, and what they call, in use. `cycles` and `rules` do
not count that edge. A function that a column default calls, or may call, stays
in use even when the view that owns the column is a candidate, as it does in the
full graph.

These are reachability facts, not permission to delete database objects. A
missing usage record is different from observed zero activity; neither is an
application entry-point inventory.

## Find objects with no observed reads

```sh
schemagraph unused --graph graph.json
```

`unused` looks at collected usage counters instead of reachability. It reports
tables and indexes whose read counter is zero since `usage.since` (the
statistics reset or server start). Table `reads` count tuples, so a table is
also required to have no recorded scans (`usage.scans`): a queue polled while
empty reads zero tuples but accumulates scans. A table is not reported when any
of its indexes was read, because index-only scans do not count as table reads.
Objects without a usage record are counted under `unobserved`, never as
candidates.

Each candidate carries the facts that weaken a removal reading when they apply:
`enforcesUniqueness`, `backsConstraint` (a PK/UNIQUE-style constraint of the same
name), `coversForeignKeys` (only for unfiltered, complete indexes),
`metadataUnavailable` (index facts could not be checked), `bodyDependents` (SQL
bodies outside the table that reference it), `indexWithoutUsage` (index-only
reads cannot be ruled out), `scanCountUnavailable` (the collector did not record
scans), and `windowUnknown`. Writes stay visible in `usage`. The
counters only cover their window and never include use by other databases,
replicas, or periods before a reset. `--strict` exits 1 when any candidate
exists.

Coverage depends on the collector. PostgreSQL provides table and index counters
(`pg_stat_user_*`) plus table scans, skips partitioned parents (their scans are
counted on the leaf partitions), and records no table/index usage when
`track_counts` is off, reporting a limitation instead. The native, Go, and JDBC
PostgreSQL collectors are verified against a real workload, including polled
empty tables, index-only scans, partitions, and disabled counters. MySQL/MariaDB provide table counters and record only the
indexes that `sys.schema_unused_indexes` lists, so indexes that were used stay
unobserved and their tables carry `indexWithoutUsage`. SQLite has no counters,
so everything is unobserved.

## Review a schema change

Capture both documents with a stable logical label and the same producer and
schema filter and catalog-access role. Do not use a connection URL as the label.
Collection completeness is a producer report, not an independent attestation of
database privileges: catalogs that silently filter inaccessible objects can hide
permission changes. Keep catalog visibility unchanged between snapshots.

```sh
schemagraph scan "sqlite:before.db" --source-id app --emit-document before.json -o before.graph.json
schemagraph scan "sqlite:after.db" --source-id app --emit-document after.json -o after.graph.json
schemagraph review before.json after.json --strict --require-complete
schemagraph review before.json after.json --format markdown
```

The review reports catalog changes and traces affected dependents in the before
graph when the changed object existed there. It distinguishes ordinary additions
from changes requiring review, including removals, type/nullability changes,
required columns without a default, and changed definitions. This is a review
signal, not a prediction that every reported dependent will fail at runtime.

`--strict` exits 1 for changes requiring review and 2 when snapshot identity or
collection scope cannot be compared. `--require-complete` also exits 2 for
partial analysis or truncated results. Graph-only `diff` compares graph
structure; use catalog documents for column definitions and other DDL facts.
Incomplete index definitions or foreign-key mappings also make review coverage
partial. Catalog dependency records with unresolved endpoints prevent a verified
comparison, including references outside the collected schema scope.

```sh
schemagraph lint --graph after.graph.json --strict
```

Lint checks ordered foreign-key prefixes supplied by either an unfiltered index
or the table primary key, and surfaces structured unresolved/ambiguous SQL
references. A partial or expression index, incomplete inventory, or missing PK
column positions cannot establish complete coverage and is reported as
`unverified`. It also reports three catalog facts:

- `fk-type-mismatch` (blocking): a foreign-key column's declared type differs
  from the referenced column's. Case and spacing are ignored and PostgreSQL
  `serial` shorthands compare as their integer types; other synonyms and implicit
  conversions are not interpreted. A reference that omits its target columns is
  compared with the referenced primary key. Pairs whose types were not collected
  are `unverified` without lowering report completeness.
- `table-without-primary-key` (advisory): no primary-key column was declared. It
  is `confirmed` only when the collector declared a complete catalog, because a
  zero key position cannot otherwise distinguish "no key" from "not read".
  Foreign and virtual tables are collected as tables and cannot declare a key.
- `duplicate-index` (advisory): two unfiltered indexes share key columns, order,
  and uniqueness. It is always `unverified` because the access method, operator
  class, and sort order are not collected (a B-tree and a hash index on the same
  column are different indexes). An index backing a constraint is named as the
  reference, not as the candidate.

A finding describes observed facts; it is not an instruction to add or drop an
index. Strict lint exits 1 for confirmed blocking findings (`blockingCount`), 2
for incomplete coverage, and 0 otherwise. Findings marked `advisory: true` are
reported and counted in `confirmedCount` but never fail strict mode, so adding
these rules does not change an existing strict gate.

## Add SQL files and reuse parsing work

```sh
schemagraph scan --document catalog.json --sql-dir ./queries --query-schema main \
  --cache-dir "${XDG_CACHE_HOME:-$HOME/.cache}/schemagraph" \
  --emit-document with-queries.json -o graph.json
```

SQL files become `query` vertices named from their relative paths. The collector
preserves UTF-8 SQL and relative source paths; the Rust parser resolves dependencies.
Files are read recursively in sorted order. Symlinks, `.git`, `target`, `build`,
and `node_modules` are excluded, and a limitation counts the skipped links and
build directories. A directory with more than 64 levels, 20,000 SQL files, or
256 MiB of SQL is refused. A failed read or invalid file leaves the input
document unchanged. Exporting query records requires catalog version 2 and the
`external-queries-v1` required feature; the example selects v2 automatically.

The optional cache stores body analysis with provenance, not raw SQL, current
catalog facts, or usage counters. From v0.5.0, entries record the
relations, column shapes, and routine candidates needed for name resolution.
An unrelated catalog edit can reuse those entries; changed or newly resolvable
dependencies invalidate them. Executable, dialect, and collection context are
also part of compatibility. Bodies without a trustworthy resolution footprint
use a conservative whole-catalog namespace. Corrupt or oversized
entries are reported on stderr and reparsed. Cache counts also go to stderr so
graph JSON stays machine-readable. Cache files can be deleted at any time; the
next scan recomputes them.
The full catalog and graph are still rebuilt and held in memory. This caches
SQL analysis; it is not a persistent incremental graph engine. Version
v0.4.3 uses whole-catalog structural invalidation for all entries.

The cache directory is a trusted input: a hit restores the stored analysis
without parsing the SQL again. Point `--cache-dir` at a private directory that
only the current user can write and that is outside any checked-out code. Never
use a path inside a pull-request checkout; in CI, use
`--cache-dir "$RUNNER_TEMP/schemagraph-cache"`. A missing directory is created
with mode `0700`. If the directory is a symbolic link, is owned by another user,
or is writable by group or other users, the scan prints a warning, disables the
cache, and analyzes every body as if no cache had been given; graph output and
the exit code do not change. Run `chmod go-w` on a directory that was created
group-writable. Only the last path component is checked, so a parent such as
macOS `/tmp` may be a symbolic link. Trailing `/` and `.` components are removed
first, so `link/` and `link/.` are checked as the link `link` itself. Entries
are opened without following symbolic links and must be regular files of at
most 16 MiB; a symlinked or special entry is also reported on stderr, reparsed,
and replaced. The cache needs Unix ownership checks; on other platforms it is
disabled with a warning.

Each entry carries an HMAC-SHA256 tag over its payload, computed with a secret
key kept outside the cache. An entry rebuilt from public inputs (the release
binary and the catalog) or written with another key therefore misses: it is
reported on stderr, reparsed, and overwritten. The key is the value of
`SCHEMAGRAPH_CACHE_KEY` when that variable is set and not empty; it must be at
least 32 bytes, for example the output of `openssl rand -hex 32`. Otherwise the
key is read from `${XDG_CONFIG_HOME:-$HOME/.config}/schemagraph/cache.key`
(an empty or relative `XDG_CONFIG_HOME` is ignored). When that file does not
exist, the scan creates it with 32 random bytes and mode `0600`. The key file
must be a regular file, not a symbolic link, owned by the current user, with no
group or other permission bits, and 32 to 4096 bytes long. If the key is too
short, `HOME` is unset, or the key file cannot be created or fails these checks,
the scan warns and disables the cache. The key is never printed.

CI runners usually start empty, so each run creates a new key file and entries
restored with `actions/cache` miss and are recomputed. This is the safe
default. To reuse restored entries, pass a repository secret as
`SCHEMAGRAPH_CACHE_KEY`. When a secret is unavailable, as for pull requests from
forks, the expression expands to an empty string, which counts as unset: the
scan falls back to the key file and recomputes.

Version 0.5.0 DML analysis records destination-column `writes`, source and
predicate `reads`, and value-only `derives-from` edges for the supported static
INSERT SELECT, CTAS/SELECT INTO, UPDATE, MERGE, and straight-line temp-table
subset. Temporary symbols never create catalog vertices. A self-update such as
`x = x + 1` records its read/write facts and `SG_TEMPORAL_SELF_LINEAGE`, with
partial state instead of a fabricated physical self-edge. The assignments of
`ON CONFLICT … DO UPDATE` and `ON DUPLICATE KEY UPDATE` are read like those of an
UPDATE: `EXCLUDED`, `VALUES(column)` and a MySQL row alias stand for the inserted
row, so their columns come from the INSERT source. A repeated statement that
reads a temporary table is analyzed at each place it runs, and a `REPEAT` loop
over one is partial like the other loops. Implicit INSERT
destination shape and unknown procedural effects remain conservative. See
[the independent DML corpus](DML-ACCURACY.md) and [external imports](EXTERNAL-SQL.md).

## Collect and combine DB catalog references

```sh
schemagraph scan "$DATABASE_URL" --source-id app --catalog-dependencies \
  --emit-document app.json -o app.graph.json
schemagraph merge app.json reporting.json -o combined.graph.json
```

The optional dependency catalog collector supports PostgreSQL natively, and
PostgreSQL, SQL Server, and Oracle through the probes. The probes accept the same
`--catalog-dependencies` and `--source-id` options. Missing permissions or
unsupported catalogs produce measured limitations.

Merge requires a distinct nonempty source ID in every document. Each database is
parsed independently, then IDs become `source-id::local-id` in every structured
field: vertices, edge ends, usage, analysis owners and their diagnostic
`candidates`, origin keys, the job ID inside a DML origin role
(`dml-owner:app::public.load:write`), and schema metadata. Cross-database edges
are added only for explicit catalog facts whose target database and object resolve
uniquely among the supplied documents. Missing or ambiguous targets remain
limitations. This does not resolve arbitrary dynamic SQL or create remote nodes
for databases that were not collected.

Free text written while one source was analyzed is not rewritten, so it keeps
that source's local IDs: diagnostic messages, edge evidence details, and
limitations (which get a `source-id: ` prefix). Vertex `name` and `schema` stay
local too. For example, merging source `app` gives `app::public.caller` this
diagnostic:

```json
{"candidates": ["app::public.over(integer)", "app::public.over(text)"],
 "code": "SG_BODY_PARTIAL",
 "message": "public.caller calls public.over, which has 2 overloads; edge omitted"}
```

and its `writes` edge to `app::public.dst` keeps the evidence detail
`public.load Writes public.dst`. Join and filter by the structured fields, not by
IDs found in text.

## Export lineage to OpenLineage

```sh
schemagraph openlineage --graph graph.json --namespace postgres://db.example:5432 \
  --database app --event-time 2026-09-25T00:00:00Z -o lineage.ndjson
```

`openlineage` writes one OpenLineage `RunEvent` (spec 2-0-2, `eventType`
`COMPLETE`) per SQL body that produces a dataset: a view or materialized view
produces itself, and a routine, trigger, or query produces the tables it writes.
Inputs are the datasets it reads. Each output carries a `schema` facet and, when
lineage exists, a `columnLineage` facet:

- Value lineage (`derives-from`) becomes `DIRECT` input fields without a subtype,
  because the graph does not record whether a value is copied or transformed.
- For views and materialized views (a single SELECT), columns used in join and
  filter conditions become dataset-level `INDIRECT` entries with subtype `JOIN`
  or `FILTER`. Routines, triggers, and queries get no `INDIRECT` entries, since
  the graph does not record which statement (a load, a delete, ...) a condition
  belongs to; the command names such jobs on stderr. Sorting, grouping, and
  window use are not recorded separately in the graph and are not reported.
- A job whose SQL analysis is partial or unsupported carries a
  `schemagraphAnalysis` job facet (`state`, `diagnostics`), so consumers can tell
  missing lineage from absent lineage. stderr also counts graph limitations.

In a single graph, jobs and datasets share the `[database.]` prefix: a view's
job name equals its output dataset name (`database.schema.object`) unless its
graph id differs from `schema.object`, as when a `.` inside a name is escaped; a
routine's job name is its graph id with the prefix. A merged graph names jobs by
graph id but datasets per source (see below), so there a view's job and its
output dataset have different names, such as job `wh::public.v_src` and dataset
`wh.public.v_src`. The `runId` is a version 8 UUID derived from the event
content, so fixing `--event-time` (validated as RFC 3339) makes the output
byte-for-byte reproducible and re-ingestion idempotent. This is a static
snapshot, not an observed run. Events are validated against the pinned official
schemas in `schemas/openlineage`, including their formats; ingestion by a
specific catalog (Marquez, DataHub, OpenMetadata) has not been tested.

A merged graph (every vertex ID is `source-id::local-id`, see
[merge](#collect-and-combine-db-catalog-references)) keeps each vertex's local
schema and object names, and two sources can both have `public.orders`. Its
datasets are therefore named per source, in inputs, outputs, and column-lineage
input fields alike:

- namespace: `--source-namespace SRC=URI` for that source, otherwise `--namespace`;
- name: `DB.schema.object`, where `DB` is `--source-database SRC=NAME` for that
  source, otherwise the source ID.

So by default `app`'s orders table is `(--namespace, app.public.orders)` and the
warehouse copy is `(--namespace, wh.public.orders)`. Job names do not change: a
merged job keeps the `--namespace` namespace and its vertex ID as name
(`app::public.load`). Job IDs already differ per source, so keeping them keeps the
job history a catalog has collected.

```sh
schemagraph openlineage --graph combined.graph.json --namespace postgres://jobs:5432 \
  --source-namespace app=postgres://app-db:5432 --source-database app=appdb \
  --event-time 2026-09-25T00:00:00Z -o lineage.ndjson
```

`--database` names a single source and is rejected for a merged graph (exit 2,
like other usage errors; nothing is written); `--source-namespace` and
`--source-database` are rejected for a single graph or a source that is not in
the merged graph. If datasets of two different sources would still get the same
namespace and name, because a mapping gives the sources the same namespace and
database or because dots in a source ID blur the boundary (source `a.b` schema
`c` and source `a` schema `b.c`), the command exits 2 and lists them instead of
exporting one dataset for both; distinct namespaces, or distinct database names
without dots, always separate them. Dots inside schema or object names can also
give two datasets of one source, or of a single graph, the same name (`a.b`
table `c` and `a` table `b.c`). No option separates those, so the export is
unchanged and a note on stderr lists them. A name shared by both kinds, such as
two such datasets of one source and one dataset of another, exits 2; once the
sources are named apart, the remaining pair of the one source gets the note.
Export merged graphs again after upgrading: their dataset names, and so their
`runId`s, differ from earlier versions.

## Export declarations to isthmus

```sh
schemagraph scan postgres://… --emit-document catalog.json -o graph.json
schemagraph facts --document catalog.json --project /path/to/repo -o schema.facts.json
schemagraph impact "$(jq -r '.facts[0].symbol.usr' schema.facts.json)" --graph graph.json
```

`facts` writes an isthmus bridge-facts v1 document (`platform: "sql"`,
`target: "persistence"`) with one `relation-decl` per table, view, materialized
view, and column. Each fact's `symbol.qualifiedName` and `symbol.usr` hold the
same value: the vertex id in the graph built from the same catalog (SQLite
reserved relations, described below, are the exception). A consumer
that joins code-side relation uses to these declarations can pass `symbol.usr`
directly to `query` or `impact` (check that `subject.id` equals it) to continue
into in-database dependents. Graphs and facts from different catalogs do not
share ids reliably; build both from one `--emit-document` output.

Each relation and column declaration carries a `dataContract` with its catalog
fields (column type and nullability, a structural hash per constraint) for
isthmus `diff --contracts`; CHECK expressions, defaults and runtime values are not
assessed, and the contract's own limitations say which fields were omitted.

`limitations` starting with `catalog-coverage:` tell isthmus that the catalog may
not list every relation, so it reports undeclared uses as `-unverified` warnings
instead of errors. `facts` adds one when the collector declared an incomplete
catalog or no collection context, when the catalog was collected with a schema
filter (relations outside the requested schemas were not scanned), and when it
omits declarations because their schema name is empty or contains control
characters that the exchange format rejects. These gaps cannot be listed as
channels, so `facts` adds no `limitationScopes`. The filter limitation is added
whenever a filter was recorded, even if it happens to name every schema: the
catalog does not record which schemas existed outside it. The native MySQL/MariaDB
reader records the database named in the URL as the filter, so those facts always
carry it.

Relation and column declarations whose own name isthmus rejects (empty, control
characters, or a column name that is only whitespace) are omitted and counted in
an `unexchangeable-identifiers:` limitation. It does not downgrade undeclared-use
errors, because isthmus validates uses the same way and no valid use can name them.

On SQLite, `facts` also declares the reserved relations the collector leaves out of
the catalog and graph: `sqlite_schema` and `sqlite_master` in every schema,
`temp.sqlite_temp_schema` and `temp.sqlite_temp_master`, and `sqlite_sequence` when
a table's DDL uses `AUTOINCREMENT`. They are not graph vertices, so their facts carry
only `symbol.qualifiedName`; a consumer must not pass them to `impact`. Their
`dataContract` is empty (`fields: []`) with the limitation `reserved SQLite relation:
fields were not collected`: no types or nullability are invented, and a declaration
without a contract would make isthmus `diff --contracts` report `contract-unavailable`
even for identical documents. `sqlite_schema` and `sqlite_temp_schema` are aliases added
in SQLite 3.33.0; an application running on an older SQLite gets a false match for them.
An application that uses none of these relations sees one `relation-decl-without-use`
warning per reserved relation; they are not dead-schema candidates. Without
collected table DDL (the JDBC probe) `sqlite_sequence` is not declared and a
`sqlite-system-relations:` limitation says so. `sqlite_stat*` is never declared.

### Trace several subjects as a language-traversal document

```sh
schemagraph impact app.customers app.products --graph graph.json \
  --format language-traversal --project /path/to/repo --revision "$(git rev-parse HEAD)"
schemagraph query app.order_report --graph graph.json --depth 2 \
  --format language-traversal --direction dependencies --project /path/to/repo
```

`--format language-traversal` writes an isthmus `language-traversal` v1 document
instead of the command's own JSON. `impact` always reports `dependents`; `query`
reports the one direction chosen with `--direction` (required with this format)
up to `--depth`. Both accept several subjects and traverse them together in one
multi-root pass under a single `--max-visited`/`--max-examined-edges` budget.
`--max` caps the combined `reached` list across all subjects (not per subject
or per direction) and keeps the nearest entries. With one subject and no cut,
`reached` holds the same vertices, depths, and `via` as the default JSON; when
`--max` cuts, the two formats keep different prefixes, since the default JSON
sorts by id and language-traversal by depth, then id.
The default `--format json` output is unchanged and still takes exactly one
subject; `--direction`, `--project`, `--revision`, and `--generated-at` are
rejected without `--format language-traversal`. MCP tools keep the default JSON.

```json
{
  "format": "language-traversal", "version": 1,
  "tool": {"name": "schemagraph", "version": "0.7.1"},
  "generatedAt": "2026-09-27T00:00:00Z", "platform": "sql",
  "project": "/path/to/repo", "revision": "0123abc",
  "graphRevision": "8e214d10…", "direction": "dependents",
  "roots": [
    {"id": "app.customers", "symbol": {"usr": "app.customers", "qualifiedName": "app.customers"}},
    {"id": "app.products", "symbol": {"usr": "app.products", "qualifiedName": "app.products"}}
  ],
  "reached": [
    {"symbol": {"usr": "app.order_report", "qualifiedName": "app.order_report"},
     "via": "app.products", "depth": 1, "roots": [0, 1], "relationships": ["reads"]},
    {"symbol": {"usr": "app.audit_report", "qualifiedName": "app.audit_report"},
     "via": "app.order_report", "depth": 2, "roots": [0, 1], "relationships": ["reads"]}
  ],
  "truncated": false,
  "limitations": []
}
```

- Every id is a graph vertex id, the same string `facts` writes as
  `symbol.usr`; `symbol.usr` and `symbol.qualifiedName` hold the same value.
  `roots[].id` is the resolved vertex id even when the subject was given as a
  short name, and `roots` keeps the command-line order: `reached[].roots`
  refers to those positions. A subject that names the same vertex as an earlier
  one is listed once, and a `duplicate-root:` limitation records it.
- `reached` lists every vertex reached from at least one root other than
  itself, **including roots**. `impact public.User public.Account` lists
  `Account` when it references `User`, and passing every table of a database
  keeps each FK dependent even though all of them are roots. A root reached
  only from itself (through a cycle) is not listed.
- `depth` is the shortest distance from the nearest root and `via` is the
  vertex before it on that path: a root id for depth 1, otherwise a reached
  vertex at `depth - 1`. Ties pick the lexicographically smallest id, as for
  `query`/`impact` neighbors. For a root listed in `reached`, `depth` and
  `via` are measured from the *other* roots only (`via` may be another root
  id). Its `via` is still an adjacent vertex, but that vertex's own `depth` may
  be smaller than `depth - 1` when the listed root reaches it more directly;
  use `path` for the exact chain from another root. `reached` is ordered by
  `depth`, then id (compared by UTF-16 code units, as the consumer does), so a list cut by `--max` keeps the nearest vertices and
  every kept `via`.
- `reached[].roots` lists every root that reaches the vertex within the
  requested depth, not only the nearest one, in ascending order. A root never
  lists its own index. It is capped at 64 indices per vertex (the smallest are kept); a cap
  sets top-level `rootsTruncated: true`, otherwise the key is absent.
- `relationships` lists every dependency edge kind the traversal saw arriving
  at the vertex, with the same meaning as a neighbor's `edges`: the union over
  all examined edges into it, not only the edge from `via`. This also holds for
  a listed root (every examined edge into it from another vertex).
- `graphRevision` is the lowercase hex SHA-256 of the graph.json bytes that were
  read, so a consumer can detect a report made from a different snapshot.
  `project` is canonicalized like `facts --project` (default: current
  directory). `revision` is copied from `--revision` and omitted when not given.
  `generatedAt` defaults to the current time; pass `--generated-at` (RFC 3339)
  for byte-identical reruns.
- A subject that does not resolve (unknown name, or a short name matching
  several vertices) keeps its position as `{"id": "<given text>"}` without
  `symbol`, adds a `root-not-found:` limitation naming the index and any
  candidates, and adds `root-not-found` to `truncationReasons` (so `truncated`
  is true). The other roots are still traversed and the document is written,
  but the command exits **64**: the code the other isthmus language-traversal
  producers use, which `isthmus capture` accepts as a partial success when the
  document records `root-not-found`. Usage errors still exit 2, so 64 always
  comes with a written document; the default JSON `notFound` still exits 1.
  `truncated` alone does not say which root failed: use a root entry without
  `symbol`, or the `root-not-found: roots[i]` limitation, as the precise
  per-root signal. Results for the resolved roots are complete unless another
  reason is also listed.
- `truncated` is true when any `truncationReasons` exist (`result-limit`,
  `visited-limit`, `edge-limit`, `depth-limit`, `cancelled`, `root-not-found`);
  `truncationReasons` is omitted when empty. After a budget stop or
  cancellation, `reached`, `roots`, `relationships`, and `via` are lower bounds
  built from the edges examined. `depth-limit` means that `--depth` cut a path,
  so a vertex, or a root that reaches it, may be missing.
- The document stays within what isthmus accepts: `--depth` above 128 is
  treated as 128, `--max` above 100,000 as 100,000, and more than 10,000
  subjects is an error. `facts` likewise fails instead of writing more than
  100,000 facts; collect fewer schemas to stay below it.

## Share or serve a snapshot

```sh
schemagraph graph --format html > report.html
schemagraph serve --graph graph.json
```

The HTML report is a single offline file with search, a selected object, bounded
neighbors, and analysis evidence. It embeds the catalog-derived names and graph
metadata; share it with the same audience as the graph snapshot.

`serve` provides JSON-RPC MCP tools over stdin/stdout: `query`, `impact`, `explain`,
`path`, `diagnostics`, `search`, `dead`, `cycles`, `lint`, `stats`, and `unused`. It loads
one graph at startup and exposes no database connection or arbitrary file-reading
tools. Configure the MCP client to launch the command above. The tool results
preserve the CLI analysis contract and explicit result/traversal limits. Each
result carries its JSON report once, as compact JSON with sorted keys in its
single text content block (`content[0].text`); there is no `structuredContent`,
so parse the text. Unless an MCP bound below cuts it, the report is the same JSON
value that the CLI command prints with the same options (the CLI pretty-prints
it). `query` and `impact` return their default JSON; `--format
language-traversal` is CLI-only.

MCP bounds lists that the CLI prints in full. `stats`, `cycles`, and
`diagnostics` accept `max` (default 1024, at most 10000) and keep the first
`max` usage entries, cycles, or analysis records (`objects`) in CLI order. Only
a cut result adds `truncated: true`; `cycles` also adds the full count as
`total`, while `stats` `totals` and `diagnostics` `summary` always count every
entry. A `notFound` result lists at most 64 `candidates` and, when cut, adds
`candidatesTotal` and `candidatesTruncated: true`; ask again with a
schema-qualified id.

Numeric arguments are never clamped. On every tool, an integer outside its
declared range, such as `max` above 10000 or a negative `depth`, returns an
`isError: true` result whose text is `{"error": "…"}` with the allowed range,
so the agent can retry with a valid value. Arguments of the wrong type, unknown
arguments, unknown tools, and malformed requests are JSON-RPC errors (-32602).

Start with `search` when the exact id is unknown. Its default `names` detail
lists ids only; request `summary` for the candidates you need. The `dead` tool
uses only the retention policy given explicitly when the server starts
(`serve --config policy.toml --retain <glob> --as-of YYYY-MM-DD`). Unlike the
`dead` command, `serve` does not read `schemagraph.toml` from its working
directory, because the MCP client chooses that directory; tool arguments never
name a file. Search `kind` labels are case-insensitive.
`review` is not exposed because it compares two snapshots and the server holds one.

The server also lists two read-only resources: `schemagraph://graph/summary`
(vertex and edge counts by kind, schemas, and limitations) and
`schemagraph://skill` (the output contract printed by `schemagraph skill`).
Other URIs are rejected with the MCP resource-not-found error.

Since v0.4.2, stdin remains responsive while a single worker
executes tool calls. Use a fresh request ID for each call in the session. To
cancel an active or queued call, send the same request ID
(including its string/number type) in an MCP notification:

```json
{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"query-42"}}
```

The cancelled call produces no response, in accordance with the
[MCP cancellation protocol](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/cancellation).
Other calls and `ping` remain usable. Malformed, unknown, and completed request
IDs are ignored; initialization cannot be cancelled. A completion that wins the
race may still return its response. At most 16 tool calls can be active or queued;
requests beyond that bounded capacity
receive a server-busy error, and duplicate active IDs are rejected.

`query`, `impact`, and `path` observe cancellation within traversal. Other tool
reports check at request boundaries; sorting, serialization, and blocked output
I/O are not preempted. Responses can arrive out of request order, so match them
by ID. Closing stdin drains accepted requests before shutdown; send cancellation
notifications first if those requests should be abandoned.
