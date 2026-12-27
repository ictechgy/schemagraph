package schemagraph.probe

import java.nio.file.Files
import java.nio.file.Path
import java.sql.Connection
import java.sql.DatabaseMetaData
import java.sql.DriverManager
import java.sql.Statement
import java.util.Locale
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/**
 * SQLite 제약 수집이 sqlite-jdbc의 getPrimaryKeys·getImportedKeys를 부르지 않는지 본다. 드라이버는 호출마다
 * sqlite_schema 전체를 훑고 FK 행마다 한 번 더 훑어, 테이블 수의 제곱으로 느려진다(PERFORMANCE.md의 JDBC
 * SQLite 절). PK는 드라이버와 같은 문서를, FK는 foreign_key_list의 사실을 그대로 내야 한다.
 */
class SQLiteConstraintsTest {
    /**
     * 실제 sqlite-jdbc 연결에 위임하며 드라이버 키 메타데이터 호출과 실행한 SQL을 기록한다.
     * [driverVersion]을 주면 그 값을 드라이버 버전으로 보고해 드라이버 메타데이터 경로를 강제한다.
     */
    private class RecordingConnection(private val real: Connection, private val driverVersion: String? = null) {
        /** getPrimaryKeys·getImportedKeys 호출 — "메서드:테이블" 꼴. */
        val keyMetadataCalls = mutableListOf<String>()

        /** createStatement로 실행한 SQL 원문. */
        val statements = mutableListOf<String>()

        private val metadata: DatabaseMetaData = real.metaData.let { target ->
            proxy(DatabaseMetaData::class.java) { method, args ->
                if (method.name == "getPrimaryKeys" || method.name == "getImportedKeys") {
                    keyMetadataCalls += "${method.name}:${args[2]}"
                }
                if (method.name == "getDriverVersion" && driverVersion != null) driverVersion
                else invokeOn(target, method, args)
            }
        }

        val connection: Connection = proxy(Connection::class.java) { method, args ->
            when (method.name) {
                "getMetaData" -> metadata
                "createStatement" -> recording(invokeOn(real, method, args) as Statement)
                else -> invokeOn(real, method, args)
            }
        }

        private fun recording(target: Statement): Statement = proxy(Statement::class.java) { method, args ->
            if (method.name == "executeQuery" || method.name == "execute") statements += args[0] as String
            invokeOn(target, method, args)
        }
    }

    /** 드라이버와 대조할 스키마 하나. [driverPath]는 드라이버가 예외를 던져 메타데이터를 그대로 불러야 하는 호출이다. */
    private class KeyCase(val label: String, val script: String, val driverPath: Set<String> = emptySet())

    /** 앞 테이블을 참조하는 테이블 [count]개 — 이름 있는 FK, 이름 없는 FK, 컬럼 생략 참조를 섞는다. */
    private fun chain(count: Int): String = buildString {
        appendLine("CREATE TABLE t0 (id INTEGER PRIMARY KEY);")
        for (index in 1 until count) {
            val reference = when (index % 3) {
                0 -> "prev INTEGER, CONSTRAINT fk_$index FOREIGN KEY (prev) REFERENCES t${index - 1}(id)"
                1 -> "prev INTEGER REFERENCES t${index - 1}(id)"
                else -> "prev INTEGER REFERENCES t${index - 1}"
            }
            appendLine("CREATE TABLE t$index (id INTEGER PRIMARY KEY, $reference);")
        }
    }

    /** 드라이버의 PK 결과문(UNION)은 500항까지만 된다(번들 SQLite MAX_COMPOUND_SELECT). */
    private fun wide(): String = buildString {
        appendLine("CREATE TABLE p (id INTEGER PRIMARY KEY);")
        for (count in listOf(500, 501)) {
            appendLine("CREATE TABLE w$count (${(0 until count).joinToString { "c$it INTEGER REFERENCES p(id)" }});")
            val keys = (0 until count).joinToString { "k$it" }
            appendLine("CREATE TABLE pk$count ($keys, PRIMARY KEY ($keys));")
        }
    }

