package schemagraph.probe

import java.io.ByteArrayOutputStream
import java.io.PrintStream
import java.nio.file.Files
import java.nio.file.attribute.PosixFilePermissions
import java.sql.DriverManager
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/** 이름이 비슷하거나 같은 카탈로그 항목의 행이 서로 섞이지 않는지 본다. 네이티브 reader·Go 프로브와 같은 결과여야 한다. */
class CollectorIdentityTest {
    private fun sqlite(script: String): CatalogDocument =
        DriverManager.getConnection("jdbc:sqlite::memory:").use { connection ->
            connection.createStatement().use { it.executeUpdate(script) }
            Extractor(connection, "sqlite", emptyList()).extract()
        }

    private fun CatalogDocument.objectNamed(schema: String, name: String): ObjectDoc =
        schemas.single { it.name == schema }.objects.single { it.name == name }

    // getColumns의 테이블 인자는 LIKE 패턴이라 A_B가 A1B의 컬럼을, 스키마 S_1이 SX1의 컬럼을 함께 가져왔다.
    @Test
    fun columnsComeOnlyFromTheExactTable() {
        DriverManager.getConnection("jdbc:h2:mem:").use { h2 ->
            h2.createStatement().use { statement ->
                for (sql in listOf(
                    "CREATE SCHEMA S_1", "CREATE SCHEMA SX1",
                    "CREATE TABLE S_1.A_B (OWN INT)", "CREATE TABLE S_1.A1B (OTHER INT)", "CREATE TABLE SX1.A_B (FAR INT)",
                    "CREATE TABLE S_1.\"A%\" (PCT INT)", "CREATE TABLE S_1.\"A\\B\" (SLASH INT)",
                )) statement.execute(sql)
            }
            val document = Extractor(h2, "h2", emptyList()).extract()
            for ((table, column) in mapOf("A_B" to "OWN", "A1B" to "OTHER", "A%" to "PCT", "A\\B" to "SLASH")) {
                assertEquals(listOf(column), document.objectNamed("S_1", table).columns.map { it.name }, table)
            }
            assertEquals(listOf("FAR"), document.objectNamed("SX1", "A_B").columns.map { it.name })
        }
    }

    // 이스케이프 문자를 알려 주고도 해석하지 않는 드라이버에서도 컬럼을 잃지 않는다.
    @Test
    fun aDriverThatIgnoresItsEscapeStillReportsColumns() {
        DriverManager.getConnection("jdbc:h2:mem:").use { h2 ->
            h2.createStatement().use { it.execute("CREATE TABLE A_B (OWN INT)") }
            val scripted = ScriptedConnection(h2, metadataOverrides = mapOf("getSearchStringEscape" to { _, _ -> "#" }))
            val document = Extractor(scripted.connection, "h2", listOf("PUBLIC")).extract()
            assertEquals(listOf("OWN"), document.objectNamed("PUBLIC", "A_B").columns.map { it.name })
        }
    }

    // 드라이버는 대상 컬럼을 생략한 복합 FK의 모든 컬럼에 대상 PK의 첫 컬럼을 채운다. 비워 두면 엔진이 PK 순서로 푼다.
    @Test
    fun implicitCompositeForeignKeyDoesNotRepeatTheFirstKeyColumn() {
        val document = sqlite(
            """
            CREATE TABLE p(a TEXT, b INTEGER, PRIMARY KEY(a, b));
            CREATE TABLE one(id INTEGER PRIMARY KEY);
            CREATE TABLE c(x TEXT, y INTEGER, FOREIGN KEY(x, y) REFERENCES p);
            CREATE TABLE named(x TEXT, y INTEGER, FOREIGN KEY(x, y) REFERENCES p(b, a));
            CREATE TABLE twice(l INTEGER REFERENCES one, r INTEGER REFERENCES one);
            """.trimIndent(),
        )
        fun foreignKey(table: String) = document.objectNamed("main", table).constraints.single { it.kind == "fk" }
        assertEquals(listOf("x", "y"), foreignKey("c").columns)
        assertEquals(listOf("", ""), foreignKey("c").referenced?.columns)
        assertEquals(listOf("b", "a"), foreignKey("named").referenced?.columns)
        // 같은 테이블을 가리키는 단일 컬럼 FK 둘은 복합 FK 하나가 아니다.
        val twice = document.objectNamed("main", "twice").constraints.filter { it.kind == "fk" }
        assertEquals(listOf(listOf("r"), listOf("l")), twice.map { it.columns })
        assertEquals(listOf(listOf(""), listOf("")), twice.map { it.referenced?.columns })
    }

