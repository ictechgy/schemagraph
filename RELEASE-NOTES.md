# Unreleased

# schemagraph 0.12.0 - 2027-01-02

- Align MCP server to the 9-tool common MCP v1 standard: add `mcp` alias for `serve` and `--graph-file` alias for `--graph`, `2025-11-25` unknown-version fallback, `-32700` oversized frame error, and dual `structuredContent` output.

# schemagraph 0.11.0 - 2027-01-01

- `impact` and `review` accept `--format agent`: compact text with one object per line, at most 20 lines, and counts of omitted objects and limitations. The default output is unchanged.

# schemagraph 0.10.1 - 2026-12-30

- MySQL, MariaDB and Db2 routine bodies no longer lose statements while reporting `complete`. `review --require-complete` could pass a change that broke such a routine.
  - `DECLARE` ends at its `;` (so does Informix `DEFINE`). `REPLACE`, labeled `LOOP`, `WHILE … DO`, `REPEAT` and `BEGIN` blocks after it are read. A statement the extractor does not know (`LOAD DATA`, `PREPARE`) makes the body `partial`.
  - The first statement of a `DECLARE EXIT|CONTINUE|UNDO HANDLER FOR …` is read. A handler whose condition or action cannot be read makes the body `partial`.
  - Calls and subqueries in Informix `LET v = …` (also `LET a, b = …`) and in Db2 `SIGNAL`/`RESIGNAL … SET MESSAGE_TEXT = …` are read.
  - Temporary-table lineage inside a `REPEAT` loop is `partial`, as in the other loops.
- `ON CONFLICT … DO UPDATE` and `ON DUPLICATE KEY UPDATE` record column `writes`, `reads` and `derives-from`. Before, the body was `complete` without them, so `impact` and `review` missed a column that only the update part used. `EXCLUDED`, `VALUES(column)` and MySQL row aliases are traced to the INSERT source.
- A statement repeated after its temporary table changed is analyzed again, so the later source is no longer lost.
- A T-SQL call that names another database (`otherdb.dbo.f(1)`, `EXEC otherdb.dbo.p`) no longer links to a local routine with the same name. The body is `partial` with `SG_CROSS_DATABASE`, also when the document does not say which database it describes.
- `UPDATE`, `DELETE` and `MERGE` on an inline view (`UPDATE (SELECT … FROM t) SET …`) record `writes` to the relation when the view has only one. With several, the body is `partial` with `SG_DML_TARGET_SHAPE`. The view's `reads` stay when the relation is named with its database.
- A routine or trigger with diagnostics that mean a missing dependency adds one limitation with the count of each code, unless another limitation already states them. `query` and `impact` therefore show that the result may be incomplete.
- Function calls in T-SQL `PRINT`, in `TABLESAMPLE` and in the arguments of a function in `FROM` (`generate_series(1, s.f(1))`) are recorded, so `dead` no longer reports those functions.
- Long `JOIN`, `FROM` and `WITH` lists no longer copy every earlier relation at each step. Column resolution stops after 100,000,000 name comparisons per object, counting qualified names and the columns `*` copies; the object is then `partial` with `SG_SCOPE_LIMIT`, and relations and calls are still recorded.
- An ambiguous reference lists at most 64 `candidates`. A longer list is cut and carries `candidatesTotal` and `candidatesTruncated: true`; `dead` keeps the omitted overloads by name, kind (relation or routine) and, in a merged graph, source. A graph file written before this limit is cut when it is written again. An older engine that reads such a graph file does not know the list was cut, so use this version or later for `dead`.
- **Rust source change.** `schemagraph_core::Diagnostic` has a new field `omitted_candidates`, and `schemagraph_export::diagnostics::DiagnosticDoc` has `candidates_total` and `candidates_truncated`. Code that builds them with a struct literal must use `Diagnostic::new(…)` or end the literal with `..Default::default()`; both types now implement `Default`. In JSON the new keys are optional.
- The `--cache-dir` format changed; older entries are ignored and rebuilt.

# schemagraph 0.10.0 - 2026-12-27

- SQL and procedural bodies no longer report `complete` for work the analyzer did not see:
  - A variable written by `SELECT … INTO`, `RETURNING … INTO` or an `OUT` argument loses its known text, so later dynamic SQL built from it is counted instead of folded into a stale statement.
  - Explicit cursor queries, SQLite trigger `WHEN` conditions and table functions in `FROM` are read as dependencies.
  - MySQL and MariaDB bodies follow the server's lexical rules for `#` and `-- ` comments and backslash escapes. Executable comments (`/*! … */`) and quoting that depends on `sql_mode` make the body `partial`.
  - Unquoted names fold and quoted names stay exact in routine and trigger bodies too, as views already did (Oracle, Db2, PostgreSQL).
  - `DROP`, `ALTER` and `RENAME` statements in a body are `writes`. A temporary table hides a catalog table only in the statements after its declaration.
  - `nextval('…')`, `seq.NEXTVAL`/`CURRVAL` and `NEXT VALUE FOR seq` record `uses-sequence` edges in bodies and column defaults. Ambiguous overloads in a default keep their candidates in the limitation. A quoted `"nextval"`, or an alias whose relation has a column of that name, is a column read.
  - Output targets qualified by a block label or routine name (`INTO blk.v`), and every variable of a multi-variable T-SQL `DECLARE`, are tracked like unqualified ones.
  - A PostgreSQL call that shares a built-in function's name is matched by argument count to the user functions the `search_path` reaches. When the built-in could also accept it, the call is `partial` with candidates. Views, column defaults, quoted lowercase names and `nextval`/`currval`/`setval` follow the same rule. Sequence functions also compare written argument types: `setval(regclass, regclass)` can only be a user function, and a user overload is ruled out only when it cannot take the argument (domains, polymorphic types and `VARIADIC` element types stay). An unqualified type name such as `regclass` is not trusted when the declared `search_path` puts another schema before `pg_catalog`. Text passed to a user function that the built-in cannot replace (`setval('s.q', true)`) is not a sequence use; `'s.q'::regclass` still is.
  - Every PostgreSQL routine call is matched by argument count, not only calls that share a built-in's name. A schema-qualified or unqualified call that no collected overload can take (`app.calc(1, 2)` with only `app.calc()`) has no edge and no candidates and makes the analysis `partial`. An overload whose signature the document does not give may take any number of arguments, and it neither hides nor is hidden by an overload in another `search_path` schema. `count(*)` and other `agg(*)` calls pass no argument. A routine in an earlier `search_path` schema hides one with the same signature only when the call passes every parameter: the document does not record parameter defaults, so `calc(1)` keeps both `a.calc(integer, integer)` and `b.calc(integer, integer)` as candidates. A signature written as `()` means no parameters. A call qualified with `pg_catalog` that the built-in cannot take (`pg_catalog.lower(1, 2)`) is unresolved. After a body changes `search_path`, the candidates of a call are only the routines that can take its arguments.
  - In a PostgreSQL view, an unqualified relation, sequence or function name is looked up in every collected schema, because the path the view was created with is not in the document. One match is linked. Several are candidates and the view is `partial`; before, relations and sequences were assumed to be in the view's own schema. Imported queries (`--sql-dir`) still use only the schema given with `--query-schema`.
  - PL/pgSQL `FOR … IN` reads `INSERT`, `UPDATE`, `DELETE` and `MERGE … RETURNING`, the bounds and step of an integer range, and cursor arguments; `FOREACH` reads its array. The operand of `CASE`, the arguments and `USING` options of `RAISE`, the arguments of `OPEN cursor(…)`, and the row count of `FETCH` and `MOVE` with or without a direction word (`MOVE (f(1)) FROM c`) are read too. A comment before the source of a loop does not hide it. A form that cannot be read is counted as not extracted. Everything between `DECLARE` and `BEGIN` is a declaration, so a variable named `print` or `open` keeps the calls in its initial value. `PRINT`, `THROW` and the other T-SQL-only statements are recognized only in SQL Server; elsewhere `print(x)` is a call.
  - PostgreSQL names keep a no-break space or other non-ASCII space at either end. Names that start with `#` are temporary tables only in SQL Server.
  - An output list after `INTO` is read before the next clause is looked for, so a target named `returning` or `from$alt` loses its known text. `$` and non-ASCII characters are part of a name, never a keyword boundary. In PL/pgSQL, whatever follows the target belongs to the statement (`SELECT INTO v (s.f(1)) + 1`, `INSERT … RETURNING 1 INTO v + s.f(1)`), and removing the `INTO` clause keeps the line break that ends a comment before it. A target that cannot be read makes the routine `partial`. A `$` inside a name (`alt$x$`) does not open a dollar quote. A PostgreSQL name may hold any non-ASCII character, including combining marks and emoji. PostgreSQL and SQL Server text ends a `--` comment at CR, LF or CRLF; other dialects end it at LF only, as SQLite does. `[name]` is a quoted name only in SQL Server and SQLite; elsewhere brackets are arrays, so `ARRAY[[1]]` no longer hides the statements after it. Calls and subqueries in the subscript of an assignment target (`v[s.f(1)] := 22`) are read, and a comment after a `USING` argument no longer hides the next argument. Nested block comments have no length limit; a PL/pgSQL or T-SQL body with an unclosed one is `partial`.
  - A PostgreSQL routine that does not declare `search_path` may run under one whose schemas hold a domain named `regclass` or `text`. An unqualified type name in such a routine no longer rules out a user overload: the call is `partial` with candidates. The same holds for a declared path that does not list `pg_temp`, because the server then searches the session's temporary schema before `pg_catalog`. `::pg_catalog.regclass`, or a path that lists `pg_temp` after `pg_catalog` (`pg_catalog, s, pg_temp`), keeps the built-in.
  - PL/pgSQL and PL/SQL variables keep quoted spelling (`sql_cmd` and `"SQL_CMD"` are different variables), and an output passed by name (`arg => v`) clears the value of `v`. Parentheses around an output argument and PostgreSQL `U&"…"` names are read; an argument that is neither a name declared in the body nor a literal clears every tracked value. PL/pgSQL `ALIAS FOR` names share the value of their target, including names that match a statement (`open`) or a value keyword (`"user"`). A qualified variable (`blk.v`) in dynamic SQL is not followed.
  - A PostgreSQL column default looks for an unqualified function in every collected schema, reads `VARIADIC` arguments and links every `'…'::regclass` sequence. An unqualified sequence held by several schemas gets a `uses-sequence` edge to each of them and an incomplete analysis. A call the built-in of that name cannot take (`lower('x', 2)`, `nvl(1, 2)`) is unresolved when no user function matches. A user function is neither linked nor a candidate when it cannot take the number of arguments, even if it is the only one collected or is recorded as taking no arguments, and a quoted name such as `"LOWER"` is never the built-in. Defaults of MySQL and MariaDB text, `ENUM` and `SET` columns that do not parse are string literals (`pending review (manual)`), not failed expressions, and MariaDB `nextval(s.q)` links its sequence. In a `mysql` document without sequences, text such as `nextval(manual)` in such a column is a literal too, whatever its comments contain. A default that cannot be read or resolved gives its column a `column-default` analysis that is not `complete`; `review` then reports `analysisPartial: true` and `complete: false`, refuses to write a baseline, and exits 2 with `--require-complete`.