    private val cases = listOf(
        KeyCase("named and unnamed keys", """
            CREATE TABLE parent (id INTEGER PRIMARY KEY, code TEXT UNIQUE);
            CREATE TABLE named_pk (a TEXT, b INTEGER, CONSTRAINT pk_named PRIMARY KEY (a, b));
            CREATE TABLE child (
                id INTEGER PRIMARY KEY,
                parent_id INTEGER CONSTRAINT fk_inline REFERENCES parent(id),
                code TEXT, a TEXT, b INTEGER,
                CONSTRAINT fk_code FOREIGN KEY (code) REFERENCES parent(code),
                FOREIGN KEY (a, b) REFERENCES named_pk(a, b)
            );
            CREATE TABLE twice (x INTEGER REFERENCES parent(id), y INTEGER REFERENCES parent(id));
            CREATE TABLE twice_named (
                x INTEGER, y INTEGER,
                CONSTRAINT fk_x FOREIGN KEY (x) REFERENCES parent(id),
                CONSTRAINT fk_y FOREIGN KEY (y) REFERENCES parent(id)
            );
            CREATE TABLE implicit_ref (p INTEGER REFERENCES parent, a TEXT, b INTEGER, FOREIGN KEY (a, b) REFERENCES named_pk);
            CREATE TABLE q (a, b, PRIMARY KEY (a, b));
            CREATE TABLE ties (x REFERENCES parent(id), y REFERENCES parent(id), z REFERENCES q, w, v, FOREIGN KEY (w, v) REFERENCES q);
            CREATE TABLE misaligned (
                a INTEGER, b INTEGER, c INTEGER,
                CONSTRAINT first_fk FOREIGN KEY (a) REFERENCES parent(id),
                FOREIGN KEY (b) REFERENCES q(a),
                CONSTRAINT "bad-name" FOREIGN KEY (c) REFERENCES parent(id)
            );
            CREATE TABLE same_names (
                a INTEGER, b INTEGER,
                CONSTRAINT same FOREIGN KEY (a) REFERENCES parent(id),
                CONSTRAINT same FOREIGN KEY (b) REFERENCES q(a)
            );
        """.trimIndent()),
        KeyCase("quoted and mixed-case names", """
            CREATE TABLE "Mixed Parent" ("Id" INTEGER, [Name] TEXT, `Kind` TEXT, CONSTRAINT "PK Mixed" PRIMARY KEY ("Id", [Name]));
            CREATE TABLE "Child""Q" ("Ref" INTEGER, "Nm" TEXT, CONSTRAINT "fk_Mixed" FOREIGN KEY ("Ref", "Nm") REFERENCES "Mixed Parent"("Id", [Name]));
            CREATE TABLE lower_ref (r INTEGER PRIMARY KEY REFERENCES "MIXED PARENT"("ID"), s TEXT REFERENCES "mixed parent");
            CREATE TABLE "Ärger" (id INTEGER PRIMARY KEY, x INTEGER, CONSTRAINT fk_one FOREIGN KEY (id) REFERENCES lower_ref(r), CONSTRAINT fk_two FOREIGN KEY (x) REFERENCES "Mixed Parent"("Id"));
            CREATE TABLE "ärger" (id INTEGER PRIMARY KEY REFERENCES lower_ref(r));
            CREATE TABLE "İndex" (id INTEGER PRIMARY KEY, CONSTRAINT fk_dot FOREIGN KEY (id) REFERENCES lower_ref(r));
            CREATE TABLE UPPER_T (id INTEGER PRIMARY KEY, CONSTRAINT fk_upper FOREIGN KEY (id) REFERENCES lower_ref);
            CREATE TABLE PARENT (ID INTEGER PRIMARY KEY);
            CREATE TABLE ITEMS (ID INTEGER PRIMARY KEY, P INTEGER, CONSTRAINT FK_ITEMS FOREIGN KEY (P) REFERENCES PARENT(ID));
            CREATE TABLE INDEXED (ID INTEGER PRIMARY KEY, CONSTRAINT FK_INDEXED FOREIGN KEY (ID) REFERENCES PARENT);
        """.trimIndent()),
        KeyCase("single quotes in names", """
            CREATE TABLE "o'neil" (id INTEGER, code TEXT, CONSTRAINT "pk'quoted" PRIMARY KEY (id));
            CREATE TABLE "it's" (a INTEGER REFERENCES "o'neil"(id), b INTEGER REFERENCES "o'neil", c TEXT,
                CONSTRAINT fk_code FOREIGN KEY (c) REFERENCES "o'neil"(code));
            CREATE TABLE "a''b" (id INTEGER PRIMARY KEY REFERENCES "o'neil"(id));
            CREATE TABLE quoted_target (r INTEGER REFERENCES "o'neil"(id), s INTEGER REFERENCES "o'neil", t INTEGER REFERENCES "a''b");
            CREATE TABLE plain ("col'q" INTEGER PRIMARY KEY);
            CREATE TABLE to_plain (z INTEGER REFERENCES plain);
        """.trimIndent()),
        KeyCase("virtual tables and their shadow tables", """
            CREATE VIRTUAL TABLE docs USING fts5(body);
            CREATE VIRTUAL TABLE rt USING rtree(id, min_x, max_x);
            CREATE TABLE doc_notes (id INTEGER PRIMARY KEY, rt_id INTEGER REFERENCES rt_rowid);
        """.trimIndent()),
        KeyCase("rowid and without rowid tables", """
            CREATE TABLE ipk (id INTEGER PRIMARY KEY, v TEXT);
            CREATE TABLE ipk_desc (id INTEGER PRIMARY KEY DESC);
            CREATE TABLE table_desc (id INTEGER, PRIMARY KEY (id DESC));
            CREATE TABLE collated (a TEXT, b TEXT, PRIMARY KEY (a COLLATE NOCASE, b));
            CREATE TABLE wr (a TEXT, b INTEGER, c INTEGER REFERENCES ipk(id), PRIMARY KEY (b, a)) WITHOUT ROWID;
            CREATE TABLE strict_t (id TEXT PRIMARY KEY, r INTEGER REFERENCES wr) STRICT;
        """.trimIndent()),
        KeyCase("comments and line breaks", """
            CREATE TABLE target (id INTEGER PRIMARY KEY);
            CREATE TABLE commented (
                -- PRIMARY KEY (ghost) 주석 속 PK
                id INTEGER /* CONSTRAINT fake FOREIGN KEY (id) */ PRIMARY KEY,
                p INTEGER,
                CONSTRAINT
                    fk_split
                FOREIGN    KEY
                (p) REFERENCES target (id)
            );
            CREATE TABLE weird_pk_name (a TEXT CONSTRAINT nn NOT NULL, b TEXT, PRIMARY KEY (a, b));
            CREATE TABLE empty_list (a TEXT, CHECK (a <> 'PRIMARY KEY ()'));
            CREATE TABLE double_quoted (`"q"` TEXT PRIMARY KEY);
            CREATE TABLE spaced (" s " TEXT PRIMARY KEY);
        """.trimIndent()),
        KeyCase("views and triggers", """
            CREATE TABLE base (id INTEGER PRIMARY KEY, a TEXT);
            CREATE VIEW v_pk AS SELECT id, a FROM base WHERE a <> 'PRIMARY KEY (a)';
            CREATE VIEW v_plain AS SELECT id FROM base;
            CREATE TRIGGER late AFTER INSERT ON base BEGIN SELECT 1; END;
            CREATE TABLE late (id INTEGER PRIMARY KEY, CONSTRAINT fk_late FOREIGN KEY (id) REFERENCES base(id));
            CREATE TABLE gone (x INTEGER);
            CREATE VIEW v_broken AS SELECT x FROM gone;
            DROP TABLE gone;
        """.trimIndent(), setOf("getPrimaryKeys:v_broken")),
        KeyCase("driver failures stay on the driver path", """
            CREATE TABLE ipk (id INTEGER PRIMARY KEY);
            CREATE TABLE " " (id INTEGER PRIMARY KEY, p INTEGER REFERENCES ipk(id));
            CREATE TABLE nopk (a TEXT);
            CREATE TABLE to_nopk (x INTEGER REFERENCES nopk);
            CREATE TABLE to_missing (x INTEGER REFERENCES nowhere);
            CREATE TABLE empty_pk (a TEXT, b TEXT, CHECK (a <> 'PRIMARY KEY (,)'));
            CREATE TABLE odd_ref_a (a INTEGER REFERENCES sqlite_master(rowid));
            CREATE TABLE odd_ref_b (b INTEGER REFERENCES SQLITE_MASTER);
        """.trimIndent(), setOf("getPrimaryKeys: ", "getPrimaryKeys:empty_pk")),
        KeyCase("wide keys", wide(), setOf("getPrimaryKeys:pk501")),
        KeyCase("attached and temporary schemas", """
            ATTACH ':memory:' AS aux;
            CREATE TABLE aux.only_aux (id INTEGER PRIMARY KEY, k TEXT);
            CREATE TABLE aux.shared (id INTEGER PRIMARY KEY, z TEXT);
            CREATE TABLE shared (id INTEGER PRIMARY KEY, q TEXT, CONSTRAINT fk_shared FOREIGN KEY (q) REFERENCES only_aux(k));
            CREATE TABLE refs_aux (a INTEGER REFERENCES only_aux(id), b INTEGER REFERENCES shared(id));
            CREATE TABLE refs_aux_implicit (a INTEGER REFERENCES only_aux);
            CREATE TEMP TABLE shadow_target (id INTEGER PRIMARY KEY);
            CREATE TABLE shadowed (id INTEGER PRIMARY KEY, w INTEGER REFERENCES refs_aux(a));
            CREATE TEMP TABLE shadowed (id INTEGER, t INTEGER REFERENCES shadow_target(id));
        """.trimIndent()),
    )