    // 드라이버는 PK 컬럼을 DDL에서 잘라 `id DESC`라는 이름을 준다. 위치와 이름은 table_xinfo의 것이다.
    @Test
    fun descendingPrimaryKeysKeepTheirColumnsAndPositions() {
        val document = sqlite(
            """
            CREATE TABLE t(id INTEGER, other TEXT, CONSTRAINT t_key PRIMARY KEY(id DESC));
            CREATE TABLE pair(a TEXT, b TEXT, PRIMARY KEY(b COLLATE NOCASE, a DESC));
            CREATE TABLE child(id INTEGER REFERENCES t);
            """.trimIndent(),
        )
        val table = document.objectNamed("main", "t")
        assertEquals(listOf("id" to 1, "other" to 0), table.columns.map { it.name to it.pkPosition })
        assertEquals(listOf(ConstraintDoc("t_key", "pk", listOf("id"))), table.constraints)
        val pair = document.objectNamed("main", "pair")
        assertEquals(listOf("a" to 2, "b" to 1), pair.columns.map { it.name to it.pkPosition })
        assertEquals(listOf("b", "a"), pair.constraints.single().columns)
        assertEquals(listOf(""), document.objectNamed("main", "child").constraints.single().referenced?.columns)
    }

    @Test
    fun sqliteSnapshotsNameTheMainDatabase() {
        assertEquals("main", sqlite("CREATE TABLE t(id INTEGER);").context?.database)
    }

    // 읽을 수 없는 파일은 빈 카탈로그가 아니라 실패다. 이전 출력도 그대로 둔다.
    @Test
    fun anUnreadableSqliteFileFailsTheProbe() {
        val directory = Files.createTempDirectory("schemagraph-unreadable-")
        try {
            val database = Files.writeString(directory.resolve("bad.db"), "not a database\n".repeat(200))
            for (format in listOf("json", "ndjson")) {
                val output = Files.writeString(directory.resolve("catalog.$format"), "previous")
                val stderr = ByteArrayOutputStream()
                val code = PrintStream(stderr, true, Charsets.UTF_8).use {
                    runProbe(arrayOf("--url", "jdbc:sqlite:$database", "--format", format, "-o", output.toString()), it)
                }
                assertEquals(2, code, format)
                assertTrue("not a database" in stderr.toString(Charsets.UTF_8), "$stderr")
                assertEquals("previous", Files.readString(output))
            }
        } finally {
            directory.toFile().deleteRecursively()
        }
    }

    // 이름이 같은 function과 procedure가 있고 OUT 인자가 있는 MySQL·MariaDB. MariaDB에는 EXTERNAL_LANGUAGE 값이 없다.
    @Test
    fun mysqlRoutinesKeepTheirOwnParameters() {
        for (dialect in listOf("mysql", "mariadb")) {
            DriverManager.getConnection("jdbc:h2:mem:").use { h2 ->
                val scripted = ScriptedConnection(
                    h2,
                    tables = mapOf(
                        "INFORMATION_SCHEMA.PARAMETERS" to listOf(
                            listOf("FUNCTION", "calc", "int"),
                            listOf("PROCEDURE", "calc", "varchar(20)"),
                            listOf("PROCEDURE", "calc", "int"),
                        ),
                        "INFORMATION_SCHEMA.ROUTINES" to listOf(
                            listOf("calc", "PROCEDURE", "SELECT 1"),
                            listOf("calc", "FUNCTION", "RETURN 1"),
                        ),
                    ),
                )
                val document = Extractor(scripted.connection, dialect, listOf("PUBLIC")).extract()
                val routines = document.schemas.single().routines
                assertEquals(
                    listOf("function int RETURN 1 sql", "procedure varchar(20),int SELECT 1 sql"),
                    routines.map { "${it.kind} ${it.signature} ${it.body} ${it.language}" }, dialect,
                )
                val queries = scripted.executed + scripted.prepared.map { it.sql }
                assertTrue(queries.none { "EXTERNAL_LANGUAGE" in it || "PARAMETER_MODE" in it }, "$dialect: $queries")
                assertTrue(queries.any { "performance_schema" in it }, "$dialect usage was not attempted")
            }
        }
    }

