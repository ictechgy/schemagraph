# schemagraph

<img src="icon.png" alt="schemagraph owl" width="72" height="72" align="right">

Before you change a table or column, schemagraph traces the views, routines, and triggers that depend on it. [한국어](README.ko.md)

## 30-second quick start

Run the demo in an empty directory with `sqlite3`. Install with Cargo below or skip the build with a [prebuilt binary](INSTALLATION.md#choose-an-artifact).

```sh
cargo install --git https://github.com/ictechgy/schemagraph --tag v0.12.0 --locked schemagraph-cli
sqlite3 shop.db 'CREATE TABLE orders(id INTEGER); CREATE VIEW sales AS SELECT id FROM orders;'
schemagraph scan sqlite:shop.db
schemagraph impact main.orders --format agent
```

```text
[IMPACT] main.orders | reached:1 | depth:1
```

This first line counts one direct dependent. The next line identifies the view as `d1 view main.sales`.

| Tool | Use it to | What it can miss |
| --- | --- | --- |
| `grep` | Find `orders` in files, including SQL strings | Indirect dependencies and definitions stored only in the database |
| SQL LSP | Jump to definitions and references in your editor | Coverage depends on the server, dialect, and connected catalog |
| schemagraph | Follow foreign keys and SQL references across a saved catalog | Runtime SQL and application queries outside the scan |

**Working across application code and SQL?** Start with [isthmus](https://github.com/ictechgy/isthmus). schemagraph is its SQL / DB catalog & routine engine. isthmus matches [catalog declarations](ANALYSIS.md#export-declarations-to-isthmus) to queries in your code.

## Explore the snapshot

`scan` saves `graph.json` in the current directory. Run these commands offline after the example above, or add `--graph <path>` to select another snapshot.

```sh
schemagraph query main.sales
schemagraph impact main.orders --format json
schemagraph graph --format html > shop.html
```

- **Follow a dependency.** `query` looks in both directions. `impact` follows dependents. In JSON, follow `via` back along a shortest path to the starting object.
- **Keep agent output short.** `impact` accepts one subject in agent mode. `review <before> <after> --format agent` summarizes catalog changes. Both show up to 20 entries, one per line, plus a header and counts for omissions or known gaps when present. Use JSON for the details.
- **Check coverage.** Look at `limitations` for collection or parsing gaps and `truncated` for result limits. Budgeted traversals also report `complete` and `truncationReasons`. A name assembled at runtime can leave a dependency unresolved.

For a larger example, load [the SQLite fixture](Fixtures/sqlite/basic.sql) with `sqlite3 shop.db < Fixtures/sqlite/basic.sql` from a fresh checkout, then repeat the scan and run `schemagraph impact main.customers`.

<details>
<summary>Installation, release channels, and older versions</summary>

This guide targets **0.12.0**. Check `schemagraph --version` before using agent output. GitHub binaries, [Cargo packages](INSTALLATION.md), and [Maven artifacts](MAVEN.md) ship separately. When installing from a checkout, run `cargo install --path engine/cli --locked`.

See the [release notes](RELEASE-NOTES.md) for breaking changes and the [channel history](RELEASE-NOTES.md#publication-channels) for gaps on crates.io (0.7.1, 0.8.0, 0.8.1). Earlier milestones include [request cancellation](ANALYSIS.md#trace-a-dependency) (0.4.2), Go probe `--url-env` (0.4.3), and the [review Action](REVIEW-ACTION.md) (v0.5.0).

</details>

## Database support

| Database | Native reader | JDBC probe | Go probe |
| --- | --- | --- | --- |
| SQLite | Yes | Bundled driver | Yes |
| PostgreSQL | Yes | Bundled driver | Yes |
| MySQL / MariaDB | Yes | External MySQL driver | Yes |
| SQL Server | — | Bundled driver | Yes |
| Oracle | — | External Oracle driver | Yes |
| H2 | — | Bundled driver | — |
| Db2 LUW | — | External IBM JCC driver | — |
| Informix | — | External Informix driver | — |
| Other JDBC databases | — | Metadata baseline, with a compatible driver | — |

Scan SQLite (`sqlite:PATH`), PostgreSQL (`postgres://…` or `postgresql://…`), and MySQL or MariaDB (`mysql://…`) directly. MySQL X Protocol (`mysqlx://`) is unsupported. For other databases, [use a probe](#probes). See the [verified support matrix](SUPPORT-MATRIX.md) for dialect and driver coverage.

**Remote databases.** The defaults allow plaintext fallback and skip certificate verification. For a verified connection, set `sslmode=verify-full` (PostgreSQL) or `ssl-mode=VERIFY_IDENTITY` (MySQL/MariaDB).

<details>
<summary>Native TLS modes and connection warnings</summary>

The native readers use TLS 1.2 or 1.3 and built-in Mozilla roots. Add a private CA with `sslrootcert=/path/ca.pem` or `ssl-ca=/path/ca.pem`. PostgreSQL also reads `PGSSLMODE` and `PGSSLROOTCERT`.

| PostgreSQL | MySQL/MariaDB | Behavior |
| --- | --- | --- |
| `prefer` | `PREFERRED` | Default. Reconnects in plaintext if the remote server refuses TLS. A failed handshake exits with code 2. |
| `require` | `REQUIRED` | Requires encryption without checking the certificate. |
| `verify-ca` | `VERIFY_CA` | Checks the CA. With sqlx 0.8.6 and rustls 0.23 the certificate must also match the host name. |
| `verify-full` | `VERIFY_IDENTITY` | Requires a trusted certificate matching the host name. |
| `disable` or `allow` | `DISABLED` | Skips TLS. |

Required and verified modes exit with code 2 if the connection fails. Plaintext connections outside Unix sockets and loopback (`127.0.0.0/8`, `::1`, `localhost`) add `connection-not-encrypted:` to the catalog and graph. This records the reader’s own negotiation, covers only the connection to the first hop, and leaves `catalog_complete` unchanged.

</details>

## Commands

`scan` combines foreign keys with `reads`, `writes`, and `calls` from SQL definitions. To [compare snapshots](ANALYSIS.md#review-a-schema-change), use the same logical source ID and collection scope for both catalogs. The [SQLite migration guide](MIGRATION-CAPTURE.md) shows how to prepare the two databases.

```sh
schemagraph scan sqlite:before.db --source-id app --emit-document before.json -o before.graph.json
schemagraph scan sqlite:after.db --source-id app --emit-document after.json -o after.graph.json
schemagraph review before.json after.json --format agent
```

<details>
<summary>Command reference and exit codes</summary>

| Command | Purpose |
| --- | --- |
| `scan <url>` | Collect a catalog and build the dependency graph. |
| `scan --document <path>` | Build a graph from a JSON or NDJSON catalog document. |
| `import <catalog> --format dbt\|query-log` | Attach offline dbt compiled SQL or observed queries to a catalog document ([EXTERNAL-SQL.md](EXTERNAL-SQL.md)). |
| `graph --format mermaid\|json\|dot\|html` | Render the graph at `--level schema\|object\|column`. |
| `search <pattern>` | Find vertices by case-insensitive name substring or `*`/`?` glob. `--detail summary` adds kind and neighbor counts. |
| `query <name> --depth N` | List dependencies and dependents, with supporting edges. |
| `impact <name>` | Trace dependents that may be affected by a change. |
| `impact <name>… --format language-traversal` | Trace several subjects in one pass as an isthmus `language-traversal` document (`query --direction` for one direction). |
| `impact <name> --format agent`, `review … --format agent` | Summarize up to 20 dependents or catalog changes for coding agents. |
| `cycles` | Report dependency cycles and self-loops. |
| `dead` | Report unreachable view/routine candidates, with declared retention roots and suppressions. |
| `diagnostics` | Show analysis status and locate unresolved references or unsupported SQL. |
| `explain <name>` | Show direct dependencies and the catalog or SQL evidence for each. |
| `path <from> <to>` | Find shortest dependency paths within explicit traversal budgets. |
| `review <before> <after>` | Combine catalog changes with dependent impact and comparison coverage. |
| `lint` | Inspect FK index prefixes and declared types, missing primary keys, duplicate-index candidates, and unresolved/ambiguous references. |
| `merge <documents>…` | Combine independently parsed DB catalogs under distinct source IDs. |
| `openlineage --namespace <uri>` | Export column lineage as OpenLineage RunEvents (NDJSON) for data catalogs. A merged graph names each source's datasets separately (`--source-namespace`, `--source-database`). |
| `facts --document <path>` | Export SQL `relation-decl` facts for isthmus. Graph-backed declarations carry the vertex ID in `symbol.usr`. |
| `serve` | Expose read-only MCP tools and resources over one preloaded graph. |
| `unused` | List tables and indexes with zero observed reads and flag gaps in the evidence. |
| `stats` | List collected usage evidence and collection coverage. |
| `rules --config <path>` | Check dependency edges against TOML rules. |
| `diff <old> <new>` | Compare two graph snapshots or two JSON/NDJSON catalog documents. |
| `skill` | Print the output contract and usage guide for coding agents. |
| `document-capabilities` | Report supported catalog versions, features, and formats. |

Use `schemagraph <command> --help` for options. With `--strict`, `cycles`, `dead`, `rules`, and `diff` print their findings and exit **1** if any are present. An unresolved name in `query` or `impact` yields **1**, or **64** with [`--format language-traversal`](ANALYSIS.md#trace-several-subjects-as-a-language-traversal-document). Usage and engine errors exit **2**.

`scan --inferred` suggests undeclared `*_id` references. Declared foreign keys take precedence. These suggestions stay separate from dependency queries and rule checks.

</details>

## Interpreting results

- **Application SQL.** Include files with `--sql-dir`, [import dbt SQL or query logs](EXTERNAL-SQL.md), or [declare entry points](ANALYSIS.md#declare-application-entry-points) with `--retain`. A database scan alone cannot see every caller.
- **Unreachable objects.** `dead` lists views, materialized views, functions, procedures, and packages unreachable from retention roots. Tables are excluded. Check external callers before considering removal. For ambiguous calls, `dead` treats each entry in `candidates` as a possible call target while `query` and `impact` follow resolved edges only.
- **Usage.** Missing `usage` means no observation was collected. `reads: 0` means zero reads in the window starting at `since`. Check the observation window and whether statistics were enabled before drawing conclusions. For PostgreSQL routines, `reads` counts calls. Snapshot diffs ignore counter changes.

See the [analysis guide](ANALYSIS.md) for column lineage, diagnostics, and traversal limits, and the [accuracy corpus](ACCURACY.md) for SQL cases checked against real catalogs.

## Architecture rules

To block writes from reporting to core, save this as `schemagraph.toml` and run `schemagraph rules --config schemagraph.toml --strict` against your graph.

```toml
[[rule]]
name = "reporting must not write to core"
from = "reporting.*"
to = "core.*"
kinds = ["writes"]
```

`*` spans dots and can match columns. `?` matches one character. Use `--level object` to count each object pair once per edge kind, or `--level schema` with schema names as patterns. Omit `kinds` to check every dependency kind. If `checked: 0` appears, no rules ran.

## Probes

Probes collect metadata and SQL text. The Rust engine parses SQL, builds the graph, and runs queries. The JDBC driver determines which tables, columns, keys, indexes, and routines are visible. Access to bodies and usage data varies by database and permissions.

<details>
<summary>JDBC with JDK 17 and Gradle</summary>

```sh
gradle -p probe shadowJar
java -jar probe/build/libs/schemagraph-probe-all.jar \
    --url jdbc:sqlite:/path/to/database.db -o catalog.json
schemagraph scan --document catalog.json -o graph.json
```

For external drivers, pass `--driver /path/to/driver.jar` and, if needed, `--driver-class`. Use `--user` and the `SG_DB_PASSWORD` environment variable for credentials. Limit collection with `--schema app,reporting`. See the [Db2 LUW and Informix guide](IBM.md) for IBM drivers.

</details>

<details>
<summary>Go without a JVM</summary>

Use a [compatible Go toolchain](probe-go/go.mod) and export `SG_DATABASE_URL`. The probe reads the URL from the environment so credentials stay out of command arguments.

```sh
(cd probe-go && CGO_ENABLED=0 go build -o schemagraph-probe-go .)
./probe-go/schemagraph-probe-go --url-env SG_DATABASE_URL -o catalog.json
schemagraph scan --document catalog.json -o graph.json
```

The probe accepts `sqlite:`, `postgres://`, `mysql://`, `oracle://`, and `sqlserver://` URLs. A database in a MySQL URL limits collection to that schema unless `--schema` overrides it.

</details>

<details>
<summary>Catalog formats and file safety</summary>

Both probes default to JSON and catalog version 1. Use `--format ndjson` to stream one schema at a time, or `--document-version 2` for producer metadata and required features. `scan --document` detects the format and rejects unknown required features or incomplete v2 streams. The normalized catalog and graph still reside in memory. See the [catalog contract](CATALOG.md) and [memory benchmarks](PERFORMANCE.md).

For regular files, both probes write to a temporary file in the destination directory, sync it, then replace the destination. An interruption can leave a temporary file beside the previous output. The probes reject the source SQLite file and its `-wal` and `-shm` files as destinations. Use `-o -` for stdout. Pipes, devices, and `/dev` paths lack this protection.

</details>

## Development

```sh
cargo fmt --manifest-path engine/Cargo.toml --all -- --check
cargo build --manifest-path engine/Cargo.toml --locked
cargo test --manifest-path engine/Cargo.toml --locked
Scripts/verify-fixtures.sh
```

The [CI workflow](.github/workflows/ci.yml) also checks crate packaging, both probes, and database fixtures. Local fixture checks need SQLite, PostgreSQL tools, Docker, and the probe toolchains. Check for skip warnings even when the script succeeds.

Read the [contribution guide](CONTRIBUTING.md) and [agent instructions](AGENTS.md). The [design](DESIGN.md), [implementation notes](HANDOFF.md), and [competitive review](COMPETITIVE-ANALYSIS.md) provide background. This English README is the reference for translations.

## License

Choose [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE). Third-party drivers retain their own licenses.