    /** 저장소 fixture도 같은 대조를 거친다 — 교차 생산자 패리티가 쓰는 이름 있는 제약 fixture를 포함한다. */
    private fun fixtureCases(): List<KeyCase> =
        listOf("../Fixtures/sqlite/basic.sql", "../Fixtures/sqlite/named-constraints.sql", "../Fixtures/sqlite-nullability.sql")
            .map { KeyCase(it, Files.readString(Path.of(it))) }

    /** NDJSON 스트리밍 경로도 같은 constraintsOf를 타는지 행 단위로 본다. */
    private fun streamed(connection: Connection): List<String> =
        buildList { Extractor(connection, "sqlite", emptyList()).extractStreaming(2) { add(it) } }

    /** 객체·limitation 단위로 어긋남을 적는다 — 한 사례의 첫 차이에서 멈추지 않게 모은다. */
    private fun differences(label: String, actual: CatalogDocument, expected: CatalogDocument): List<String> {
        if (mapper.writeValueAsString(actual) == mapper.writeValueAsString(expected)) return emptyList()
        val expectedObjects = expected.schemas.flatMap { it.objects }.associateBy { it.name }
        val found = actual.schemas.flatMap { it.objects }.mapNotNull { obj ->
            val other = expectedObjects[obj.name]
            if (obj == other) null
            else "$label/${obj.name}: replicated ${obj.constraints} ${obj.columns.map { it.name to it.pkPosition }} " +
                "driver ${other?.constraints} ${other?.columns?.map { it.name to it.pkPosition }}"
        }.toMutableList()
        if (actual.limitations != expected.limitations) found += "$label: limitations ${actual.limitations} driver ${expected.limitations}"
        return found.ifEmpty { listOf("$label: documents differ outside objects and limitations") }
    }