    // AUDIT.TRG가 APP.ORDERS에 걸려 있으면 AUDIT.ORDERS가 아니라 APP.ORDERS의 트리거다.
    @Test
    fun oracleTriggersBelongToTheTableOwner() {
        DriverManager.getConnection("jdbc:h2:mem:").use { h2 ->
            h2.createStatement().use { statement ->
                for (sql in listOf(
                    "CREATE SCHEMA APP", "CREATE SCHEMA AUDIT", "CREATE TABLE APP.ORDERS (ID INT)", "CREATE TABLE AUDIT.ORDERS (ID INT)",
                )) statement.execute(sql)
            }
            val rows = listOf(
                listOf("AUDIT", null, null, "ON_LOGON", "BEGIN NULL; END;"),
                listOf("AUDIT", "APP", "ORDERS", "TRG", "BEGIN INSERT INTO LOG VALUES (1); END;"),
                listOf("APP", "APP", "ORDERS", "OWN", "BEGIN NULL; END;"),
                listOf("APP", "APP", "STAGE_TEMP", "LOST", "BEGIN NULL; END;"),
            )
            fun collect(schema: String): CatalogDocument {
                // 서버의 WHERE처럼 이 스키마의 테이블에 걸렸거나 이 스키마가 소유한 테이블 없는 트리거만 준다.
                val visible = rows.filter { it[1] == schema || (it[0] == schema && it[2] == null) }
                val scripted = ScriptedConnection(h2, tables = mapOf("FROM ALL_TRIGGERS" to visible))
                return Extractor(scripted.connection, "oracle", listOf(schema)).extract()
            }
            val app = collect("APP")
            assertEquals(
                listOf(TriggerDoc("OWN", "BEGIN NULL; END;"), TriggerDoc("TRG", null)), app.objectNamed("APP", "ORDERS").triggers,
            )
            assertTrue(app.limitations.any { it.startsWith("APP: 1 triggers are owned by another schema") }, "${app.limitations}")
            assertTrue(app.limitations.any { it.startsWith("APP: 1 triggers target tables missing") }, "${app.limitations}")
            val audit = collect("AUDIT")
            assertEquals(emptyList(), audit.objectNamed("AUDIT", "ORDERS").triggers)
            assertTrue(audit.limitations.any { it.startsWith("AUDIT: 1 schema or database triggers") }, "${audit.limitations}")
        }
    }

    // 쓰는 동안의 임시 파일은 소유자만 읽는다. 최종 권한은 기존 파일이나 umask를 따른다.
    @Test
    fun stagingFilesArePrivateUntilTheyReplaceTheTarget() {
        val directory = Files.createTempDirectory("schemagraph-staging-")
        try {
            if ("posix" !in directory.fileSystem.supportedFileAttributeViews()) return
            val control = Files.write(directory.resolve("control"), ByteArray(0))
            val shared = Files.write(directory.resolve("shared.json"), ByteArray(0))
            Files.setPosixFilePermissions(shared, PosixFilePermissions.fromString("rw-rw-r--"))
            for ((path, want) in listOf(
                directory.resolve("new.json") to Files.getPosixFilePermissions(control),
                shared to PosixFilePermissions.fromString("rw-rw-r--"),
            )) {
                writeOutput(prepareOutput(path.toString())) { writer ->
                    writer.write("{}")
                    val staging = Files.list(directory).use { files -> files.filter { ".tmp-" in it.toString() }.toList() }
                    assertEquals(listOf("rw-------"), staging.map { PosixFilePermissions.toString(Files.getPosixFilePermissions(it)) })
                }
                assertEquals(want, Files.getPosixFilePermissions(path))
            }
            assertEquals(3, Files.list(directory).use { it.count() })
        } finally {
            directory.toFile().deleteRecursively()
        }
    }
}