- A graph projected with `--level object` keeps the candidates of column defaults and triggers in the analysis of the object that owns them, so `dead` on that graph still protects the functions. A view with triggers keeps one `fires` edge to itself there, because its triggers keep it and what they call in use; `cycles` and `rules` ignore that edge. A function called by the column default of a view stays in use there even when nothing reads the view. Which edges come from a default is decided by the kind and layer of the evidence, not by its text. `dead` no longer counts ambiguous sequences or relations as ambiguous routines.
- The `--cache-dir` key separates every field of a catalog entry, so a schema `public` with a function `x.lower` and a schema `public.x` with a function `lower` never share a cached result.
- **Edges removed (narrowing).** A PostgreSQL routine without a declared `search_path` links an unqualified name only when exactly one collected schema has it. With several, no edge is created and the body is `partial` with the candidates listed. Before, the routine's own schema was assumed.
- Foreign keys match relation and column names with the case rule the document proves (SQLite ASCII, `lower_case_table_names`, a `_CI` collation) when a single candidate exists. An implicit composite foreign key (`FOREIGN KEY(x, y) REFERENCES p`) pairs with the parent key in key order. When the column counts differ, column edges are withheld and reported.
- A sequence or type with the same name as a table gets its own vertex (`s.t@sequence`, `s.t@type`) instead of disappearing. A column whose `data_type` names a collected type records a `uses-type` edge.
- `review` fingerprints cover the raw definition text before and after the change, so an approval no longer covers a later edit that leaves the parsed structure unchanged. **Baselines and waivers made with an older version no longer match; regenerate them.** They also use the routine that owns the vertex id when a MySQL function and procedure share a name, record which snapshot the id belongs to, and always include the schema, name and kind of the owning object and the signature and language of a routine. An approval for a function or type therefore never covers a procedure or table with the same name. A catalog dependency change also includes the kind, schema, name, signature and column of the object its target resolves to, so approving a row that omits the target signature never covers the same row pointing to another overload. The SARIF key is now `schemagraph/v5`.
- The JDBC probe reads SQLite foreign-key declarations as whole tokens, so declaration text inside a string, comment or quoted name is ignored.
- `diff` and `review` treat an empty routine signature like an omitted one. A new catalog dependency that omits the signature is resolved in the snapshot that contains it, then traced from the same overload in the older snapshot. Dependency rows whose ends resolve to the same objects are equal however the signature is written. Identical rows still count as a change when the overload they resolve to is a different one or the object changed kind (a table replaced by a view). Writing the kind of an unchanged target is not a change.
- `scan --source-id` on a document without a context records `catalog_complete: false`, because a label does not prove that collection was complete.
- `--format language-traversal` lists a repeated subject once (with a `duplicate-root:` limitation), orders ties by UTF-16 code units, and reports `depth-limit` when `--depth` cuts a path. It keeps the consumer's bounds: depth 128, 10,000 roots, 100,000 reached vertices. `facts` fails instead of writing more than 100,000 facts.
- MySQL and MariaDB functions and procedures with the same name keep their own parameters in all three collectors. A MariaDB `UNIQUE` and `FOREIGN KEY` with the same name stay two constraints. The Go probe marks the catalog incomplete when routine parameters cannot be read.
- The JDBC probe reports MySQL and MariaDB routines like the other two collectors: `OUT` and `INOUT` parameters are in the signature, types keep their length (`varchar(20),int`), the language is `sql`, and MariaDB usage statistics are read. Vertex ids of routines with parameters change in JDBC snapshots.
- Oracle triggers are attached to the table's owner instead of the trigger's owner. A trigger owned by another schema keeps its `fires` edge but not its body, whose unqualified names belong to the trigger owner. These, schema or database triggers, and triggers on uncollected tables are counted and mark the catalog incomplete.
- The Go probe keeps SQL Server schemas named `SYSTEM` or `PUBLIC`, keeps `[a].[b.c]` and `[a.b].[c]` apart, and continues past a module whose definition is `NULL` (encrypted, or no `VIEW DEFINITION` permission), which it counts.
- The JDBC probe takes columns only from the exact table: `A_B` no longer receives the columns of `A1B`. For SQLite it reads primary-key columns and order from the catalog, so `PRIMARY KEY(id DESC)` keeps its position, and names the database `main`.
- The Go and JDBC probes exit 2 when a SQLite file cannot be read (not a database, corrupt, locked) instead of writing an empty catalog with exit 0. An existing output file is left as it was.
- Go probe errors and limitations redact credentials (`//user:password@`, `password=`, `pwd=`, `secret=`, `token=`). The JDBC probe covers the same shapes.
- Both probes write the output through a temporary file that only its owner can read. The final file keeps the previous permissions, or the default ones when it is new.
- `scan --sql-dir` does not follow symbolic links and stops with an error past 64 directory levels, 20,000 files or 256 MiB. Skipped build directories and links are counted in a limitation. Imported files and `--sql-dir` files must be regular files, so a FIFO in their place is refused instead of blocking the command. A graph may still be piped. Catalog documents and both `diff` inputs are read twice, so they must be regular files too; a pipe is refused at once with exit 2. Graphs and catalog documents may be at most 4 GiB.
- A version 1 catalog document that contains `required_features` is rejected, as `schemas/catalog-v1.schema.json` says; only version 2 negotiates features. `lower_case_table_names` accepts only 0, 1 and 2, in JSON documents and in both the first and the last NDJSON record.
- Two constraints of one table may share a name when their kinds differ (MariaDB `UNIQUE` and `FOREIGN KEY`). The key constraint keeps the id, the other becomes `t.name@fk`, and `diff` and `review` report it when only the foreign key is dropped or retargeted.
- Records of one table that share a name and kind are all compared instead of overwriting each other. Constraints get separate vertices (`t.name@fk-2`), and `review` reports `complete: false` when any catalog records share an identity, so `--require-complete` exits 2.
- `diff` and `review` match objects and routines by schema, name and kind before vertex id. Dropping a table no longer reports the sequence of the same name as removed because its id moved from `s.q@sequence` to `s.q`; a changed object whose id moved carries `oldId`.
- Vertex ids no longer depend on the array order of a catalog document. When a sequence, type, synonym or routine shares a name, a fixed kind order decides which one keeps the id without `@kind`.
- The JDBC probe reads SQLite foreign keys from `PRAGMA foreign_key_list`, as the other two collectors do. Two foreign keys to one table stay two constraints, an omitted target column stays empty, and unnamed keys are called `{table}_fk_{id}`, or the next free number when the DDL gives that name to another key. A declared name goes to the key with the same child columns, parent and target columns. **Ids of unnamed SQLite foreign keys can change in JDBC snapshots.** For other databases, unnamed foreign keys whose rows the driver interleaves are counted in a limitation instead of being joined by guess.
- Oracle and Db2 body names match a catalog name exactly after the dialect's folding. `"t"` no longer links to `T`.
- A schema-qualified call to a user function named like a built-in (`app.lower(x)`) records a `calls` edge. A parameter declared after a comment keeps its `OUT` mode, T-SQL parameters follow the spelling of their first declaration, and quoted or non-ASCII cursor names are read.
- Cached body results are recomputed when the columns of a table in another schema change or when a new object splits an id.
- The review Action and `Scripts/capture-migration.py` start their child processes with an empty standard input.
- `facts` on a catalog collected with a schema filter (`--schema`, or the probes' schema options) adds a `catalog-coverage:` limitation naming the requested schemas. The collector only proves completeness inside the filter, so isthmus now reports uses of relations in other schemas as `relation-use-without-decl-unverified` warnings instead of errors. No `limitationScopes` entry is added, because the unscanned relations cannot be listed as channels. The limitation is added whenever a filter was recorded, even when the filter names every schema the database has, because the catalog does not record which schemas existed outside it; the native MySQL/MariaDB reader records the database named in the URL as the filter, so its facts always carry the limitation (other databases on the server can be named with `db.table`).
- `facts` omits relation and column declarations whose schema, object or column name is empty or contains control characters (C0, DEL, C1, U+2028, U+2029), and column declarations whose name is only whitespace (including NBSP and U+FEFF). isthmus rejects such a name with exit 2 for the whole join, so one odd identifier no longer blocks every other declaration. Declarations omitted because of their schema name are counted in a `catalog-coverage:` limitation, because an unqualified use may name them. Declarations omitted because of their own name are counted in an `unexchangeable-identifiers:` limitation, which does not downgrade undeclared-use errors: isthmus applies the same rule to uses, so no valid use can name them. A relation whose name is only whitespace is still declared, because its `schema.name` channel is accepted.
- `facts` on a SQLite catalog also declares the reserved relations an application can query but the collector leaves out of the catalog and graph: `sqlite_schema` and `sqlite_master` in every schema, `temp.sqlite_temp_schema` and `temp.sqlite_temp_master`, and `sqlite_sequence` in a schema whose table DDL uses `AUTOINCREMENT`. Their facts carry `symbol.qualifiedName` without `symbol.usr`, because they are not graph vertices and must not be passed to `impact`. Each carries an empty `dataContract` (`fields: []`) with the limitation `reserved SQLite relation: fields were not collected`, so `isthmus diff --contracts` of two identical documents still reports `no-changes-observed`. `sqlite_schema` and `sqlite_temp_schema` exist only from SQLite 3.33.0, so an application on an older SQLite runtime gets a false match for them. An application that uses none of the reserved relations gets one `relation-decl-without-use` warning per reserved relation; these are not dead-schema candidates. When tables have no collected DDL (the JDBC probe), `sqlite_sequence` cannot be determined and a `sqlite-system-relations:` limitation says so. `sqlite_stat*` tables depend on `ANALYZE` history and are not declared. Previously isthmus reported every use of `sqlite_master` or `sqlite_sequence` as an undeclared-relation error.
- The JDBC probe compares PostgreSQL and MySQL/MariaDB system schema names case-sensitively, like the native readers and the Go probe. Before, user schemas such as `"PG_x"`, `"INFORMATION_SCHEMA"` (PostgreSQL) or `MySQL` (MySQL with `lower_case_table_names=0`) were dropped only by the JDBC probe.
- `COPY t [(columns)] FROM …` in a routine, trigger or `--sql-dir` file records a `writes` edge to `t`, and `COPY t TO …` records a `reads` edge; `COPY (query) TO …` already read the query's relations. A column list (`COPY t (a, b) TO|FROM`) also records column `reads`/`writes` like the column list of a `SELECT` or `INSERT`; without a list every catalog column is the target, as with `SELECT *`. COPY FROM also adds the `SG_DML_COPY` diagnostic and keeps the body `partial`, because the loaded values come from external data and have no traced source. Previously both forms left the body `complete` with no edge, so loaders disappeared from `impact`. `COPY … FROM STDIN` inside PL/pgSQL is not valid SQL there and stays an unextracted statement.
- The native SQLite reader keeps user objects whose names merely look like the reserved prefix, such as `sqlitex_users` or `SQLiteVersion`. The filter `NOT LIKE 'sqlite_%'` treated `_` as a one-character wildcard (and LIKE ignores ASCII case), so those tables and their triggers disappeared while the catalog was still declared complete. Only names that start with `sqlite_` (ASCII case-insensitively, as SQLite reserves them) are skipped now.
- The native SQLite reader keeps a view that SQLite cannot compile, such as one that reads a missing table or column, or uses a function or collation the application registers at runtime. SQLite allows creating such views, but `PRAGMA table_xinfo` fails on them, so one such view ended the whole scan with exit 2 (`catalog read failed: … no such table: …`). The view and its definition are now kept without columns, and every other object is collected as before. Only a `SQLITE_ERROR` result counts as a compile failure (primary result code 1, including extended codes such as 257 for a missing collation). Any other error while reading a view still ends the scan with exit 2, as it does for a table: for example `SQLITE_BUSY` (`database is locked`), `SQLITE_LOCKED`, I/O, corrupt-database, out-of-memory and not-a-database errors. One limitation per schema counts the views and names them with SQLite's reason, listing up to 10 and counting the rest: `main: columns of 2 view(s) were not collected because SQLite could not compile their definitions; the views are kept without columns: v_fn (no such function: app_fn), v_table (no such table: main.missing_t)`. Control characters in view names and reasons are escaped as `\u{..}`, and each name or reason is cut after 120 characters and marked with `…`. The limitation marks the catalog incomplete, because the view's columns are unknown, so `facts` adds its `catalog-coverage:` limitation. As for any incomplete catalog, isthmus then reports every undeclared relation use against that database as a `relation-use-without-decl-unverified` warning instead of an error, not only uses of the view (column uses of the view become `column-use-without-decl-unverified`). The view body is still analyzed: references it can resolve keep their edges, and the rest get the usual unresolved diagnostics. A body that reads such a view treats its columns as unknown, because a SQLite table or view always has at least one column: `SELECT *` over it adds `SG_WILDCARD_UNKNOWN` and leaves the body `partial`, instead of a `complete` result that read no columns. The Go and JDBC probes already kept such views, with their own limitation wording (see SUPPORT-MATRIX.md); the engine applies the same column rule to their documents.
- The native SQLite reader keeps a virtual table whose module SQLite cannot connect, such as one created with a module the application registers at runtime (`CREATE VIRTUAL TABLE vec_items USING vec0(…)` from sqlite-vec, or an application's own module). `PRAGMA table_xinfo` fails on such a table with `no such module: …`, so one such table ended the whole scan with exit 2, while the Go and JDBC probes already kept it. The table and its definition are now kept without columns under the same rule as views that SQLite cannot compile: only a `SQLITE_ERROR` result on a table whose definition starts with `CREATE VIRTUAL TABLE` qualifies, and any other error, or any error on an ordinary table, still ends the scan with exit 2. A separate limitation per schema counts these tables, with the same listing, escaping and truncation rules: `main: columns of 1 virtual table(s) were not collected because SQLite could not connect their modules; the tables are kept without columns: vt (no such module: app_mod)`. It marks the catalog incomplete, so `facts` adds `catalog-coverage:` as for views. A view that reads such a table fails the same way and is listed as a view SQLite cannot compile. Virtual tables whose module is built into the reader's SQLite, such as FTS5, are collected as before. Output is only added: the scan used to produce no graph at all.
- The native SQLite reader attaches a trigger to its table when `sqlite_master.tbl_name` uses different ASCII letter case than the table (`CREATE TRIGGER … ON ORDERS` for `orders`), instead of dropping the trigger with a false "missing from the scanned catalog" limitation.
- The native SQLite `inline UNIQUE/CHECK constraints` limitation is added only when a table's DDL contains a `UNIQUE` or `CHECK` keyword token outside strings, quoted identifiers and comments; a column named `checksum` no longer triggers it. The limitation no longer makes the catalog incomplete, because missing inline constraints do not hide relations or columns; `facts` therefore stops downgrading every undeclared-relation error for such databases.
- SQLite bodies (views, triggers) resolve relation names to catalog objects that differ only in ASCII letter case, as SQLite compares identifiers. A trigger writing `INSERT INTO AUDIT …` now records the object-level `writes` edge to `audit` instead of a "missing" limitation. An exact match still wins and several case-only candidates stay unresolved.
- SQLite relation, column, alias, CTE and routine names in bodies (views, triggers, `--sql-dir` and imported query files) fold only the 26 ASCII letters, as SQLite does. The `sqlite3_stricmp` documentation says it uses 'the same definition of "case independence" that SQLite uses internally when comparing identifiers' ([sqlite.org/c3ref/stricmp.html](https://www.sqlite.org/c3ref/stricmp.html)), and that comparison maps only US-ASCII letters (`sqlite3UpperToLower` in the SQLite source). SQLite 3.53.1 answers `no such table: étudiants` when only `ÉTUDIANTS` exists, and keeps a table named with the Kelvin sign `K` (U+212A) apart from `k`. The engine folded these names with Unicode lowercase rules instead, with three effects that this release fixes:
  - **Edges removed (narrowing).** A body that names `étudiants` recorded `reads`/`writes` edges to a table `ÉTUDIANTS` and its columns, and one that names `k` to a table named `K`. These edges named a relation SQLite would not use, so they are removed on documented SQLite semantics, not on counter-corpus evidence of unused objects; such a reference now gets the existing unresolved-relation limitation (`SG_RELATION_UNRESOLVED`, or "missing from the catalog" for trigger and routine targets). A column name compares the same way, so `PRÉNOM` no longer reads a column `Prénom`. `impact` on such a table lists fewer dependents, and `dead`, which reports views and routines, can now report a view as `noDependents` (or `allDependentsDead`) when its only dependents reached it through such an edge. `unused` is unaffected: SQLite catalogs carry no usage counters.
  - **Trigger levels agree.** A trigger whose body names such a variant had no object-level edge (that level already compared ASCII letters only) but kept the column-level edge, for example `writes` to `ÉTUDIANTS_LOG.n` without `writes` to `ÉTUDIANTS_LOG`. Both levels now use the ASCII rule.
  - **Edges added.** SQLite allows `ÉTUDIANTS` and `étudiants` in one schema. Unicode folding made every reference to either one ambiguous, so views, query files and the column level of triggers recorded no edge for it; each reference now resolves to the table SQLite uses.

  Names that differ only in ASCII letter case (`ORDERS` for `orders`, `Étudiants` for `ÉTUDIANTS`) still match, except in routine calls: a call still reaches only a routine whose catalog name equals the call's spelling with its ASCII letters lowercased (`ECHO(x)` reaches `echo`, but `echo(x)` does not reach `ECHO`). The collectors report no SQLite routines, so only hand-written documents are affected. MySQL/MariaDB column names, other dialects and the collectors are unchanged (the native reader, Go probe and JDBC probe already attached triggers by ASCII folding). The body cache format is unchanged. Scoped fingerprints of bodies that name such relations change, and `scan --cache-dir` does not reuse entries written by an older binary, because its cache namespace includes the binary's hash.
- SQLite trigger and DML query-file bodies (`--sql-dir`, imports) ignore ASCII letter case in CTE names at the object level too, as SQLite does and as the column level already did. The object level compared CTE names exactly, so `WITH Recent AS (…) SELECT id FROM recent` also recorded a `reads` edge to a table named `recent`, which SQLite does not read: it uses the CTE (checked with SQLite 3.53.1). That edge is removed on documented SQLite semantics (a narrowing), so `impact` on such a table lists fewer dependents.
- SQLite trigger bodies resolve `NEW.` and `OLD.` columns when the trigger's table name contains uppercase ASCII letters (`"Pedidos"`, or EF Core's `Blogs`). The column level looked that table up by its catalog spelling, which never matched the case-folded relation index, so such a trigger was `partial` with false `relation 'main.Pedidos' is missing` and `transition column 'new.qty' is missing` diagnostics, and lost its column edges from the transition row (`derives-from` from `Pedidos.qty` to `log.n`), although the object-level `reads` edge was recorded. Those column edges are now recorded and the trigger can be `complete`.
- MySQL and MariaDB routine calls (`CALL P_Helper()`, `FN_TOTAL(x)`) resolve to routines that differ only in letter case, because MySQL routine names are case-insensitive on every platform. A routine called only that way is no longer reported by `dead` as `noDependents`, and `impact` includes its callers. Table and view names still match exactly, because their case rule depends on the server's `lower_case_table_names`.
- The Go probe applies the same three SQLite fixes as the native reader: reserved-prefix filtering, case-insensitive trigger attachment, and keyword-token detection of inline UNIQUE/CHECK constraints that no longer marks the catalog incomplete.
- Catalog documents can carry the server's identifier case rules in `context`: `lower_case_table_names` (the raw MySQL/MariaDB `@@lower_case_table_names`, 0–2) and `collation` (the raw SQL Server database collation name). The native MySQL reader, the Go probe (MySQL, SQL Server) and the JDBC probe (MySQL, MariaDB, SQL Server) collect them, and leave them out when the server does not answer. The engine decides what they mean. When `lower_case_table_names` is 1 or 2, or the collation has a `_CI` attribute (Turkish, Azeri and code page 1254 collations excepted), a relation name in a routine, trigger or DML query-file body (`--sql-dir`, imports) that matches no catalog relation exactly gets an object-level `reads` or `writes` edge to the single relation that differs only in ASCII letter case. An exact match still wins, and several case-only candidates stay unresolved. View bodies, `SELECT` query files and column-level edges do not use these rules yet and still compare relation names exactly, so such a reference leaves a view or `SELECT` query file without edges, and a routine, trigger or DML query file without column edges. The SQL Server unresolved-relation message still says that a case-insensitive collation is not assumed, even when the document carries one: for those references, and for a routine or trigger reference that several case-only candidates leave unresolved. Without these fields (older documents, `lower_case_table_names` 0, case-sensitive or binary collations), names match exactly as before. For SQL Server, the 0.9.0 message then names the case-only variant; MySQL has no such message. Both fields are additive in document versions 1 and 2; older engines report them as unknown fields.
- Go and JDBC probe messages (limitations, CLI errors and warnings) are English, matching the engine and native readers since 0.9.0. Conditions, counts and the `track_counts=off`, `track_functions=none` and `performance_schema=OFF` prefixes are unchanged; consumers that matched the earlier Korean text must match the English text. These limitations reach `facts` and isthmus, whose users read English output.
- The JDBC probe collects PostgreSQL partitioned parent tables and foreign tables (pgjdbc reports them as `PARTITIONED TABLE` and `FOREIGN TABLE`), as the native reader and Go probe already did. Their foreign keys, view edges and `facts` declarations no longer depend on which collector scanned the database.
- The JDBC probe skips only the system schemas of the database it reads. A PostgreSQL schema named `system`, `sys` or `mysql`, for example, was dropped without a limitation because one list covered every dialect. PostgreSQL now skips `information_schema` and `pg_*` like the native reader; MySQL/MariaDB, SQL Server, Oracle and H2 use their own lists; unknown dialects keep the previous combined list.
- The JDBC probe attaches SQLite triggers whose `tbl_name` differs from the table only in ASCII letter case, matching the native reader and Go probe.
- CI checks `facts` with the published isthmus-cli 0.14.0 consumer instead of skipping that step as `partial`. `Scripts/verify-bridge-facts.py` adds a schema-filtered case and a `--require-isthmus` flag that turns a skipped consumer check into a failure.
- A DML statement that starts with a `WITH` clause (`WITH big AS (…) INSERT INTO log …`, and the same with `UPDATE` or `DELETE`) is analyzed as DML in every dialect. sqlparser wraps such a statement in a query, so an `--sql-dir` or imported query file took the read-only `SELECT` route: it recorded no `writes` edge to its target and was `partial` with `SG_SET_UNSUPPORTED` (`this query body is not supported for column analysis`), keeping only the column reads of the `WITH` queries. Routines and triggers recorded the object-level `writes` and `reads` edges but no column-level effects, and still claimed `complete`. Both now record what the same statement without `WITH` records, with the `WITH` queries visible to the statement's sources (`SELECT`, `FROM`, `SET` and `WHERE`): for `INSERT` and `UPDATE` the target column `writes` and the `reads` and `derives-from` lineage, for `DELETE` the object-level write. The column reads of the `WITH` queries themselves are kept, including for `DELETE`, whose own `WHERE` clause records no column reads, as for a `DELETE` without `WITH`; such a query file is therefore `complete` instead of `partial` unless its target is named like one of its `WITH` queries (below), and inside `IF` or `CASE` blocks it counts like a plain `DELETE` (no `SG_DML_CONTROL_FLOW`). A database-qualified target that names the collected database (`app.dbo.audit`) is a local write, as it is without `WITH`. A target named like one of the statement's own `WITH` queries depends on the dialect. PostgreSQL and SQLite always modify the catalog table (PostgreSQL's `setTargetTable`: "CTEs don't hide tables (for this purpose)"; checked with PostgreSQL 16 and SQLite 3.53.1), so the target is resolved without the `WITH` queries and only the sources see them. SQL Server resolves the name to the `WITH` query and writes through it to its base table ("Any reference to expression_name in the query uses the common table expression and not the base object"). MySQL also resolves it to the `WITH` query, which shadows a table of the same name (its test suite checks this against a temporary table), and rejects a `WITH` query as the target of `UPDATE` or `DELETE` with `ER_NON_UPDATABLE_TABLE` (MySQL's own test suite, `mysql-test/include/with_non_recursive.inc`). In these two dialects a target proven to name the `WITH` query records neither a `writes` edge nor column effects and adds one `SG_DML_TARGET_SHAPE` per target name, worded for the dialect: `DML target 'dupes' names a WITH query; SQL Server writes through it to a base relation that is not resolved, …` or `…; MySQL rejects a WITH query as an UPDATE or DELETE target (ER_NON_UPDATABLE_TABLE), …`. Names are compared without modelling collations: byte-equal names are the same name; if both names are ASCII, a difference only in letter case is decided by a proven case rule; if either name has a character outside ASCII and the bytes differ, only a comparison of the bytes proves them different. Only MySQL proves a case rule for `WITH` names: `lower_case_table_names` 0 compares the bytes (`memcmp`), and 1 and 2 lower-case both names first, which makes ASCII case-only spellings one name (MySQL's `PT_common_table_expr` and `match_table_ref`). SQL Server documents the collation of database object identifiers (the database collation) and of variables, GOTO labels and temporary tables (the instance collation, or the fixed catalog collation in a contained database; Azure SQL Database compares identifiers with `CATALOG_COLLATION`), but not of `WITH` query names, so `context.collation` (the database collation) decides nothing here and only the exact spelling names the `WITH` query. The object-level `writes` edge stays as before, no column effects are guessed, and a named `SG_DML_TARGET_SHAPE` marks the body `partial` in three cases. First, the names differ only in ASCII letter case in SQL Server under any collation, or in MySQL without `lower_case_table_names`: `DML target 'audit' may name the WITH query 'Audit'; the names differ only in letter case and the case rule for WITH names is not proven (SQL Server does not document which collation compares them); …`. Second, the names are not byte-equal and either has a character outside ASCII, unless MySQL compares bytes: `…; the names are not byte-equal and contain non-ASCII characters, and whether the comparison folds them (letter case, accents, character width) is not proven; …`. This covers the Greek final sigma (`ΑΣ` and `ασ`), full-width (`ａｕｄｉｔ`) and accented (`äudit`) spellings, which `str::to_lowercase` used to call different names, so they recorded a write to the catalog table, a guessed column write and `complete`. Third, every unverified dialect (MariaDB, Oracle, DB2, Informix, H2, `external`) gives any such target `…; this dialect's rule for such targets is unverified; …`. When the spellings differ, the message says `may name the WITH query '…'` and shows both spellings, so each spelling is counted separately. A document with a proven case-insensitive rule (MySQL 1 or 2) counts the spellings of one name that it proves to be a `WITH` query (`dupes` and `DUPES`, or `ΑΣ` and `ασ`) once, lower-casing letter by letter. In a multi-table `DELETE` (MySQL, SQL Server) the names before `FROM` refer to the `FROM` clause, so an alias is replaced by the relation it stands for before the `WITH` name check, as `UPDATE c … FROM audit c` already was: `WITH c AS (…) DELETE c FROM audit c JOIN orders o …` writes `audit`, while `WITH audit AS (…) DELETE x FROM audit x …` deletes through the `WITH` query. This also applies to statements nested in procedural blocks such as `IF 1 = 1 WITH …` or MySQL `IF … THEN WITH … END IF`, whose enclosing statement used to keep the false write. **Edges removed (narrowing).** SQL Server and MySQL routines and triggers recorded an object-level `writes` edge to such a name: either a `references …, which is missing from the catalog` limitation (for example the SQL Server duplicate-row idiom `WITH dupes AS (… ROW_NUMBER() …) DELETE FROM dupes WHERE rn > 1`) or a false edge to a catalog table that has the `WITH` query's name. That write is now the counted `SG_DML_TARGET_SHAPE` diagnostic instead; the base table SQL Server actually writes still has no edge. Apart from that, edges are only added, and the `SG_SET_UNSUPPORTED` limitation of such query files goes away; `impact`, `dead` and `openlineage` see the new edges. When one of the `WITH` queries of such a statement modifies data itself (PostgreSQL `WITH del AS (DELETE …) INSERT INTO audit …`), the outer statement is analyzed as above but that `WITH` query is reported as `SG_SET_UNSUPPORTED`, so the body is `partial`; routines of this shape were `complete` with object-level edges only. A data-modifying `WITH` query followed by `SELECT` (`WITH ins AS (INSERT … RETURNING …) SELECT …`) is unchanged: query files still take the read-only route and routines still record only object-level edges.
- A multi-table `DELETE` whose target list names a `FROM` alias (`DELETE c FROM audit c JOIN orders o ON c.id = o.id` in SQL Server or MySQL) records the `writes` edge to the aliased table, `audit`, as `UPDATE c SET … FROM audit c` already did. SQL Server defines that *table_alias* as "the alias specified in the FROM table_source clause representing the table or view from which the rows are to be deleted", and MySQL resolves the target list only as references into the `FROM` list. The alias may name a joined table, and it must stand for exactly one relation. Previously the alias was read as a relation name: the body got a false `references s.c, which is missing from the catalog` limitation, no `writes` edge, and a `reads` edge to `audit`, which is now the `writes` edge, as for `DELETE audit FROM audit JOIN …`. The MySQL `DELETE FROM c USING audit c …` form is handled the same way (below).
- MySQL and MariaDB `DELETE FROM c USING audit c JOIN orders o ON c.id = o.id` records the `writes` edge to `audit`. MySQL's grammar builds the same multi-table `DELETE` from `FROM table_alias_ref_list USING table_reference_list` as from `table_alias_ref_list FROM table_reference_list` (`sql_yacc.yy`, `PT_delete`), so the `FROM` list names `USING` relations, as the target list of `DELETE c FROM audit c …` names `FROM` relations. Previously `c` was read as a table: a false `references s.c, which is missing from the catalog` limitation, `partial`, a `reads` edge to `audit` and no `writes` edge. PostgreSQL's `DELETE FROM t USING …` deletes from `t` itself (PostgreSQL 16: `DELETE FROM c USING audit "C" …` deletes rows of `c`), so it is not rewritten. In both multi-table forms, when several aliases match a target name ignoring ASCII letter case, the alias spelled exactly like the target wins: `c` and `C` can be declared together only where alias case matters (a case-sensitive SQL Server collation, MySQL `lower_case_table_names=0`), and there `c` is the exact one. Before, `DELETE c FROM audit c JOIN orders C …` added the false `references s.c, …` limitation, and with a database-qualified `app.dbo.audit c` it recorded a false `writes` edge to `orders`. When the target differs from every alias only in ASCII letter case (`DELETE FROM C USING audit c …`, `DELETE C FROM audit c …`), the document decides. MySQL compares these names with `table_alias_charset` (`parse_tree_nodes.cc`, `multi_delete_table_match`), which is a byte comparison when `lower_case_table_names` is 0 and case-insensitive otherwise (`mysqld.cc`). So with 1 or 2 the alias is used and the body stays `complete`. With 0 the whole statement fails with `ER_UNKNOWN_TABLE` and never runs. Its targets get no `writes` edge, even when the catalog has a table spelled like the target (`C` and `c` can coexist under `lower_case_table_names=0`), and neither do its other targets (`DELETE C, o FROM audit c JOIN orders o …` does not write `orders`). Its relations get no `reads` edge either. Instead, `SG_DML_TARGET_SHAPE: DML target 'C' matches the alias 'c' only by letter case; MySQL compares them byte for byte when lower_case_table_names is 0 and rejects the whole statement (ER_UNKNOWN_TABLE), so none of its writes or reads are recorded` marks the body `partial`, also when the body has no other edge. A table in the `FROM`/`USING` list written without an alias and spelled exactly like the target is still the target (`DELETE C FROM audit c JOIN C …` writes `C`). **Edges removed (narrowing):** 0.9.0 recorded a false `writes` edge to such a table `C` (both forms), and the unreleased `DELETE c FROM` change above recorded a false `writes` edge to the aliased table under `lower_case_table_names=0`. Both edges are gone. Documents that do not prove the rule keep the write and add `SG_DML_TARGET_SHAPE: DML target 'C' names the alias 'c' only if letter case is ignored, and the document does not prove the alias case rule; the write edge to the aliased relation is kept`, which makes the body `partial`. These are MySQL without `lower_case_table_names`, MariaDB, and SQL Server under every collation: as for `WITH` names, no Microsoft document says which collation compares aliases. Before, every document resolved such targets ignoring case and was `complete`. The `FROM` list of the `USING` form is left out of reads only at those positions, so a subquery that reads a real table `c` in the same statement (`… WHERE c.id IN (SELECT id FROM c)`) keeps its `reads` edge.
- `DELETE` and `TRUNCATE` targets qualified with the collected database (`DELETE FROM app.dbo.audit …`, `TRUNCATE TABLE app.dbo.audit`, PostgreSQL `DELETE FROM postgres.s.audit a USING s.orders o …` and `TRUNCATE postgres.s.audit`) record a `writes` edge. Database-qualified write targets are collected separately from the other relations, `DELETE` and `TRUNCATE` were missing from that list, and the target was recorded as a `reads` edge instead: a PostgreSQL 16 procedure running the `DELETE … USING` above deleted rows from `s.audit`, and one running the `TRUNCATE` emptied it, while the graph said both read it (checked with `scan` on that database). An alias that stands for a database-qualified relation in a multi-table `DELETE` or `UPDATE` (`DELETE c FROM app.dbo.audit c JOIN …`, `UPDATE c SET … FROM app.dbo.audit c`) now resolves to that relation; it was read as a relation named `c`, which added a false `references dbo.c, which is missing from the catalog` limitation and made the body `partial`. A target in another database is still reported with `SG_CROSS_DATABASE` and no edge.
- A body in which a statement without a terminating semicolon is directly followed by `END` keeps the statements after that `END`. sqlparser stops at such an `END` and reports success, so T-SQL written without semicolons (Microsoft documents the semicolon as optional for most statements), such as `BEGIN TRY UPDATE audit … END TRY BEGIN CATCH INSERT INTO orders … END CATCH`, lost everything after the first `END` and was still `complete`. The engine now reads on from that `END`, which gives the same statements as the body with semicolons. A final `END` with nothing after it (`BEGIN UPDATE … END`, or SQLite and MySQL `SELECT id FROM audit end`, where `end` is an alias) is still dropped, so such a view or query file stays one statement. A view or query file whose `end` alias is followed by more clauses (`select id from audit end where end.id = 1`, `… end order by id`, `… end join orders o …`; SQLite 3.53.1 accepts all three) keeps the edges of the `SELECT` before `end`. It becomes `partial` with `SG_BODY_PARTIAL: SQL text from a bare END onward was not parsed; the clauses after it were not analyzed (…)`. 0.9.0 dropped those clauses silently and could report `complete`. When the text after the `END` does not parse (here `END TRY BEGIN CATCH`, which sqlparser only accepts with a semicolon in between), a body handled by the statement extractor (T-SQL routines that fail to parse as a whole, including every body that starts with `BEGIN TRY`) extracts that rest again, at most 16 times per semicolon-free piece because each time re-reads the rest of the piece; dynamic SQL in that rest is not folded from variable values, and whatever cannot be extracted is counted in the `body statement(s) not extracted` limitation. When the cap is reached, an `SG_BODY_PARTIAL` diagnostic also gives the number of bytes left unanalyzed, because one counted piece can hold many statements. A body parsed as a whole (a trigger, or a routine whose text before the `END` parses) keeps the edges of the statements before the `END` and becomes `partial` with `SG_BODY_PARTIAL`: `body text from a top-level END that follows a statement without a semicolon was not parsed; statements after it were not analyzed (…)`. Edges are only added. Statements after such an `END` are now extracted, or counted when the extractor cannot read them, as with semicolons. The ignored statements and `EXEC` arguments that used to hide the rest of a piece are fixed (next entry), and so are a statement directly after a block's `END` and `OPEN cursor` followed directly by another statement (the `END` and `OPEN` entry below). The SQL Server fixture procedures (`Fixtures/mssql/basic.sql`, with and without their semicolons) give the same graph as before.
- In bodies read by the statement extractor (routines that do not parse as a whole, such as T-SQL with variables or `TRY`/`CATCH`), the statements the extractor skips and the arguments of `EXEC proc` end at the next statement. The skipped statements are `PRINT`, `RAISERROR`, `THROW`, `WAITFOR`, `GOTO`, `BREAK`, `FETCH`, `CLOSE`, `DEALLOCATE`, `RAISE`, `SIGNAL`, `RESIGNAL`, `GET`, `LEAVE`, `ITERATE`, `NULL`, `PRAGMA` and `MOVE`. This applies to T-SQL bodies (documents with dialect `sqlserver` or `mssql`) only: T-SQL is the only supported dialect where semicolons are optional. The extractor's quote scanner also does not know MySQL `\'` escapes or `#` comments, so cutting there turned text inside a string into statements. A statement ends where `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `TRUNCATE`, `EXEC`, `EXECUTE`, `CALL`, `SET`, `BEGIN`, `END`, `IF`, `WHILE`, `DECLARE`, a `WITH name AS (` that opens a common table expression, or a `RECEIVE` followed by `TOP`, `*` or `@` (see the `RECEIVE` entry below) appears outside strings, comments, parentheses and `CASE … END`. A T-SQL `SET` statement (an assignment, or an option such as `SET NOCOUNT ON`) ends the same way. A semicolon-free `SET @n = 1 UPDATE audit …` used to take the `UPDATE` as part of the right-hand side and drop it silently: the body was `complete` when other statements had edges, and `unsupported` otherwise. main already did this for a leading `SET`, and the `SET` cut point added earlier in this release extended it to `PRINT`, `EXEC` and `WAITFOR` tails. Without semicolons such a statement used to hide the rest of its piece: `BEGIN TRY UPDATE audit … END TRY BEGIN CATCH PRINT ERROR_MESSAGE() INSERT INTO log … END CATCH` lost the `INSERT` and was `complete`, and a body whose only statement followed such a statement was `unsupported`. These bodies now record the same edges and state as the same body with semicolons; this was checked on every such case in the reviews. `RAISERROR … WITH NOWAIT` does not open a common table expression and does not end the statement. A word directly after `@`, `.` or `:` is part of a name (`PRINT @update`). The argument of `PRINT` is read as an expression when it contains a subquery, so `PRINT (SELECT COUNT(*) FROM audit)` records `reads audit`. SQL Server rejects a subquery there (Msg 1046), so this only handles invalid text conservatively. A read of a relation the catalog does not hold, such as `sys.objects`, then makes the body `partial`. In every dialect, tracked variable values are reset conservatively after each `=` in a skipped statement, inside parentheses too, whether or not the statement ends at a semicolon, and outside strings. The name to the left of the `=` is forgotten, skipping comments (`RECEIVE TOP(1) @s /*x*/ = message_body`); if no name is there, every tracked value is forgotten. Examples: `GET DIAGNOSTICS @s = ROW_COUNT;` and `WAITFOR (RECEIVE TOP(1) @s = message_body FROM q)`. Later dynamic SQL is then not folded from a value that statement replaced. A comparison (`PRINT CASE WHEN @s = N'' …`, PL/pgSQL `RAISE … CASE WHEN q = '' …`) is reset the same way, which can drop a true fold; the dynamic SQL is then counted as not extracted and the body is `partial`. T-SQL `SET @s += …` is now tracked as `@s = @s + …`. It used to overwrite `@s` with the appended text. If `@s` has no tracked value (for example still `NULL`, where `NULL + text` is `NULL` under the default `CONCAT_NULL_YIELDS_NULL`), nothing is folded. For statements ending at a semicolon these stale folds were already present on main and produced a false `complete` write: `DECLARE @s … = N'UPDATE audit …'; GET DIAGNOSTICS @s = ROW_COUNT; EXEC(@s);` recorded `writes audit`. Such writes are removed, and the body is `partial`, with the dynamic SQL counted as not extracted. Other dialects are not cut. Edges are only added, except for the stale folds above and the true folds the conservative reset drops (those bodies stay `partial`). The semicolon-free variant of the SQL Server fixture gains the `writes` edges of `dynamic_touch`'s `EXEC(N'UPDATE customers …')`, which matches the version with semicolons.
- In T-SQL bodies read by the statement extractor, more semicolon-free statements are read as separate statements, the way they are with semicolons. These rules apply to T-SQL (`sqlserver`, `mssql`) only.
  - The extractor takes one word after `END` as its tail, for `END IF`, `END LOOP` or `END label` in PL/pgSQL, PL/SQL and MySQL. In semicolon-free T-SQL that word can be the next statement: `IF @n = 1 BEGIN … END UPDATE orders …` lost the `UPDATE` and counted the rest as a statement not extracted, and `END EXEC(@sql)` lost the `EXEC`, counted or, depending on the statements around it, silently. Now a statement head after `END` starts the next statement. `BEGIN`, `END` and other words (`TRY`, `CATCH`, `ELSE`, `COMMIT`, `RETURN`, …) are still taken as the tail: reading `BEGIN` as a new block would treat consecutive blocks as control flow and stop folding dynamic SQL, so `BEGIN SET @s = N'UPDATE orders …' END BEGIN EXEC(@s) END` still records `writes orders`.
  - The statement heads at which T-SQL statements are cut (the previous entry's list, also used after `END`) now include the statements the extractor reads on their own: `FETCH`, `PRINT`, `RAISERROR`, `THROW`, `CLOSE`, `DEALLOCATE`, `OPEN`, `WAITFOR` and `GOTO`. Before, `PRINT 'start' FETCH NEXT FROM c INTO @s EXEC(@s)` read the `FETCH` as part of the `PRINT`, so `@s` kept its earlier tracked value and the `EXEC` was folded from it into a false `writes` edge. The previous entry's cut points already did this on `main` for `FETCH NEXT FROM c INTO @x FETCH NEXT FROM c INTO @s EXEC(@s)`, and also after `WAITFOR`, `GOTO`, `DEALLOCATE`, `EXEC proc …` or `SET @x = …`. **Edges removed (narrowing).** Those folded writes are gone: the same bodies with semicolons never recorded them, and `@s` holds a cursor row there. The dynamic SQL is now counted as not extracted. A `FETCH` inside `SELECT … OFFSET … FETCH NEXT … ROWS ONLY` belongs to that `SELECT` and is not a cut point. `THROW` is not a reserved word, so a cursor or label can be named `throw`. The cursor name after `FETCH [direction] [FROM]`, `CLOSE`, `DEALLOCATE` and `OPEN` is therefore skipped and never a cut point. The name after `GOTO` and `DECLARE` is not skipped, but cutting there gives the same statements: the `throw` branch ends at the next real statement head (`GOTO throw UPDATE …`, `DECLARE throw CURSOR FOR SELECT …`). Before, `DECLARE throw CURSOR …; OPEN throw; FETCH NEXT FROM throw INTO @s; EXEC(@s);` cut the `FETCH` at `throw`, missed `INTO @s` and folded the `EXEC` from the old value, even with every semicolon in place.
  - T-SQL `OPEN` was read like PL/pgSQL `OPEN c FOR <query>`, taking the rest of a semicolon-free piece as the cursor's query. So `OPEN c FETCH NEXT FROM c INTO @id UPDATE orders …` lost the `UPDATE` and stayed `complete`. `OPEN [GLOBAL] cursor` and `OPEN @cursor_variable` now end after the name (bracketed, double-quoted and non-ASCII names included), so a following statement without a statement head, such as `RETURN (SELECT …)`, is still read. `OPEN SYMMETRIC KEY …` and `OPEN MASTER KEY …` end at the next statement head, like the skipped statements. Without `KEY`, `master` and `symmetric` are cursor names, and in `OPEN global FETCH …` the cursor is named `global`.
  - `DECLARE` ends at the next statement head. A declaration used to run to the end of the piece, so `DECLARE @m int = 1 UPDATE orders …` read the `UPDATE` as part of the default value and dropped it without counting it. That made the body `complete`, or `unsupported` when nothing else had an edge (on `main` too, also after `END CATCH`). The same happened to a statement after `DECLARE @t TABLE (…)`. A cursor declaration's query (`DECLARE c CURSOR FOR SELECT …`) is cut at its `SELECT` and read as that query, as before.
  - An `EXEC` or `EXECUTE` that directly follows a `SELECT`, `UPDATE`, `DELETE` or `MERGE` statement starts the next statement. sqlparser reads `SELECT @s = name FROM customers EXEC(@s)` as a table alias `EXEC` with a column list, so the `EXEC` was dropped silently and the body was `complete` (on `main` too). This applies only when no other statement boundary (`END`, or a cut point above that cannot occur inside these statements) comes before the `EXEC`. Otherwise that statement would be skipped and `EXEC(@s)` folded from a value it may have replaced, as in `SELECT … IF 1 = 1 SET @s = … EXEC(@s)`. The statements that can occur inside these four (`SELECT`, `INSERT`, `UPDATE`, `DELETE`, `SET`) are not boundaries, so the text before the `EXEC` can still contain another statement, as in `DELETE FROM log SET @s = N'…' EXEC(@s)`. After the cut, every variable assigned with `=` in that text is forgotten (the other T-SQL statements that assign a scalar variable, `FETCH … INTO` and `EXEC … OUTPUT`, are boundaries and cannot be in that text), and the `EXEC` is counted as not extracted rather than folded from an old value. This also gives up the fold of the statement's own assignment (`SELECT @s = N'UPDATE …' EXEC(@s)` is counted, while the version with semicolons folds it).
  - T-SQL `UPDATE t SET @v = col` (and `SET @v = col = expr`) assigns the variable, and the tracked value of `@v` is now forgotten. **Edges removed (narrowing).** `DECLARE @s … = N'UPDATE audit …'; UPDATE customers SET @s = name WHERE id = 1; EXEC(@s);` folded the declared value into a false `writes audit` on `main`, with or without semicolons. `@s` holds a customer name there. A comparison in the `SET` list (`CASE WHEN @x = 1 …`) is treated the same way, which can drop a true fold. The `SET` list does not end at a column named `throw` or `call`, which are not reserved words. Before, `UPDATE customers SET throw = 1, @s = name …; EXEC(@s);` stopped there and folded the declared value of `@s`. `UPDATE customers SET @s += name …; EXEC(@s);` also forgets `@s`. There `main` folded the declared value, probably a true write because the executed text starts with it. That `EXEC` is now counted as not extracted, a counted loss rather than a removed false edge.
  - A statement that is not cut keeps the rest of its semicolon-free piece, so other statements can hide in its text. Before, an assignment hidden there was not tracked, and dynamic SQL after the next semicolon was folded from the old value: with `DECLARE @s … = N'UPDATE audit …';` before it, `UPDATE log SET msg = 'x' SET @s = N'UPDATE items …' PRINT 'x'; EXEC(@s);` recorded a false `writes audit` (on `main` too). The same happened with `DELETE FROM log SET @s = … IF @n = 1 PRINT 'x';`, `DELETE FROM log SELECT @s = name FROM customers PRINT 'x';`, `FETCH … INTO @s`, `EXEC proc @s OUTPUT`, and after `INSERT … VALUES`, `CREATE TABLE #t (…)`, `COMMIT`, `DROP`, `ALTER`, `GRANT`, `TRUNCATE` or a statement the extractor does not know (`SAVE TRANSACTION`, `DBCC`, `BULK INSERT`). **Edges removed (narrowing).** When such text holds another statement head (the cut points above, a `WITH` that opens a common table expression, or `RECEIVE` followed by `TOP`, `*` or `@`), the extractor stops folding dynamic SQL for the rest of the body, as it does after a branch. That dynamic SQL is counted as not extracted, which can also drop true folds, for example `DELETE FROM log SET @s += N' WHERE 1 = 0'; EXEC(@s);`. Head words that belong to the statement do not count. These are a `SELECT` directly after `UNION`, `EXCEPT` or `INTERSECT` (with or without `ALL`), and `FETCH FIRST|NEXT <count>` after `OFFSET … ROWS`. They also include `FOR UPDATE` in a cursor query, the source `SELECT` or `EXEC` of an `INSERT` without `VALUES`, the first `SET` of an `UPDATE` and `BULK INSERT`. `ALTER` keeps a `SET` that is not `SET @v`, `ON DELETE|UPDATE [SET …]` and `IF EXISTS <name>`, and `DROP` keeps `IF EXISTS <name>`. `CREATE … AS SELECT` and the privileges of `GRANT`, `REVOKE` and `DENY` count as part of the statement too. A `WITH` statement is judged by the statement after its common table expressions, and `MERGE` is not checked because T-SQL requires it to end with a semicolon. `THROW` and `CALL` are not counted as heads: they are not reserved and can be column names, a `THROW` statement must follow a semicolon, and `CALL` is not T-SQL. A statement the extractor does not know also forgets every variable assigned with `=` in its text, even with semicolons: `RECEIVE TOP (1) @s = message_body FROM q; EXEC(@s);` folded the old value before.

  `OPEN c FOR …`, PL/SQL `OPEN c(1)` and `END IF`/`END LOOP` in the other dialects are unchanged. 343 T-SQL test bodies run as PostgreSQL, Oracle, H2, Db2 and generic documents give the same edges, states, diagnostics and limitations as before, and the PostgreSQL and SQLite fixture goldens are unchanged. The checked semicolon-free T-SQL bodies record no edge that the same body with semicolons lacks, with two exceptions that `main` has as well. First, consecutive blocks (`BEGIN SET @s = … END BEGIN EXEC(@s) END`) still fold the true value, while the version with semicolons counts the `EXEC`. Second, in the silent `INSERT … SELECT … EXEC(@s)` gap below, sqlparser's alias reading adds a column read.

  Semicolon-free gaps that remain:
  - A cursor declaration's query, or any DML statement, directly followed by another statement does not parse in sqlparser 0.58 and is counted as not extracted. The exception is the `EXEC` case above.
  - A word after `END` without an extractor branch (`END RETURN 0 UPDATE …`) still takes the rest of the piece with it, counted.
  - After a statement whose text hides another statement, dynamic SQL in the rest of the body is counted rather than folded, also where the hidden statement does not touch the variable (`UPDATE log SET msg = 'x' PRINT 'x'; EXEC(@sql);`).
  - Two cases stay silent, as on `main`: an `EXEC(@s)` directly after a statement that starts with `INSERT` or `WITH` (`INSERT … SELECT … FROM t EXEC(@s)`, `WITH c AS (…) SELECT … FROM c EXEC(@s)`) is read as a table alias and lost. These statements are not cut because `INSERT … EXEC proc` is one statement.

  Edges are only added, with these exceptions. The first is the folded writes removed above, and the true folds those rules drop with them (`SET @s += …` in an `UPDATE` list, and dynamic SQL after a statement that hides another; both are counted as not extracted). The second is a true read that `main` recorded only by mis-parsing a cursor query followed by other statements (`DECLARE [fetch] CURSOR FOR SELECT name FROM customers OPEN [fetch] … SELECT @s = name FROM customers EXEC(@s)` recorded `reads customers` and `complete`). That body is now counted as not extracted, the documented gap above.

  In the SQL Server fixture (`Fixtures/mssql/basic.sql`), `dynamic_branch` changes from `unsupported` to `partial` with `1 body statement(s) not extracted`, the limitation the fixture expects for dynamic SQL after a branch. Before, `body parse failed`: its `END EXEC(@sql);` lost the `EXEC`, which left no statement. `Scripts/verify-dynamic-sql.py` accepts both. The rest of the fixture graph is unchanged. With every semicolon removed from the fixture procedures, those that declare variables now record the same edges as with semicolons; for example, `dynamic_concat` and `dynamic_reassign` record the dynamic SQL writes that `verify-dynamic-sql.py` requires, which `main` lost.
- In T-SQL bodies read by the statement extractor, the statements after a `DECLARE` or after a routine header are no longer read as declarations. The extractor's declaration mode is meant for PL/pgSQL and PL/SQL declaration sections, which hold several declarations ending at semicolons and which also follow a PL/SQL routine header (`PROCEDURE p IS`). T-SQL has no declaration section: a `DECLARE` is one statement, and statements follow the routine header (`CREATE PROCEDURE p … AS`) directly. The mode was still switched on after a T-SQL routine header, and it ran past the `DECLARE` statement or the header, across semicolons and across `SET`, `EXEC`, `PRINT`, `OPEN` and the other statements the extractor reads on their own, until the next `BEGIN` or the next statement passed to the SQL parser as it is (DML, `COMMIT`, `ALTER`, `DROP` and the like). SQL Server bodies arrive as whole `CREATE PROCEDURE … AS …` texts, so this covered the start of most bodies. A statement the extractor has no branch for was then read as a declaration:
  - `DECLARE @m int; RECEIVE TOP (1) @s = message_body FROM q; EXEC(@s);` kept the earlier tracked value of `@s` (with `DECLARE @s … = N'UPDATE audit …';` before it) and folded the `EXEC` into a `writes audit` edge and a `complete` body, also inside `BEGIN … END` and in a whole `CREATE PROCEDURE` text. `RECEIVE` replaces `@s` whenever it receives a message, so that edge was not established. **Edges removed (narrowing).** `@s` is now forgotten, as after any other statement the extractor does not know, and the dynamic SQL is counted as not extracted. A `RECEIVE` that assigns no variable (`RECEIVE * FROM q`) still leaves the fold in place.
  - Statements such as `SAVE TRANSACTION`, `DBCC`, `BULK INSERT`, `BACKUP`, `RESTORE`, `END CONVERSATION @h` or a label (`retry: UPDATE …`) after a `DECLARE` or directly after the routine header disappeared without being counted. `CREATE PROCEDURE p AS retry: BEGIN TRY UPDATE orders …; END TRY … ; UPDATE customers …;` was `complete` with only `writes customers`, and a body with nothing else was `unsupported`. The extractor now handles these statements as it does after any other statement (after `SET NOCOUNT ON;`, for example): they are counted as not extracted, and the body is `partial`.
  - **True reads are lost (counted).** The declaration reading took reads from the text of such a statement and of whatever followed it in the same semicolon-free piece: the subquery of the first `=` or `DEFAULT` right-hand side, and the query after a `FOR`. So `DECLARE @h uniqueidentifier END CONVERSATION @h UPDATE orders SET amount = (SELECT max(id) FROM customers)` recorded `reads customers` (but not `writes orders`) and was `complete`; the same holds for a label (`retry: UPDATE orders SET amount = (SELECT …)`, `lbl: DECLARE c CURSOR FOR SELECT …`), for `END CONVERSATION @h DECLARE c CURSOR FOR SELECT …`, and after a routine header. That piece is now counted as not extracted without edges, as it already was after other statements. Measured against `main`: no T-SQL corpus body (below) loses an edge this way, 7 of 288 targeted bodies do (all such label shapes) and 1 of 6,000 fuzzed bodies (an `END CONVERSATION @h` followed by a cursor declaration).

  The mode now ends at each semicolon in T-SQL, is not switched on by a T-SQL routine header (or a piece that starts with `AS` or `IS`), and ends where a semicolon-free `DECLARE` ends at the next statement head. **Remaining gap (as on `main`):** a statement without a statement head directly after a semicolon-free `DECLARE` is still read as part of the declaration and not counted: `DECLARE @n int SAVE TRANSACTION sp UPDATE customers SET name = 'x'` is `complete`, while `SET NOCOUNT ON SAVE TRANSACTION sp UPDATE …` is `partial`. Telling such a statement apart from a declaration's type and default expression needs the declaration grammar. PL/pgSQL and PL/SQL declaration sections and routine headers are unchanged.
- A T-SQL routine header's `WITH EXECUTE AS { CALLER | SELF | OWNER | 'user' }` option no longer ends the header. The extractor ended the header at the first `AS`, so `CREATE PROCEDURE p WITH EXECUTE AS OWNER AS BEGIN UPDATE orders …; UPDATE customers …; END` read `OWNER AS BEGIN UPDATE orders …` as a declaration and lost `writes orders` without counting it, and `CREATE PROCEDURE p @id int = 1 WITH EXECUTE AS OWNER AS BEGIN UPDATE audit …; END` was `unsupported`. An `AS` directly after `EXECUTE` or `EXEC` in the header is skipped; the other header options (`ENCRYPTION`, `RECOMPILE`, `SCHEMABINDING`, `NATIVE_COMPILATION`, `RETURNS NULL ON NULL INPUT`) contain no `AS`. When the version without the option is read by the statement extractor too (it does not parse as a whole, or holds `DECLARE`, `EXEC`, `EXECUTE` or `SET @…`), the body now records the same edges and counts the same number of statements as not extracted as that version, since the text after the header is the same. This is why such bodies can count fewer statements than on `main`, which counted text it had misread after the wrong `AS`: `CREATE PROCEDURE p WITH EXECUTE AS OWNER AS DECLARE @s nvarchar(200) = N'UPDATE audit SET name = 1'; CLOSE c; EXEC(@s);` was `partial` with one statement not extracted and no edge, and is now `complete` with `writes audit`, like the body without the option. An `EXEC` or `EXECUTE` word in the header alone also sends a body to the statement extractor, so a body that sqlparser reads whole without the option can still differ, as on `main` and counted: `CREATE PROCEDURE p WITH EXEC AS CALLER AS DBCC … OPEN c IF @m = 1 BEGIN INSERT INTO log (msg) SELECT name FROM customers END` is `partial` without edges, while the version without the option records `reads customers` and `writes log`. T-SQL only.
- Semicolon-free T-SQL `RECEIVE` followed by `TOP`, `*` or `@` ends the statement before it and is read on its own: the variables it assigns with `=` are forgotten, it is counted as not extracted, and a statement directly after it is read. `RECEIVE` is not a reserved word, so it was not a cut point. `DECLARE @m int RECEIVE TOP (1) @s = message_body FROM q EXEC(@s)`, `SET @m = 1 RECEIVE …; EXEC(@s);`, `SET NOCOUNT ON RECEIVE …; EXEC(@s);` and `EXEC proc RECEIVE …; EXEC(@s);` hid the `RECEIVE` in the text of the statement before it, so `@s` kept its earlier tracked value and the `EXEC` was folded into a `writes` edge. **Edges removed (narrowing)**, as in the first entry. A `RECEIVE` that started a semicolon-free piece took the rest of the piece with it, so `RECEIVE TOP (1) @s = message_body FROM q UPDATE orders …` lost the `UPDATE` (counted); such statements are now read and record the same edges as the version with semicolons. A `RECEIVE` directly after `END` is not taken as the `END`'s tail. A column, cursor or label named `receive` is not followed by `TOP` or `@`. A multiplication `receive * 2` is taken as a statement too. Where statements are cut (`SET`, `DECLARE`, `EXEC` and skipped-statement clauses), valid T-SQL cannot name a column like that. Inside a statement's own text, the earlier check for hidden statements also takes it as one (on `main` too): `UPDATE orders SET amount = receive * 2; EXEC(@s);` stops folding and counts the `EXEC`. Either way the misreading only forgets values or stops folding, and counts. A `RECEIVE` that ends at a semicolon gets the same result as with the first entry alone.

  For these entries, 1,289 T-SQL bodies (the parser tests' SQL Server bodies, the SQL Server fixture procedures with and without semicolons, the chinook SQL Server accuracy queries and 900 seeded combinations) and 288 targeted bodies run as MySQL, MariaDB, PostgreSQL, Oracle, SQLite, H2, Db2, Informix and generic documents give the same edges, states, diagnostics and limitations as before. Run as SQL Server, 100 of those T-SQL bodies change and none loses an edge: 95 count more statements as not extracted (21 change from `complete` and 24 from `unsupported` to `partial`), and 6 gain true edges that semicolon-free text used to hide (a `DECLARE` default's subquery read when a `RECEIVE` followed it, and a `TRY` block's `UPDATE` after a `RECEIVE`). The fixture procedures and the chinook queries are unchanged. In 6,000 fuzzed T-SQL bodies, `main` folds a replaced value into a `writes` edge in 274 bodies and this release in none. Some bodies count fewer statements as not extracted than on `main`. Each now reads text that `main` misread, and its count equals that of an equivalent form: a `WITH EXECUTE AS` body equals the body without the option (see that entry; in the review's header-wrapped fuzz this was 10–15 of every 1,500 bodies), and a semicolon-free `RECEIVE` hidden in a `DECLARE` default (`DECLARE @t … = N'UPDATE orders …' RECEIVE TOP (1) @s = … FROM q EXEC(@t)`; 2 bodies in the checks above) equals the same body with semicolons. There `main` could read neither the polluted declaration nor the `EXEC`; now the `RECEIVE` is counted and the `EXEC` folds into `writes orders`.
- A SQL Server routine (dialect `sqlserver` or `mssql`) whose body has statements before its first `BEGIN` or after its last `END` is no longer reported `complete`. Routine bodies are parsed, like trigger bodies, as the text between the first `BEGIN` and the last `END`. That is the whole body in MySQL and MariaDB (a routine body is one statement), in PostgreSQL `BEGIN ATOMIC … END`, and in every `CREATE … AS BEGIN … END` definition. A T-SQL routine body, however, is a list of statements in which `BEGIN … END` is one block: `CREATE PROCEDURE p @id int AS UPDATE audit …; IF @@ROWCOUNT = 0 BEGIN INSERT INTO log … END UPDATE orders …` lost `UPDATE audit` and `UPDATE orders` and was `complete`. Such a body keeps the edges read from the block and becomes `partial` with `SG_BODY_PARTIAL: T-SQL body text before the first BEGIN or after the last END was not analyzed; only the statements inside that BEGIN/END block were read`. Text before the block counts unless it is whitespace, comments or the definition header up to its last `AS`; text after the block counts unless it is whitespace, comments or `;`. So a body whose outside text has no edges, such as `SET NOCOUNT ON;` before the block or `RETURN 0` after it, is `partial` as well: that text was not analyzed. The missing edges are not recovered, because reading the whole body loses edges elsewhere. sqlparser 0.58 rejects an unparenthesized T-SQL parameter list (`CREATE PROCEDURE p @id int AS`) and statements chained without semicolons. The statement extractor reads the text after such a header as declarations, so a `retry:` label before the block made it drop the block's `UPDATE`. A function header without `AS` (`CREATE FUNCTION f(@a int) RETURNS int BEGIN …`, which T-SQL allows for scalar and multi-statement table-valued functions) is part of the header when nothing but the return type and its options follows `RETURNS`. Bodies whose block does not parse on its own (`BEGIN TRY … END CATCH`) or that need the extractor anyway (`DECLARE`, `EXEC`, `SET @v`) are read whole by the extractor, as before. T-SQL triggers have the same gap and are unchanged: a whole `CREATE TRIGGER` body that does not parse cannot fall back to the extractor, so reading it whole would lose the block's edges. No edge changes; only the state of such routines moves from `complete` to `partial`.
- MySQL, MariaDB, SQL Server and SQLite routine bodies that contain a string-literal column alias (`SELECT COUNT(*) AS 'total' FROM orders`, which all four accept) are analyzed. This includes `--sql-dir` and imported query files that are not a single `SELECT`. The engine took the first `AS '…'` (or `AS $…$`) as a PostgreSQL-style quoted definition body (`CREATE FUNCTION … AS 'SELECT …'`), so the routine became the alias text alone and was `unsupported` with `body parse failed: … found: total` and no edges. These dialects never quote a routine body: MySQL's `ROUTINE_DEFINITION` is the body itself, a T-SQL `AS` is followed by statements, and SQLite has no stored routines. The quoted body is therefore no longer looked for in them. PostgreSQL, Oracle, H2 and the other dialects are unchanged. Edges are only added.
- The Go probe names the object in SQLite per-object collection failures, as the JDBC probe does (`main.v_fn: getColumns failed: …`): `main.v_fn: sqlite columns source text was not collected (…); edges may be missing`. Without the name, several views that failed with the same SQLite message became one limitation after duplicate removal, so the document said neither which views nor how many lost their columns. This covers the column, primary-key index, foreign-key, index and index-column queries; their conditions are unchanged. Control characters in the names, and in the database error text of every Go probe limitation and error, are written as `\u{..}`, as in the native reader's limitations.
- `Scripts/verify-cancellation.py` reports which check failed and the innermost function and line, for example `cancellation process regression failed in check_mcp (send_json line …): could not write MCP request: [Errno 32] Broken pipe`, instead of the error alone. The location is the innermost frame outside the Python standard library, so an error raised inside `subprocess` points at the check's call, and a failed temporary-directory cleanup no longer hides the failed check. CI runs `Scripts/test-verify-cancellation.py` to keep that report.

## Breaking

- `review` baselines and waivers from earlier versions must be regenerated, including those made with fingerprint versions 2 to 4 (now version 5, SARIF key `schemagraph/v5`, see above).
- Routine vertex ids change in JDBC snapshots of MySQL and MariaDB, and a PostgreSQL edge that relied on an undeclared `search_path` disappears when several collected schemas have the name. Compare snapshots made with the same version.
- Go and JDBC probe limitation and error text is now English (see above), and the Go probe's SQLite per-object limitations start with `schema.object:`. Message conditions are unchanged.
- `schemagraph_source::document::CollectionContext` has two new public fields, `lower_case_table_names` and `collation`. Library code that builds it with a struct literal must set them (`None` keeps the previous meaning), so the next crate release must be a minor version. The document JSON is unchanged when they are absent.
- `schemagraph_analysis::review::Change` has a new public field, `snapshot`, that names the graph holding its `id`.

# schemagraph 0.9.0 - 2026-11-03

- PostgreSQL body relations and routine names fold only unquoted identifiers. TRUNCATE and data-modifying CTEs retain write evidence; CTE aliases do not become physical relations.
- Column DEFAULT expressions retain uniquely resolved function dependencies as `depends-on` edges with body-parse evidence. Overloaded, missing and unparsable calls remain measured limitations. Literal defaults do not invent dependencies.
- `merge` also namespaces the job ID inside DML origin roles (`dml-owner:<job>:<role>`), so `openlineage` on a merged graph attributes column lineage to its routine and trigger jobs instead of emitting their outputs without `columnLineage`. Diagnostic messages, evidence details and limitations in a merged graph remain the source's local text; ANALYSIS.md documents this.
- `openlineage` on a merged graph names datasets per source instead of from local schema and object names alone, which made same-named tables from different sources one dataset and invented lineage between them. A dataset's namespace is `--source-namespace SRC=URI` or `--namespace`, and its name is `DB.schema.object` with `DB` from `--source-database SRC=NAME` or the source ID (`app.public.orders`); column-lineage input fields follow the same rule. Job names are unchanged. `--database` is rejected for merged graphs and the source options for single graphs (exit 2). Datasets of two different sources that would still share a name stop the export with exit 2 and a list. Dots inside schema or object names can also give two datasets of one source, or of a single graph, one name; no option separates those, so a stderr note lists them and the output is unchanged. Single-graph events, `runId`s and exit codes are byte-identical.
- The body cache treats a definition such as `CREATE\nFUNCTION ...` as a definition whatever whitespace separates its keywords. Such bodies use the whole-catalog cache key, so adding or dropping a relation they read is no longer hidden by a stale cached result.
- Workspace crates declare `rust-version = "1.96"`, the toolchain CI builds, tests and lints. Older toolchains are not verified.
- CI checks Clippy on the established Rust 1.96.0 toolchain. Mechanical lint fixes and explicit boundary exceptions preserve public API and command behavior.
- Catalog documents whose dialect is `mariadb` (the JDBC probe's name for `jdbc:mariadb:` URLs) or `postgresql` are parsed with the MySQL and PostgreSQL SQL dialects, matching the name and case rules those documents already used. MySQL-only syntax such as `DIV`, or PostgreSQL's `#` operator, no longer makes such a view or routine unsupported.
- SQL Server bodies that name a relation with different letter case than the catalog (for example `dbo.orders` for `dbo.Orders`) still produce no edge, because documents do not carry collation. The unresolved-relation limitation and `SG_RELATION_UNRESOLVED` message now name the case-only variant, or count several, so the gap is explained instead of looking like a missing object.
- Engine and native-reader messages are English, as the CLI flags and documentation already were. This covers parser limitations and `SG_BODY_PARTIAL` diagnostic messages, native PostgreSQL/MySQL/SQLite collection limitations (now worded like the Go probe's), graph id-collision notes, graph.json load notes, inferred-edge evidence and CLI errors. Diagnostic codes, limitation counts and the conditions that produce them are unchanged; consumers that matched Korean message text must match the English text instead. JDBC probe messages are not changed here.
- PostgreSQL routine definitions that declare `SET search_path` (the form `pg_get_functiondef` returns for `ALTER FUNCTION ... SET search_path` or `CREATE FUNCTION ... SET search_path`) resolve unqualified relation names in that order instead of the routine's own schema. Unqualified routine calls gather overloads from every listed schema, and overloads in different schemas stay ambiguous. Uncollected or `$user` entries, and paths that list no collected schema, are reported only for the unqualified names they affect; fully schema-qualified bodies stay complete. Routines without the declaration and bodies stored without their definition header resolve as before; the catalog document format is unchanged.
- A document with an unrecognized dialect name is still parsed with the generic SQL dialect, and now records one limitation with the number of bodies and column defaults read that way. Dialect names the engine handles, including `oracle`, `db2`, `informix`, `h2` and `external`, add nothing.
- `rules --level object|schema` checks rules on the projected graph, so a view that reads several columns of a forbidden table is reported once per object pair and edge kind instead of once per column edge. The report then carries `level`, and a rule pattern that matches no vertex at that level is listed in `limitations`. Without `--level`, rules check every recorded edge and the output is unchanged.
- An overloaded call that cannot be narrowed to one overload still creates no `calls` edge, but the caller's analysis diagnostic now lists the overloads it may reach in an optional `candidates` array. `dead` keeps each candidate while a caller that is live for another reason may reach it, instead of reporting every overload as `noDependents`; a routine never keeps itself, or overloads that only call each other, alive this way. It adds the measured limitation `routines named by ambiguous overloaded calls: N`. `merge` namespaces candidates like vertex ids. Projections move them to the vertex that represents them at that level and drop, without a limitation, candidates that have none there (for example function candidates in a `column`-level projection). A loaded graph keeps only candidates that name its vertices, reporting how many it dropped. `query`, `impact`, `cycles` and `rules` are unchanged. Existing diagnostic codes and messages are kept; graphs scanned before this change carry no candidates. `Diagnostic::new` and `Diagnostic::with_candidates` build diagnostics; the body cache format moves to 5, so existing cache entries are reparsed once.

## Breaking

- `schemagraph_core::Diagnostic` has a new public field, `candidates`. Library code that builds a `Diagnostic` with a struct literal must set it (or use `Diagnostic::new`), so this crate release is 0.9.0 rather than a 0.8.x patch.
- `openlineage` dataset names change for merged graphs (merge and openlineage already shipped in 0.8.1): `public.orders` becomes `app.public.orders`, `wh.public.orders`, and so on, so those events also get new `runId`s. In Marquez or DataHub, re-exporting a merged graph adds new per-source dataset nodes while jobs keep their names and history; the old conflated dataset nodes, and the cross-source paths through them, remain until you delete them or ingest into a fresh namespace. Single-graph exports are unchanged.
- `schemagraph_export::openlineage::EventContext` has a new public field, `sources`; code that builds it with a struct literal must set it (an empty map keeps single-graph naming). Like the `Diagnostic` change, this needs the 0.9.0 release.
- Limitation and diagnostic message text produced by the engine and native readers is now English. Diagnostic codes are unchanged; consumers that matched the earlier Korean text must match the new wording.

# schemagraph 0.8.1

- The packaged SQLite migration helper works when Python was built without the
  optional `enable_load_extension` API, including the stock Apple Python build.
  A fresh connection keeps extension loading off; SQL `load_extension` is always
  rejected by the authorizer. A present disable API still runs and any error
  propagates before SQL execution.
- ATTACH, DETACH, VACUUM INTO and extension-loading guards remain in place;
  ordinary PRAGMAs and schema DDL still work. Catalog, graph, facts and review
  bodies retain their contracts; producer version metadata advances to 0.8.1.
- Cargo workspace, JDBC probe and manual Maven publication defaults move to
  0.8.1. Publication and public installation are checked per channel; source
  versions do not imply registry availability.

# schemagraph 0.8.0

- `Scripts/capture-migration.py` replays SQLite migration SQL only in a new isolated
  database and captures comparable before/after catalogs, graphs, bridge facts and
  review with input/output hashes and preparation costs. See [migration capture](MIGRATION-CAPTURE.md).
- `facts` preserves additive bounded column type/nullability and constraint
  structural evidence for Isthmus contract comparison. Runtime/data compatibility
  and uncollected defaults/CHECK bodies remain explicitly unassessed.

## Breaking

- MCP tool results carry their JSON report once, as compact JSON with sorted
  keys in `content[0].text`. `structuredContent` is no longer sent, and the
  text is no longer pretty-printed. Clients and scripts that read
  `structuredContent` must parse the text content instead. Apart from the new
  MCP bounds listed under Changed, the report value is the same as before, and
  `resources/read` responses are unchanged.
- `query` and `impact` with `--format language-traversal` now exit 64 instead
  of 1 when a subject cannot be resolved. The document with the
  `root-not-found:` limitation is still written. This matches the other isthmus
  language-traversal producers and the partial-success rule of
  `isthmus capture`; scripts that accepted exit 1 must accept 64. Usage and
  engine errors still exit 2, and the default JSON `notFound` still exits 1.
- In the default `sslmode=prefer` / `ssl-mode=PREFERRED` mode, the native
  PostgreSQL and MySQL/MariaDB readers now start TLS whenever the server offers
  it, and a failed handshake ends the scan with exit code 2; the reader does
  not retry without TLS. Before, the readers never attempted TLS, so such a
  server was scanned in plaintext and the scan exited 0. A server that
  supports only TLS 1.1 or older, or only cipher suites that rustls does not
  implement (such as suites without forward secrecy), now needs an explicit
  `sslmode=disable` or `ssl-mode=DISABLED`.

## Security

- The native PostgreSQL and MySQL/MariaDB readers are now built with TLS
  (rustls with the ring provider, TLS 1.2 and 1.3) and trust the Mozilla root
  certificates built into the binary. Before, the default mode connected
  without encryption, and `require` and the verify modes failed with "SQLx was
  built without TLS support". Servers whose TLS handshake fails in the default
  mode are covered under Breaking.
- The default stays `sslmode=prefer` / `ssl-mode=PREFERRED`, as in libpq: the
  reader encrypts when the server offers TLS but does not verify the server
  certificate, so an active network attacker can still force plaintext or
  impersonate the server. To require a verified connection, add
  `sslmode=verify-full` or `ssl-mode=VERIFY_IDENTITY`; for a private CA, also
  add `sslrootcert` or `ssl-ca`, which is added to the built-in roots.
- `require`, `verify-ca`, and `verify-full` (`REQUIRED`, `VERIFY_CA`,
  `VERIFY_IDENTITY`) now work. When the server refuses TLS or the certificate
  check fails, the scan exits with code 2 instead of falling back to an
  unencrypted connection. With the current libraries (sqlx 0.8.6, rustls
  0.23), `verify-ca` and `VERIFY_CA` also require the certificate to name the
  host. `sslmode=allow` does not attempt TLS.
- A catalog read over an unencrypted connection to a host that is not a Unix
  socket or a loopback address (`127.0.0.0/8`, `::1`, `localhost`) records a
  `connection-not-encrypted:` limitation in the catalog document and the graph.
  `sslmode=disable`, `sslmode=allow`, and `ssl-mode=DISABLED` always record it
  for such a host. In the default mode the reader first connects to such a
  host as `sslmode=require` / `ssl-mode=REQUIRED` does and reconnects without
  TLS only when the server refuses TLS; the limitation then says that the
  server did not accept TLS. The reader decides from its own TLS negotiation,
  not from the server's report of the session, so a proxy that refuses TLS
  toward the reader cannot hide the limitation. The limitation describes the
  reader's own connection, not the onward connection from a pooler or proxy
  to the database. Loopback and Unix-socket scans, including the fixtures,
  produce the same output as before, and `catalog_complete` is unchanged.
- New dependencies, pinned by `engine/Cargo.lock`: rustls 0.23.43,
  rustls-webpki 0.103.14, rustls-pki-types 1.15.1, ring 0.17.14, untrusted
  0.9.0, and webpki-roots 0.26.11 and 1.0.10. The root certificate data in
  webpki-roots is licensed under CDLA-Permissive-2.0.
- `scan --cache-dir` entries are now authenticated with an HMAC-SHA256 tag.
  Before, an entry was checked only against an unkeyed SHA-256 checksum that
  anyone with the same release binary and catalog could recompute, so a forged
  entry in a checked-out tree could hide or invent body dependencies while the
  analysis still reported `complete`.
- The cache key is `SCHEMAGRAPH_CACHE_KEY` (at least 32 bytes) when it is set
  and not empty. Otherwise it is read from
  `${XDG_CONFIG_HOME:-$HOME/.config}/schemagraph/cache.key`, which is created
  with 32 random bytes and mode `0600` when missing. A key file that is a
  symbolic link, is owned by another user, has group or other permission bits,
  or holds fewer than 32 or more than 4096 bytes is rejected. A short key, an
  unset `HOME`, or a rejected key file disables the cache with a warning. The
  key is never printed.
- Entries with a missing or wrong tag, symbolic-link entries, and FIFOs or other
  special files are reported on stderr, reparsed, and overwritten. Entries are
  opened without following symbolic links and without blocking on FIFOs.
- The cache directory is a trusted input: keep it outside checked-out
  pull-request code, for example `${XDG_CACHE_HOME:-$HOME/.cache}/schemagraph`
  or `$RUNNER_TEMP/schemagraph-cache`. A missing directory is created with mode
  `0700`. A cache directory that is a symbolic link, is owned by another user,
  or is writable by group or other users disables the cache with a warning.
  Graph output and exit codes do not change when the cache is disabled.

## Changed

- A native PostgreSQL or MySQL/MariaDB scan of a host that is not a Unix
  socket or a loopback address now adds a `connection-not-encrypted:`
  limitation to the catalog document and the graph when the catalog was read
  over an unencrypted connection (details under Security). Loopback and
  Unix-socket scans, including the fixtures, keep their output.
- Cache format version 4 makes existing `--cache-dir` entries miss once; the
  next scan rewrites them. Caches restored from another machine or CI run are
  reused only when they were written with the same `SCHEMAGRAPH_CACHE_KEY`.
  Without that secret, each fresh runner creates its own key file and
  recomputes. Graph output is unchanged.
- An existing cache directory that is writable by group or other users, such as
  one created under umask 002 by an earlier version, now disables the cache with
  a warning until `chmod go-w` is applied to it.
- On non-Unix builds, which cannot check file ownership or open files without
  following symbolic links, `--cache-dir` is disabled with a warning.
- MCP `stats`, `cycles`, and `diagnostics` accept `max` (default 1024, at most
  10000) and keep the first `max` entries in CLI order. Only a cut list adds
  `truncated: true`, and `cycles` then also adds the full count as `total`;
  `stats` `totals` and `diagnostics` `summary` still count every entry. MCP
  not-found results list at most 64 `candidates` and add `candidatesTotal` and
  `candidatesTruncated: true` when cut. CLI output is unchanged.
- On every MCP tool, an integer argument outside its declared range (such as
  `max` above 10000, `depth` above 64, or a negative value) now returns an
  `isError: true` tool result whose text is `{"error": "…"}` with the allowed
  range, instead of JSON-RPC error -32602, so agents can correct the value and
  retry. Arguments of the wrong type, unknown arguments, and unknown tools are
  still JSON-RPC errors (-32602).
- JDBC probe: with pgjdbc, PostgreSQL columns are now split by exact schema
  and table name. `getColumns` treats both names as LIKE patterns, so a table
  also picked up the columns of other tables whose names matched its own:
  `a_b` also read `a1b`, `pct%name` also read `pctxname`, and a table in
  schema `my_app` also read the same-named table in `myxapp`. A backslash is
  the LIKE escape character, so `back\slash` read the columns of `backslash`,
  or none at all, in which case the catalog visibility check reported an
  uncollected column. Each table now keeps only its own columns. Snapshots
  collected again from such databases differ from older ones, and `review`
  against an older snapshot can report those columns as added or removed.
  Databases without such names produce the same documents as before.
- The Go probe (PostgreSQL) and the JDBC probe (PostgreSQL through pgjdbc)
  read columns, keys, and indexes, and the Go probe also triggers, once per
  schema instead of once per object; see `PERFORMANCE.md`. Successful
  collections produce the same output, apart from the JDBC column change
  above. A failed schema-wide catalog query now affects every object in the
  schema instead of one object. The Go probe leaves that part empty and
  records its usual limitation once. The JDBC probe records its usual
  per-object limitation for each object and, for indexes, still falls back to
  `getIndexInfo`.
- Go probe: MySQL and MariaDB constraints now list only their own key
  columns. The probe joined `table_constraints` with `key_column_usage`, and
  MariaDB compared the names in that join without regard to case or accents.
  A constraint with a shared name (`PRIMARY`, or `UNIQUE` keys with the same
  name) therefore also listed the key columns of tables whose names differed
  only in case or accents, such as `P` and `p` or `resume` and `résumé`, and of
  same-named tables in a schema whose name differed only in case. The order of
  those columns also varied between servers. Each constraint now keeps only its
  own table's key columns, as the native reader already did. MySQL documents
  are unchanged, and so are MariaDB documents without such names. Snapshots
  collected again from such databases differ from older ones, and `review`
  against an older snapshot can report `constraints-changed` for those tables.
- The Go probe (MySQL and MariaDB) reads primary-key positions, columns,
  constraints, indexes, triggers, and routine parameters once per schema
  instead of once per object or routine; see `PERFORMANCE.md`. Routine
  parameters are still read one routine at a time for names that the server's
  case- and accent-insensitive comparison could match with another name, and
  for every routine of a schema with a routine name that is not printable
  ASCII or that ends with a space. Constraints are still read one table at a
  time for a table in which two constraints share a name, such as a `UNIQUE`
  key and a foreign key. Successful collections produce the same output, apart
  from the constraint change above.
  A failed schema-wide catalog query now leaves that part empty for every
  object in the schema and records its usual limitation once. If the
  schema-wide routine parameter query fails, every routine in the schema
  records its usual limitation and has no signature.

# schemagraph 0.7.1

This patch protects local inputs and saved snapshots during file exports.
It also corrects SQLite primary-key nullability in the native, Go, and JDBC
collectors. Catalog and graph document formats are unchanged.

## SQLite primary-key nullability

- A primary key does not always make a SQLite column non-nullable. Ordinary
  rowid-table text/composite keys, `INT PRIMARY KEY`, and the column constraint
  `INTEGER PRIMARY KEY DESC` now retain nullable metadata unless explicitly
  constrained. Actual `INTEGER PRIMARY KEY` rowid aliases, `STRICT` and
  `WITHOUT ROWID` primary keys, and explicit `NOT NULL` remain non-nullable.
- Recollect SQLite snapshots to obtain the corrected metadata. Compared with
  older snapshots, `nullable` values can change; adding or removing `NOT NULL`
  is reported by `review` as `column-nullability-changed` (`review-required`).
  This changes collected metadata, not the database schema or stored data.
- The shared fixture checks 9 table shapes and 11 columns against actual SQLite
  storage, all three collectors, and bidirectional `NOT NULL` review results.

## Safer file output

- `scan`, `merge`, `facts`, and `openlineage` finish and sync a temporary file
  before atomically replacing the destination. A write or serialization failure
  preserves the previous snapshot. OpenLineage file output streams its events.
- Output preflight rejects overwriting catalog/graph inputs, the source SQLite
  database, and collected `--sql-dir` files. SQLite URL encoding and `file:` URIs,
  canonical path aliases, and Unix hard links are checked. Encoded `:memory:`
  SQLite URLs remain supported.
- Symlink, special-file, and read-only output destinations are rejected. Two
  output filenames in the same directory must differ by more than letter case.
  Existing file permissions are preserved; new files are private (`0600` on Unix).
- `scan --emit-document` stages both outputs before publishing either. The two
  renames are independent, not a multi-file transaction; stdout and shell
  redirection do not have the atomic-file guarantee.

## Container exports

For host-readable bind-mounted files, use `docker run --user "$(id -u):$(id -g)"`.
The image still defaults to non-root UID/GID `65532:65532`; private files owned by
that user must be read by the same user. The container smoke checks both paths.
See [installation instructions](INSTALLATION.md#docker-with-host-readable-output).

## Upgrade and validation

The [v0.7.1 GitHub binary release](https://github.com/ictechgy/schemagraph/releases/tag/v0.7.1)
was published and verified on 2026-10-13 UTC. The Linux x86_64/macOS arm64
archives, standalone JDBC JAR and `SHA256SUMS` passed the
[release workflow](https://github.com/ictechgy/schemagraph/actions/runs/38450161095)
and public-download checksum checks. Clean Linux CLI/Go and Java 21 JDBC
consumer checks passed. Use the verified binary pin in [INSTALLATION.md](INSTALLATION.md).

Other release coordinates remain targets: `schemagraph-cli` 0.7.1 (with
`--locked`), Action pin `ictechgy/schemagraph@v0.7.1`, and JDBC artifact
`io.github.ictechgy:schemagraph-probe:0.7.1`. This binary release does not verify
crates.io or Maven Central/GitHub Maven Packages publication, Action consumer
installation, or Pages deployment. All six Rust crate versions and the JDBC
manifest align at 0.7.1; third-party dependency versions are unchanged.

The original file-output regression run recorded 440 Rust tests, a regression
that fails with the old writer, real SQLite output-contract checks, and container
command tests. That count is historical evidence for the file-output change,
not the current full-suite total. The selected release source must pass source
and fixture checks; release artifacts and platform/container end-to-end checks
remain additional release CI gates. A version bump does not publish an artifact.

---

# schemagraph 0.7.0

This release makes `query` and `impact` output joinable by downstream tools:
versioned JSON with a `via` parent on every neighbor, a multi-subject isthmus
`language-traversal` format for cross-language `trace`, and a stable
`symbol.usr` on every `facts` relation. Existing JSON fields keep their
meaning; only new keys are added.

## Behavior changes

- `query`/`impact --format language-traversal` exits 1 when any subject cannot
  be resolved, **after** writing the document. Scripts that treat any nonzero
  exit as "no output" should read the document and check each root's `symbol`
  (or the `root-not-found:` limitation) instead.
- `query` and `impact` JSON gain top-level `format`/`version` and a `via` field
  on each neighbor. Consumers that reject unknown keys must accept them.
- The unbudgeted library functions `analysis::query` and `analysis::impact` no
  longer follow edges to unregistered vertices (see Upgrade notes).

## Traversal output for downstream joins

- `query` and `impact` JSON (CLI and MCP) now carry top-level `format`
  (`schemagraph-query`, `schemagraph-impact`) and `version: 1`. New keys,
  including ones inside nested objects, do not change the version; it increases
  only when an existing key changes meaning or type. Earlier reports have no
  `format` key. `notFound`
  responses are unchanged and carry no `format`.
- Each `query` and `impact` neighbor now carries `via`, the vertex before it on
  a shortest path from the subject. Direct neighbors have the subject as `via`;
  when several parents are equally close, the lexicographically smallest id is
  chosen, so output stays deterministic. `review` findings list impacted
  objects with the same field. Existing fields keep their meaning.

## language-traversal output

- `impact` and `query` accept `--format language-traversal`, which writes an
  isthmus `language-traversal` v1 document for cross-language `trace` joins.
  `impact` reports `dependents`; `query` requires `--direction dependencies` or
  `--direction dependents` and honors `--depth`. Both accept several subjects
  and traverse them in one multi-root pass under a single visited/edge budget.
- Each reached vertex carries `symbol` (`usr` and `qualifiedName`, both the
  vertex id that `facts` writes), `via`, `depth` from the nearest subject,
  `relationships` (edge kinds seen), and `roots`: every subject index that
  reaches it within the depth, capped at 64 per vertex with top-level
  `rootsTruncated`. Output is ordered by depth, then id.
- A subject reached from another subject is listed in `reached` too, with only
  the other subjects in its `roots` and `depth`/`via` measured from them, so
  passing every table of a database keeps each FK dependent. A subject reached
  only from itself is not listed.
- The header records `tool`, `generatedAt` (`--generated-at` pins it),
  `platform: "sql"`, `project` (`--project`, canonicalized like `facts`),
  optional `revision` (`--revision`), and `graphRevision`, the SHA-256 of the
  graph.json bytes read.
- An unresolved subject keeps its index without `symbol`, adds a
  `root-not-found:` limitation and truncation reason, and the command exits 1
  after writing the document. The missing `symbol` (or the limitation) is the
  per-root signal; `truncated` only says the document is not complete.
- `--max` caps the combined `reached` list across all subjects, keeping the
  nearest (depth, then id). The default JSON sorts by id before cutting, so with
  one subject the two formats agree only when nothing is cut.
- The new options do not affect the default JSON output of `query` and
  `impact`, which still takes one subject; they are rejected without
  `--format language-traversal`. MCP tools are unchanged.
- CI's bridge-facts check now runs every `facts` usr from real SQLite and
  PostgreSQL scans through multi-root `language-traversal` and compares each
  subject's reached set and depths with separate single-subject `impact` runs.

## isthmus facts

- `facts` now sets `symbol.usr` on every `relation-decl` to the same vertex id
  as `symbol.qualifiedName` (kept unchanged). isthmus treats `usr` as the
  producer's stable identifier, so a relation found through a persistence join
  can be passed to `schemagraph query` or `impact` without a platform-specific
  lookup. CI checks that every `usr` resolves as the `impact` subject in the
  graph from the same SQLite and PostgreSQL scans.

## Upgrade notes

- The CLI `query` and `impact` subject argument is now variadic (`<NAMES>...`).
  With the default `--format json`, passing more than one name is a usage error
  (exit 2), as before.

- `schemagraph_analysis::Neighbor` gains a public `via` field. Code that builds
  `Neighbor` with a struct literal must set it.
- The unbudgeted library functions `analysis::query` and `analysis::impact` no
  longer traverse edges whose endpoint is not a registered vertex, matching the
  budgeted traversal used by the CLI and MCP. Reading `graph.json` already
  drops such edges.

## Upgrade and validation

Install the CLI with `cargo install schemagraph-cli --version 0.7.0 --locked`,
or use the Linux x86_64/macOS arm64 release archives. The Action can be
referenced as `ictechgy/schemagraph@v0.7.0`.

All six Rust crates move to 0.7.0 because `Neighbor` gains a public field and
the CLI gains new options. The JDBC and Go probes have no code changes; the
probe version moves to 0.7.0 only to stay aligned with the engine
(`io.github.ictechgy:schemagraph-probe:0.7.0`). Catalog and graph document
formats are unchanged.

The `language-traversal` output is consumed by isthmus `trace`, which needs an
isthmus release that includes language-traversal input (isthmus-cli 0.9.0 does
not).

---

# schemagraph 0.6.0

This release adds agent-facing discovery tools, catalog lint rules, an
observation-based unused-object report, and OpenLineage export. It also fixes
PostgreSQL collection gaps found while validating them.

## Discovery and MCP

- `schemagraph search <pattern>` finds vertices by a case-insensitive name
  fragment or a `*`/`?` glob. The default `names` detail lists ids; `summary`
  adds kind, schema, name, and neighbor counts. `total` and `truncated` report
  what was cut.
- The MCP server adds `search`, `dead`, `cycles`, `lint`, `stats`, and `unused`
  tools, each returning the same JSON as the CLI, plus two read-only resources:
  a snapshot summary and the agent skill contract.
- `serve --config/--retain/--as-of` sets the `dead` retention policy at startup.
  `serve` does not read `schemagraph.toml` from its working directory, and tool
  arguments never name files. `review` is not exposed, since it needs two
  snapshots.

## Catalog lint

- `fk-type-mismatch` reports a foreign-key column whose declared type differs
  from the referenced column (PostgreSQL `serial` shorthands compare as their
  integer types; references that omit target columns use the referenced key).
- `table-without-primary-key` and `duplicate-index` are advisory: they are
  reported but never fail `lint --strict`, which now uses `blockingCount`.
  Primary-key absence is confirmed only for a complete catalog, and duplicate
  indexes stay unverified because index access methods are not collected.
- Graph metadata carries `schema_metadata.catalog_complete` when the collector
  declared a complete catalog.

## Unused tables and indexes

- `schemagraph unused` (CLI and MCP) reports tables and indexes with zero
  observed reads since `usage.since`, with facts that weaken a removal reading:
  uniqueness, constraint backing, covered foreign keys, SQL references, missing
  index counters, missing scan counts, and unknown windows. Objects without
  counters are counted as unobserved. It is an observation, not a deletion
  verdict.
- Table usage may carry `scans` (sequential plus index scans), so a table polled
  while empty is not reported. PostgreSQL partitioned parents carry no usage,
  and `track_counts = off` records no table or index usage with a limitation.

## OpenLineage export

- `schemagraph openlineage --namespace <uri>` writes one OpenLineage RunEvent
  (spec 2-0-2) per SQL body that produces a dataset, with schema and column
  lineage facets. Value lineage is `DIRECT` without a subtype; join and filter
  columns are dataset-level `INDIRECT` entries for views only. Jobs with partial
  analysis carry a `schemagraphAnalysis` facet. Fixing `--event-time` makes the
  output reproducible; `runId` is derived from the event content.

## Fixes

- PostgreSQL native and Go collectors now fill `pk_position` from the primary-key
  constraint; the engine also repairs documents that omitted it. Previously the
  FK primary-key-prefix lint could not confirm PostgreSQL coverage.

## Upgrade and validation

Install the CLI with `cargo install schemagraph-cli --version 0.6.0 --locked`,
or use the Linux x86_64/macOS arm64 release archives. Maven coordinates are
`io.github.ictechgy:schemagraph-probe:0.6.0`. The JDBC and Go probes collect
table scan counts and check `track_counts`. The Action can be referenced as
`ictechgy/schemagraph@v0.6.0`.

All six Rust crates move to 0.6.0 because of new public modules and fields.
Catalog v1/v2 and graph v2 gain optional fields (`usage.scans`,
`schema_metadata.catalog_complete`) that older readers ignore; existing fields
keep their meaning. `lint --strict` results do not change for existing rules.

New CI checks run the lint rules, `unused`, and OpenLineage export against real
PostgreSQL (native, Go, and JDBC collectors for the first two). OpenLineage
events are validated against pinned official schemas; ingestion by a specific
catalog has not been tested.

---

# schemagraph 0.5.1

This patch release fixes PostgreSQL materialized-view column collection and
adds `facts`, an export of catalog declarations for isthmus.

## PostgreSQL materialized views

- The native and Go PostgreSQL collectors now read materialized-view columns.
  In 0.5.0 these columns were empty, while the catalog visibility check still
  counted them. Owner-privileged scans of any database with a materialized view
  reported `catalog_complete: false` with a misleading permissions limitation,
  and reviews of those documents were `unverified`. The JDBC probe already
  collected these columns.
- Both collectors share one column query. Materialized-view columns follow the
  same privilege rule, `data_type` spelling, and nullability as
  `information_schema.columns` reports for tables. Materialized-view names
  remain visible through `pg_matviews` regardless of table privileges.
- Graphs of such databases now include materialized-view column vertices.
  Re-collect review baselines that were taken with 0.5.0.

## isthmus bridge-facts export

- `schemagraph facts --document <catalog>` writes an isthmus bridge-facts v1
  document (`platform: "sql"`, `target: "persistence"`). It declares tables,
  views, materialized views, and their columns as `relation-decl` facts. Each
  `symbol.qualifiedName` is the vertex id in the graph built from the same
  catalog. Incomplete catalogs carry a `catalog-coverage:` limitation so
  isthmus reports missing declarations as unverified.
- `generatedAt` fails with an explanation instead of recording a false time
  when the host clock is before 1970 or after 9999.
- Joining these documents needs an isthmus build with the persistence domain.
  isthmus 0.9.0 does not include it.

## Upgrade and validation

Install the CLI with `cargo install schemagraph-cli --version 0.5.1 --locked`,
or use the Linux x86_64/macOS arm64 release archives. Maven coordinates are
`io.github.ictechgy:schemagraph-probe:0.5.1`; the JDBC probe is unchanged apart
from its version. The Action can be referenced as `ictechgy/schemagraph@v0.5.1`.

All six Rust crates move to 0.5.1. `schemagraph-source` adds the public
`bridge_facts` module; existing public APIs, catalog v1/v2, and graph v2 are
unchanged.

`facts` output is checked in CI against declarations read directly from real
SQLite and PostgreSQL system catalogs, and against the graph from the same scan
in both directions. Consumption by isthmus was verified locally against its
development build; CI records that step as partial. Restricted-role PostgreSQL
collection with a materialized view is verified for the native, Go, and JDBC
collectors.

---

# schemagraph 0.5.0

This release adds policy-driven schema reviews, static DML column lineage,
external SQL imports, and dependency-aware analysis caching.

## Schema reviews in CI

- Review policies assign severity and a failure threshold. Fingerprints bind a
  finding to its structure and collection identity; reviewed baselines and
  dated waivers remain visible in reports.
- JSON, Markdown, and SARIF share the same review decision. SARIF uses logical
  database locations and does not invent SQL file positions.
- The consumer GitHub Action produces all three reports and a job summary, with
  bounded inputs, timeouts, immutable-input checks, and cancellation cleanup.
- Index predicates, UNIQUE index additions, and empty schema changes are now
  included in reviews. Incomplete collection and missing database identity
  cannot be suppressed into a successful comparison.

## Column dependencies and cache reuse

- INSERT SELECT, CTAS/SELECT INTO, UPDATE, and MERGE record column writes,
  expression/predicate reads, and value-lineage edges within the supported
  static subset. UNION SELECT INTO preserves both input value sources.
- Straight-line temporary relations are local symbols, never invented catalog
  vertices. Declared scalar variables and trigger transition rows are resolved
  separately from ordinary SQL columns.
- Self-updates retain read/write facts and report `SG_TEMPORAL_SELF_LINEAGE`
  with partial analysis instead of adding a false schema self-cycle.
- Unrelated catalog changes can reuse analysis with a verified resolution
  footprint. Uncertain paths use conservative whole-catalog invalidation;
  owner, write, endpoint, and provenance checks protect cached DML effects.

## External inputs and operations

- `schemagraph import` accepts dbt compiled model SQL and bounded query-log
  JSONL. Stable query identities, SQL/input hashes, collection context, and
  observation windows are preserved. Execution counts are not fabricated into
  database usage statistics.
- Imports validate file-descriptor, path, size, identity, and output ownership
  boundaries. They require a supported Unix runner and two new output files.
- PostgreSQL collection detects measured catalog omissions under restricted
  permissions. JDBC reads view/trigger definitions from native catalogs.
- A pinned, non-root Docker build, verified support matrix, and additional
  JDBC/large-body benchmarks are included. No hosted container registry is
  required to build the image from this tag.
- Maven Pages publication is explicit and builds the selected release tag;
  ordinary main merges do not publish an existing version again.

## Upgrade and validation

Install the CLI with `cargo install schemagraph-cli --version 0.5.0 --locked`,
or use the Linux x86_64/macOS arm64 release archives. Maven coordinates are
`io.github.ictechgy:schemagraph-probe:0.5.0`; the standalone probe requires
Java 17. The Action can be referenced as `ictechgy/schemagraph@v0.5.0` or by its
full source commit.

The six Rust crates move together to 0.5.0 because public parser/cache types
changed. Catalog v1/v2 and graph v2 remain supported. Local cache format changes
invalidate older entries automatically. New column coverage can expose partial
analysis in bodies previously assessed only at object level; inspect diagnostics
when adopting `review --require-complete`.

Independent DML expectations were fixed before analyzer evaluation. Validation
covers SQLite, PostgreSQL, SQL Server, and Oracle, with full uncached/cold/warm
graph equivalence; existing DB fixtures and public accuracy cases remain in CI.
The static subset, declared observation windows, and full in-memory catalog/graph
boundary still apply. These checks do not certify every SQL dialect or procedural
control path.

See [review/Action usage](REVIEW-ACTION.md), [external SQL imports](EXTERNAL-SQL.md),
[DML evidence](DML-ACCURACY.md), [support](SUPPORT-MATRIX.md), and
[performance measurements](PERFORMANCE.md).

# Publication channels

Each channel is published and checked separately; a tag or a GitHub Release does
not imply that the crates or the Maven artifact exist. Checked on 2026-11-03 against
GitHub Releases, the crates.io API and Maven Central metadata.

| Version | GitHub Release (binaries) | crates.io (`schemagraph-*`) | Maven Central (`io.github.ictechgy:schemagraph-probe`) |
| --- | --- | --- | --- |
| 0.9.0 | yes | yes | yes |
| 0.8.1 | yes | no | yes |
| 0.8.0 | yes | no | yes |
| 0.7.1 | yes | no | no |
| 0.7.0 | yes | yes | yes |
| 0.6.0 | yes | yes | yes |
| 0.5.1 | yes | yes | yes |
| 0.5.0 | yes | yes | yes |
| 0.4.0–0.4.3 | yes | yes | yes |
| 0.3.0 | no (notes only) | yes | yes |
| 0.1.0–0.2.0 | no (notes only) | yes | no |

The 0.1.0–0.3.0 GitHub Releases are release notes without attached archives;
prebuilt binaries start with 0.4.0 (asset counts checked on 2026-11-09).

Cargo users therefore received the 0.7.1 file-output protection and SQLite
nullability fixes and the 0.8.x `merge`, `openlineage` and SQLite migration helper
changes only with 0.9.0. Statements such as "already shipped in 0.8.1" above refer
to the binary and Maven channels.