    /** 같은 연결에서 옮긴 경로와 드라이버 경로의 JSON·NDJSON 문서, 드라이버 호출 범위를 대조한다. */
    private fun compare(case: KeyCase): List<String> = DriverManager.getConnection("jdbc:sqlite::memory:").use { real ->
        real.createStatement().use { it.executeUpdate(case.script) }
        val replicated = RecordingConnection(real)
        val driver = RecordingConnection(real, driverVersion = "driver-path")
        val actual = Extractor(replicated.connection, "sqlite", emptyList()).extract()
        val expected = Extractor(driver.connection, "sqlite", emptyList()).extract()
        val calls = replicated.keyMetadataCalls.toSet()
        buildList {
            if (actual.schemas.none { it.objects.isNotEmpty() }) add("${case.label}: no objects were collected")
            addAll(differences(case.label, actual, expected))
            if (calls != case.driverPath) add("${case.label}: driver key metadata ${calls.sorted()} expected ${case.driverPath.sorted()}")
            if (streamed(replicated.connection) != streamed(driver.connection)) add("${case.label}: NDJSON records differ")
        }
    }

    @Test
    fun sqliteKeysSkipDriverMetadataAndReadTheSchemaTextOnce() {
        DriverManager.getConnection("jdbc:sqlite::memory:").use { real ->
            real.createStatement().use { it.executeUpdate(chain(120)) }
            val recording = RecordingConnection(real)
            val objects = Extractor(recording.connection, "sqlite", emptyList()).extract().schemas.single().objects
            assertEquals(120, objects.size)
            assertEquals(119, objects.sumOf { obj -> obj.constraints.count { it.kind == "fk" } })
            // 번들 드라이버를 올리면 SQLiteConstraints.kt의 규칙을 새 드라이버 소스와 대조한 뒤 버전 상수를 바꾼다.
            assertEquals(emptyList(), recording.keyMetadataCalls, "sqlite-jdbc ${real.metaData.driverVersion}")
            val schemaReads = recording.statements.filter { "sqlite_schema" in it }
            assertEquals(1, schemaReads.size, "$schemaReads")
        }
    }

    /** [script]를 적용한 DB에서 [table]의 FK를 "이름(컬럼)->대상(대상 컬럼)" 꼴로 읽는다. */
    private fun foreignKeys(script: String, table: String): List<String> =
        DriverManager.getConnection("jdbc:sqlite::memory:").use { real ->
            real.createStatement().use { it.executeUpdate(script) }
            val document = Extractor(real, "sqlite", emptyList()).extract()
            assertTrue(document.limitations.none { "getImportedKeys" in it }, "${document.limitations}")
            document.schemas.single().objects.first { it.name == table }.constraints.filter { it.kind == "fk" }.map {
                "${it.name}${it.columns}->${it.referenced?.table}${it.referenced?.columns}"
            }
        }

    @Test
    fun compositeKeysToOneParentKeepTheirOwnColumns() {
        val parent = "CREATE TABLE p (z, a, PRIMARY KEY (a, z));"
        // id는 마지막 선언이 0이다. 생략한 대상은 ""로 남아 엔진이 대상 PK의 키 순서로 푼다.
        val expected = mapOf(
            "CREATE TABLE c (x, y, u, v, FOREIGN KEY (x, y) REFERENCES p(a, z), FOREIGN KEY (u, v) REFERENCES p(a, z));" to
                listOf("c_fk_0[u, v]->p[a, z]", "c_fk_1[x, y]->p[a, z]"),
            "CREATE TABLE c (x, y, u, v, FOREIGN KEY (x, y) REFERENCES p, FOREIGN KEY (u, v) REFERENCES p);" to
                listOf("c_fk_0[u, v]->p[, ]", "c_fk_1[x, y]->p[, ]"),
            "CREATE TABLE c (x, y, u, v, FOREIGN KEY (x, y) REFERENCES p, FOREIGN KEY (u, v) REFERENCES p(z, a));" to
                listOf("c_fk_0[u, v]->p[z, a]", "c_fk_1[x, y]->p[, ]"),
        )
        for ((child, keys) in expected) assertEquals(keys, foreignKeys(parent + child, "c"), child)
    }

    @Test
    fun declaredNamesStayWithTheKeyThatHasTheirColumns() {
        val script = cases.first().script
        assertEquals(
            listOf("first_fk[a]->parent[id]", "misaligned_fk_0[c]->parent[id]", "misaligned_fk_1[b]->q[a]"),
            foreignKeys(script, "misaligned"),
        )
        // 이름이 겹친 제약이 둘 다 `same`이면 문서에서 하나가 다른 하나를 덮는다.
        assertEquals(listOf("same[a]->parent[id]", "same_names_fk_0[b]->q[a]"), foreignKeys(script, "same_names"))
    }

    @Test
    fun keysTheDriverCannotDescribeAreRead() {
        val script = """CREATE TABLE "it's" (id INTEGER PRIMARY KEY); CREATE TABLE c (a REFERENCES "it's", b REFERENCES gone);"""
        assertEquals(listOf("c_fk_0[b]->gone[]", "c_fk_1[a]->it's[]"), foreignKeys(script, "c"))
    }

    @Test
    fun namesFollowTheParentAndDeclarationOrderWhenKeysShareColumns() {
        val parents = "CREATE TABLE p (a INTEGER PRIMARY KEY, b UNIQUE); CREATE TABLE q (a INTEGER PRIMARY KEY); "
        val declarations = listOf(
            "FOREIGN KEY(x) REFERENCES p(a), CONSTRAINT c_q_fk FOREIGN KEY(x) REFERENCES q(a)" to
                listOf("c_fk_1[x]->p[a]", "c_q_fk[x]->q[a]"),
            "CONSTRAINT c_p_fk FOREIGN KEY(x) REFERENCES p(a), FOREIGN KEY(x) REFERENCES q(a)" to
                listOf("c_fk_0[x]->q[a]", "c_p_fk[x]->p[a]"),
            // 대상 컬럼만 다르거나 생략한 참조도 다른 FK다.
            "FOREIGN KEY(x) REFERENCES p, CONSTRAINT by_b FOREIGN KEY(X) REFERENCES \"P\" (B)" to
                listOf("by_b[x]->P[B]", "c_fk_1[x]->p[]"),
            // 셋이 모두 같으면 선언 순서로 가른다.
            "FOREIGN KEY(x) REFERENCES p(a), CONSTRAINT twin FOREIGN KEY(x) REFERENCES p(a)" to
                listOf("c_fk_1[x]->p[a]", "twin[x]->p[a]"),
            // 주석 속 선언은 이름을 가져가지 않고, 토큰 사이의 주석은 이름을 끊지 않는다.
            "/* CONSTRAINT ghost FOREIGN KEY(x) REFERENCES p(a) */ FOREIGN KEY(x) REFERENCES p(a), -- it's\n" +
                "CONSTRAINT kept FOREIGN KEY(x) /* to */ REFERENCES q(a)" to
                listOf("c_fk_1[x]->p[a]", "kept[x]->q[a]"),
        )
        for ((keys, expected) in declarations) {
            assertEquals(expected, foreignKeys("${parents}CREATE TABLE c (x INTEGER, $keys);", "c"), keys)
        }
    }

    /** 문자열이나 인용 이름 속의 선언 문구는 진짜 선언의 FK를 차지하지 않는다. */
    @Test
    fun quotedTextIsNotADeclaration() {
        val parents = "CREATE TABLE p (a INTEGER PRIMARY KEY); "
        val decoys = listOf(
            "hint TEXT DEFAULT 'FOREIGN KEY(x) REFERENCES p(a)'",
            "hint TEXT DEFAULT 'it''s CONSTRAINT ghost FOREIGN KEY(x) REFERENCES p(a)'",
            "hint TEXT CHECK (hint <> 'FOREIGN KEY(x) REFERENCES p(a)')",
            "\"FOREIGN KEY(x) REFERENCES p(a)\" TEXT",
            "`CONSTRAINT ghost FOREIGN KEY(x) REFERENCES p(a)` TEXT",
            "[FOREIGN KEY(x) REFERENCES p(a)] TEXT",
        )
        for (decoy in decoys) {
            for (name in listOf("real_a", "real_b")) {
                val script = "${parents}CREATE TABLE c (x INTEGER, $decoy, CONSTRAINT $name FOREIGN KEY(x) REFERENCES p(a));"
                assertEquals(listOf("$name[x]->p[a]"), foreignKeys(script, "c"), decoy)
            }
        }
        // 진짜 CONSTRAINT 키워드 뒤의 인용 이름도 통째로 이름 하나다.
        for (ghost in listOf(
            "\"ghost FOREIGN KEY(x) REFERENCES p(a)\"", "\"g\"\"h FOREIGN KEY(x) REFERENCES p(a)\"",
            "`ghost FOREIGN KEY(x) REFERENCES p(a)`", "[ghost FOREIGN KEY(x) REFERENCES p(a)]",
            "'ghost FOREIGN KEY(x) REFERENCES p(a)'",
        )) {
            for (name in listOf("ghost_a", "ghost_b")) {
                val script = "${parents}CREATE TABLE c (x INTEGER, CONSTRAINT $ghost CHECK(x>0), CONSTRAINT $name FOREIGN KEY(x) REFERENCES p(a));"
                assertEquals(listOf("$name[x]->p[a]"), foreignKeys(script, "c"), ghost)
            }
        }
        // 컬럼과 대상은 공백·쉼표·괄호까지 그대로 읽는다. 드라이버가 읽지 않는 제약 이름은 이름 없는 FK로 둔다.
        val odd = """CREATE TABLE "p,(q" ("a,b" INTEGER PRIMARY KEY); CREATE TABLE c ("x)y" INTEGER,
            CONSTRAINT "my ""fk"" FOREIGN KEY" FOREIGN KEY("x)y") REFERENCES "p,(q"("a,b"),
            CONSTRAINT"real"/* c */FOREIGN/**/KEY("x)y")REFERENCES"p,(q"("a,b"));"""
        assertEquals(listOf("c_fk_1[x)y]->p,(q[a,b]", "real[x)y]->p,(q[a,b]"), foreignKeys(odd, "c"))
        // 선언 자체의 이름과 컬럼은 인용할 수 있다.
        val quoted = "CREATE TABLE c (\"x\" INTEGER DEFAULT '(', CONSTRAINT \"real\" FOREIGN KEY(\"x\") REFERENCES [p](`a`));"
        assertEquals(listOf("real[x]->p[a]"), foreignKeys(parents + quoted, "c"))
    }

    /** SQLite는 Unicode 공백을 이름의 글자로 읽는다. ASCII 공백만 토큰을 가른다. */
    @Test
    fun unicodeSpacesBelongToTheName() {
        for (space in listOf("\u2003", "\u00a0", "\u3000", "\u2028")) {
            for (name in listOf("real_a", "real_b")) {
                val script = "CREATE TABLE p$space (${space}a INTEGER PRIMARY KEY); " +
                    "CREATE TABLE c (${space}x INTEGER, y INTEGER, " +
                    "CONSTRAINT $name FOREIGN KEY(\t\r\n\u000c${space}x ) REFERENCES p$space( ${space}a\t));"
                assertEquals(listOf("$name[${space}x]->p$space[${space}a]"), foreignKeys(script, "c"))
            }
        }
    }

    @Test
    fun syntheticNamesNeverReuseADeclaredName() {
        fun script(parent: String) = """
            CREATE TABLE p (z INTEGER, a INTEGER, PRIMARY KEY (a, z));
            CREATE TABLE q (z INTEGER, a INTEGER, PRIMARY KEY (a, z));
            CREATE TABLE r (z INTEGER, a INTEGER, PRIMARY KEY (a, z));
            CREATE TABLE c (x INTEGER, y INTEGER, u INTEGER, v INTEGER,
              CONSTRAINT c_fk_0 FOREIGN KEY(x, y) REFERENCES q, FOREIGN KEY(u, v) REFERENCES $parent);
        """
        // 대상을 바꿔도 두 키의 이름은 서로 다르고 그대로다. 그래야 비교가 바뀐 키를 찾는다.
        for (parent in listOf("p", "r")) {
            assertEquals(listOf("c_fk_0[x, y]->q[, ]", "c_fk_1[u, v]->$parent[, ]"), foreignKeys(script(parent), "c"))
        }
        // 다른 이름 없는 키가 쓰는 번호와 PK 이름도 피한다.
        assertEquals(
            mapOf(0 to "t_fk_4", 1 to "t_fk_1", 2 to "t_fk_5"),
            syntheticForeignKeyNames("t", listOf(0, 1, 2), setOf("t_fk_0", "t_fk_2", "t_fk_3")),
        )
        assertEquals(mapOf(0 to "t_fk_0", 1 to "t_fk_1"), syntheticForeignKeyNames("t", listOf(0, 1), setOf("t_pk")))
    }

    @Test
    fun unnamedDriverRowsAreSplitOnlyWhenKeySeqProvesTheBoundary() {
        fun row(seq: Int, column: String) = ImportedKeyRow(null, seq, column, null, "p", "id")
        fun split(vararg rows: Pair<Int, String>): List<List<String>>? =
            splitUnnamedKeys(rows.map { (seq, column) -> row(seq, column) })?.map { key -> key.map { it.column } }

        assertEquals(listOf(listOf("x", "y")), split(1 to "x", 2 to "y"))
        assertEquals(listOf(listOf("x"), listOf("u")), split(1 to "x", 1 to "u"))
        assertEquals(listOf(listOf("x", "y"), listOf("u", "v")), split(1 to "x", 2 to "y", 1 to "u", 2 to "v"))
        // KEY_SEQ로 정렬된 행은 어느 컬럼끼리 짝인지 알려 주지 않는다.
        assertEquals(null, split(1 to "x", 1 to "u", 2 to "y", 2 to "v"))
    }

    @Test
    fun replicatedKeysMatchDriverMetadata() {
        val mismatches = (cases + fixtureCases()).flatMap(::compare)
        assertTrue(mismatches.isEmpty(), mismatches.joinToString("\n"))
    }

    @Test
    fun keysDoNotDependOnTheDefaultLocale() {
        val original = Locale.getDefault()
        val mismatches: List<String>
        val names: List<String>
        try {
            // 드라이버는 FK 이름을 붙일 때 테이블 이름을 기본 로캘로 소문자화해(ITEMS → ıtems) 이름을 잃는다.
            // 넓은 표 사례는 이름이 ASCII 소문자라 로캘과 무관해 뺀다.
            Locale.setDefault(Locale.forLanguageTag("tr-TR"))
            mismatches = cases.filter { it.label != "wide keys" }.flatMap(::compare)
            names = DriverManager.getConnection("jdbc:sqlite::memory:").use { real ->
                real.createStatement().use { it.executeUpdate(cases[1].script) }
                Extractor(real, "sqlite", emptyList()).extract().schemas.single().objects
                    .first { it.name == "ITEMS" }.constraints.map { it.name }
            }
        } finally {
            Locale.setDefault(original)
        }
        assertTrue(mismatches.isEmpty(), mismatches.joinToString("\n"))
        assertEquals(listOf("FK_ITEMS", "ITEMS_pk"), names)
    }
}
