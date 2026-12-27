package schemagraph.probe

import com.fasterxml.jackson.databind.JsonNode
import java.sql.Connection
import java.sql.DatabaseMetaData
import java.sql.ResultSet

// 프로브는 "멍청한 추출기"다 — JDBC 메타데이터와 몸체 원문을 옮길 뿐 의미
// 해석은 엔진이 한다. DatabaseMetaData가 표준 API라 어느 드라이버든 기본
// 수확이 나오고, 몸체는 information_schema류 쿼리를 best-effort로 덧붙인다 —
// 실패는 숨기지 않고 limitation으로 신고한다.

/** 시스템 스키마 억제 목록 — 카탈로그가 아니라 운영용이라 의존성 판정의 잡음.
 *  "public"은 여기 두지 않는다 — H2의 기본 스키마가 PUBLIC이라 전부 걸러진다.
 *  Oracle의 PUBLIC 슈도스키마는 isSystem에서 방언 한정으로 억제한다. */
private val SYSTEM_SCHEMAS = setOf(
    "information_schema", "pg_catalog", "pg_toast", "pg_temp_1",
    "sys", "system", "mysql", "performance_schema", "innodb",
    "xdb", "olapsys", "ordsys", "mdsys", "ctxsys", "wmsys", "dbsnmp",
    "outln", "appqossys", "audsys", "gsmadmin_internal", "lbacsys",
    "remote_scheduler_agent", "dip", "oracle_ocm",
    // Database Vault — 23ai+ 기본 탑재라 F$ 계열 함수가 잡음으로 온다.
    "dvsys", "dvf",
)

private val DB2_SYSTEM_SCHEMAS = setOf(
    "sysibm", "syscat", "sysstat", "sysibmadm", "systools", "nullid", "sqlj",
)

private val INFORMIX_SYSTEM_SCHEMAS = setOf(
    "sysmaster", "sysutils", "sysadmin", "sysuser", "syscdr", "syscdcv1",
)

/** MySQL·MariaDB가 내보내는 시스템 스키마다. 네이티브 reader·Go 프로브와 같은 목록이다. */
private val MYSQL_SYSTEM_SCHEMAS = setOf("information_schema", "mysql", "performance_schema", "sys")

/** SQL Server가 사용자 객체와 함께 내보내는 시스템 스키마다. */
private val SQLSERVER_SYSTEM_SCHEMAS = setOf("information_schema", "sys")

/** Oracle 사전의 시스템 스키마다. 목록이 길어 공통 목록에서 MySQL·PG 이름을 뺀 것으로 둔다. */
private val ORACLE_SYSTEM_SCHEMAS =
    SYSTEM_SCHEMAS - setOf("information_schema", "pg_catalog", "pg_toast", "pg_temp_1", "mysql", "performance_schema", "innodb")

/**
 * 방언별 시스템 스키마 판정이다. 같은 이름이 다른 방언에서는 평범한 사용자 스키마일 수
 * 있어(PostgreSQL의 `system`·`sys`·`mysql` 스키마 등) 그 방언의 카탈로그가 실제로 내보내는
 * 시스템 스키마만 뺀다. 가시성 검사는 수집한 스키마에만 돌아 여기서 빠진 스키마는 한계로도
 * 남지 않으므로, 방언을 모를 때만 예전처럼 모든 방언의 목록을 합쳐 쓴다(보수적).
 * Oracle의 PUBLIC은 수만 시노님 슈도스키마라 방언 한정으로 억제한다(H2의 PUBLIC은
 * 사용자 기본 스키마라 억제하면 안 된다).
 */
internal fun isSystemSchema(dialect: String, schema: String): Boolean {
    val s = schema.lowercase()
    return when (dialect) {
        // 네이티브 reader·Go 프로브와 같은 규칙이다. 둘 다 대소문자를 구분해 비교한다 —
        // PostgreSQL이 예약하는 것은 소문자 pg_ 접두뿐이라 "PG_x"·"INFORMATION_SCHEMA"는
        // 만들 수 있는 사용자 스키마다.
        "postgres" -> schema == "information_schema" || schema.startsWith("pg_")
        // MySQL 시스템 스키마는 소문자로만 존재한다. lower_case_table_names=0 서버의 "MySQL"은
        // 사용자 DB다(Go 프로브도 정확히 비교한다).
        "mysql", "mariadb" -> schema in MYSQL_SYSTEM_SCHEMAS
        "sqlserver" -> s in SQLSERVER_SYSTEM_SCHEMAS
        "oracle" -> s in ORACLE_SYSTEM_SCHEMAS || s == "public"
        "h2" -> s == "information_schema"
        "sqlite" -> false
        "db2" -> s in SYSTEM_SCHEMAS || s in DB2_SYSTEM_SCHEMAS
        "informix" -> s in SYSTEM_SCHEMAS || s in INFORMIX_SYSTEM_SCHEMAS
        else -> s in SYSTEM_SCHEMAS
    }
}

/** getTables의 TABLE_TYPE을 문서 객체 종류로 바꾼다. 정점이 아닌 종류(SYSTEM TABLE,
 *  GLOBAL TEMPORARY 등)는 null이다. */
internal fun tableKindOf(tableType: String): String? {
    val type = tableType.uppercase()
    return when {
        // pgjdbc는 relkind p·f를 PARTITIONED TABLE·FOREIGN TABLE로 준다. 네이티브·Go 수집기는
        // 둘 다 테이블로 수집하므로(information_schema의 BASE TABLE·FOREIGN) 같은 정점을 만든다.
        type == "TABLE" || type == "BASE TABLE" || type == "PARTITIONED TABLE" || type == "FOREIGN TABLE" -> "table"
        type.contains("MATERIALIZED") && type.contains("VIEW") -> "materialized-view"
        type.contains("VIEW") -> "view"
        type == "SYNONYM" -> "synonym"
        else -> null
    }
}

/** Oracle 조회의 왕복당 행 수. ALL_SOURCE는 소스 한 줄이 한 행이라 ojdbc 기본값(10행)이면
 *  대형 PL/SQL 스키마의 수집 시간을 왕복 지연이 정한다. 행 최대 약 4KB라 1000행도 버퍼가
 *  작다. LONG 열(ALL_VIEWS.TEXT 등) 조회는 ojdbc가 여전히 행 단위로 받는다 —
 *  useFetchSizeWithLongColumn은 LONG 값 크기만큼 버퍼를 잡아 메모리 판단이 따로 필요하다.
 *  Go 프로브의 oraclePrefetchRows와 같은 값이다. */
internal const val ORACLE_FETCH_ROWS = 1000

private fun ResultSet.strOrNull(col: String): String? =
    try { getString(col) } catch (_: Exception) { null }

/** getColumns 한 행. 객체마다 읽는 경로와 스키마 단위 경로(PostgresSchemaMetadata)가 같은 규칙을 쓴다. */
internal fun readColumnDoc(rs: ResultSet) = ColumnDoc(
    name = rs.getString("COLUMN_NAME"),
    dataType = rs.strOrNull("TYPE_NAME") ?: "unknown",
    // NULLABLE: 0=no, 1=yes, 2=알 수 없음 → 모름은 널 가능 쪽으로
    nullable = rs.getInt("NULLABLE") != DatabaseMetaData.columnNoNulls,
    default = rs.strOrNull("COLUMN_DEF"),
    ordinal = rs.getInt("ORDINAL_POSITION"),
    pkPosition = 0,
)

/** getPrimaryKeys 결과 한 행에서 읽는 값. */
internal class PrimaryKeyRow(val keySeq: Int, val column: String, val name: String?)

/** getPrimaryKeys 한 행. PK_NAME을 읽지 못하는 드라이버면 이름은 null이다. */
internal fun readPrimaryKeyRow(rs: ResultSet) =
    PrimaryKeyRow(rs.getInt("KEY_SEQ"), rs.getString("COLUMN_NAME"), rs.strOrNull("PK_NAME"))

/** 테이블 하나의 PK 행을 (KEY_SEQ, COLUMN_NAME) 쌍과 첫 non-null PK_NAME으로 묶는다. */
internal fun List<PrimaryKeyRow>.toPrimaryKeyRows() =
    PrimaryKeyRows(map { it.keySeq to it.column }, firstNotNullOfOrNull { it.name })

/** getImportedKeys 결과 한 행. 열을 읽는 순서는 이전과 같다. */
internal fun readImportedKeyRow(rs: ResultSet): ImportedKeyRow {
    val fkName = rs.strOrNull("FK_NAME")?.takeIf { it.isNotBlank() }
    val pkTable = rs.getString("PKTABLE_NAME")
    return ImportedKeyRow(
        name = fkName,
        keySeq = rs.getInt("KEY_SEQ"),
        column = rs.getString("FKCOLUMN_NAME"),
        referencedSchema = rs.strOrNull("PKTABLE_SCHEM") ?: rs.strOrNull("PKTABLE_CAT"),
        referencedTable = pkTable,
        referencedColumn = rs.getString("PKCOLUMN_NAME"),
    )
}

/**
 * 같은 테이블을 가리키는 이름 없는 FK 행을 KEY_SEQ로 FK마다 나눈다. 나눌 근거가 없으면 null이다.
 *
 * KEY_SEQ가 처음 값으로 되돌아가면 드라이버가 FK 단위로 행을 준 것이라 그 자리에서 끊는다. JDBC 규약대로
 * KEY_SEQ로 정렬해 주면(1, 1, 2, 2) 어느 2가 어느 1의 짝인지 알 수 없다. 짐작해 잇지 않는다.
 */
internal fun splitUnnamedKeys(rows: List<ImportedKeyRow>): List<List<ImportedKeyRow>>? {
    val first = rows.minOf { it.keySeq }
    if (rows.count { it.keySeq == first } == 1) return listOf(rows)
    val listedByKey = rows.zipWithNext().any { (left, right) -> right.keySeq < left.keySeq }
    if (!listedByKey && rows.any { it.keySeq != first }) return null
    return buildList<MutableList<ImportedKeyRow>> {
        for (row in rows) if (isEmpty() || row.keySeq == first) add(mutableListOf(row)) else last() += row
    }
}

/** MySQL·MariaDB의 테이블 이름 대소문자 규칙 원값 조회다. */
internal const val LOWER_CASE_TABLE_NAMES_SQL = "SELECT CAST(@@lower_case_table_names AS SIGNED)"

/** SQL Server 현재 데이터베이스의 기본 collation 이름 조회다. */
internal const val DATABASE_COLLATION_SQL =
    "SELECT CONVERT(nvarchar(128), DATABASEPROPERTYEX(DB_NAME(), 'Collation'))"

/** 프로브 추출기 — Connection 하나를 받아 CatalogDocument를 만든다. */
class Extractor(
    private val conn: Connection,
    private val dialect: String,
    private val schemaFilter: List<String>,
    private val catalogDependencies: Boolean = false,
    private val sourceId: String = "",
) {
    private val limitations = mutableListOf<String>()
    private val meta: DatabaseMetaData = conn.metaData
    private var sessionComplete = true

    /** 원문 렌더링에 수집 세션의 기본 스키마가 섞이지 않게 한다. */
    private fun prepareSession() {
        // 읽을 수 없는 파일(손상, SQLite가 아님, 잠김)에서는 메타데이터 조회가 모두 실패한다. 그 실패를 limitation으로만
        // 남기면 빈 문서가 종료 코드 0으로 나오므로, 객체 목록을 읽지 못하면 예외를 그대로 올려 수집을 끝낸다.
        if (dialect == "sqlite") {
            conn.createStatement().use { it.executeQuery("SELECT name FROM sqlite_master LIMIT 1").use { rs -> rs.next() } }
        }
        runCatching { conn.isReadOnly = true }.onFailure {
            limitations += "read-only session hint was unavailable; only catalog queries were issued"
        }
        if (dialect == "postgres") {
            checkPostgresReadOnly()
            runCatching { conn.createStatement().use { it.execute("SET search_path = pg_catalog") } }
                .onFailure {
                    sessionComplete = false
                    limitations += "PostgreSQL definition namespace could not be pinned; object resolution may be incomplete"
                }
        }
    }

    /** pgjdbc는 readOnlyMode=always일 때만 autocommit 세션을 읽기 전용으로 만든다. CLI는 그
     *  속성으로 연결하지만, 연결을 직접 넘긴 호출자나 URL로 모드를 바꾼 경우를 관측해 신고한다. */
    private fun checkPostgresReadOnly() {
        runCatching {
            conn.createStatement().use { st ->
                st.executeQuery("SHOW transaction_read_only").use { rs -> if (rs.next()) rs.getString(1) else null }
            }
        }.onSuccess { state ->
            if (state != "on") {
                limitations += "PostgreSQL session is not read-only (transaction_read_only=${state ?: "unknown"}); " +
                    "connect with readOnlyMode=always; only catalog queries were issued"
            }
        }.onFailure {
            limitations += "PostgreSQL read-only session state could not be verified " +
                "(${it.javaClass.simpleName}); only catalog queries were issued"
        }
    }

    private fun collectionContext(complete: Boolean) = CollectionContext(
        sourceId = sourceId,
        // sqlite-jdbc는 catalog를 주지 않는다. 읽는 DB는 연결한 파일의 main 하나다(Go 프로브와 같다).
        database = if (dialect == "sqlite") "main" else runCatching { conn.catalog }.getOrNull(),
        schemaFilter = schemaFilter.distinct().sorted().takeIf { it.isNotEmpty() },
        catalogComplete = complete && sessionComplete,
        lowerCaseTableNames = lowerCaseTableNames,
        collation = collation,
    )

    /** 서버의 테이블 이름 대소문자 규칙 원값이다. 문맥을 여러 번 만들어도 한 번만 읽는다. */
    private val lowerCaseTableNames: Int? by lazy {
        if (dialect != "mysql" && dialect != "mariadb") null
        else scalarText(LOWER_CASE_TABLE_NAMES_SQL)?.trim()?.toIntOrNull()?.takeIf { it in 0..2 }
    }

    /** SQL Server 데이터베이스 기본 collation 원문이다. */
    private val collation: String? by lazy {
        if (dialect != "sqlserver") null else scalarText(DATABASE_COLLATION_SQL)?.takeIf { it.isNotBlank() }
    }

    /**
     * 한 칸짜리 조회 결과를 문자열로 읽는다. 이름 규칙은 보조 근거라, 읽지 못하면 null로
     * 두어 엔진이 이름을 정확히 비교하게 한다(규칙을 모르는 상태와 같다). 그래서 실패를
     * 한계로 올리지 않는다.
     */
    private fun scalarText(sql: String): String? = runCatching {
        conn.createStatement().use { st -> st.executeQuery(sql).use { rs -> if (rs.next()) rs.getString(1) else null } }
    }.getOrNull()

    private fun isSystem(schema: String): Boolean = isSystemSchema(dialect, schema)

    /**
     * 트리거를 대상 객체에 귀속하는 이름 키다. SQLite의 sqlite_master.tbl_name은 DDL 철자를
     * 보존하지만 식별자는 ASCII 대소문자만 무시하고 비교하므로 접는다(`ON ORDERS` → orders).
     * 한 스키마에 대소문자만 다른 두 테이블은 SQLite에 있을 수 없다. 다른 방언은 카탈로그 이름 그대로다.
     */
    private fun triggerTargetKey(name: String): String =
        if (dialect == "sqlite") name.map { if (it in 'A'..'Z') it + ('a' - 'A') else it }.joinToString("") else name

    fun extract(): CatalogDocument {
        // 읽기 전용 힌트 — sqlite-jdbc처럼 연결 후 변경을 거부하는 드라이버는
        // 건너뛴다(CLI는 연결 속성으로 읽기 전용을 건다, connectionProperties).
        prepareSession()
        val usage = collectUsage()
        val metadataStart = limitations.size
        val schemas = mutableListOf<SchemaDoc>()
        val dependencies = mutableListOf<CatalogDependency>()
        for (schema in candidateSchemas()) {
            extractSchema(schema, usage)?.let { schemas += it }
            if (catalogDependencies) dependencies += collectCatalogDependencies(conn, dialect, schema, limitations)
        }
        if (schemas.none { it.objects.isNotEmpty() }) {
            limitations += "JDBC metadata returned no tables or views; check the driver's metadata coverage"
        }
        return CatalogDocument(
            version = DOCUMENT_VERSION,
            dialect = dialect,
            reader = "probe-jdbc",
            schemas = schemas,
            limitations = limitations.distinct().sorted(),
            context = collectionContext(limitations.size == metadataStart),
            dependencies = distinctSortedDependencies(dependencies),
        )
    }

    /**
     * NDJSON 스트리밍 — 문서 전체를 메모리에 들지 않고 스키마 단위로
     * 수확→방출한다. 레코드 레이아웃은 engine/source/src/ndjson.rs와 약속이다:
     * document 헤더 → 스키마마다 schema 행 + object·routine 행 → 끝에
     * limitations 행. 헤더의 limitations는 비워 두고 트레일러가 진짜 목록을
     * 싣는다 — 스트리밍은 마지막까지 무슨 한계가 나올지 모르기 때문이다.
     */
    fun extractStreaming(documentVersion: Int = 1, emit: (String) -> Unit) {
        prepareSession()
        fun rec(type: String, vararg fields: Pair<String, Any?>) {
            val node = lineMapper.createObjectNode()
            node.put("type", type)
            for ((k, v) in fields) node.set<JsonNode>(k, lineMapper.valueToTree(v))
            emit(lineMapper.writeValueAsString(node))
        }
        val header = streamingHeader(documentVersion, dialect, catalogDependencies)
        header.set<JsonNode>("context", lineMapper.valueToTree(collectionContext(false)))
        emit(lineMapper.writeValueAsString(header))
        val usage = collectUsage()
        val metadataStart = limitations.size
        var sawObjects = false
        for (schema in candidateSchemas()) {
            val sd = extractSchema(schema, usage)
            if (sd != null) {
                sawObjects = sawObjects || sd.objects.isNotEmpty()
                rec("schema", "name" to sd.name)
                for (obj in sd.objects) rec("object", "schema" to sd.name, "data" to obj)
                for (rt in sd.routines) rec("routine", "schema" to sd.name, "data" to rt)
            }
            if (catalogDependencies) {
                for (dependency in distinctSortedDependencies(collectCatalogDependencies(conn, dialect, schema, limitations))) rec("dependency", "data" to dependency)
            }
        }
        if (!sawObjects) {
            limitations += "JDBC metadata returned no tables or views; check the driver's metadata coverage"
        }
        rec("limitations", "data" to limitations.distinct().sorted(), "context" to collectionContext(limitations.size == metadataStart))
    }

    /** 스키마 하나분의 수확 — 스트리밍 방출의 버퍼 단위. 내용이 없는
     *  스키마는 null이다(빈 스키마 정점을 만들지 않는다 — 옛 schemaNames가
     *  객체·routine의 합집합이던 계약과 같다). */
    private fun extractSchema(schema: String, usage: UsageHarvest): SchemaDoc? {
        val bodies = collectBodies(schema)
        val raws = rawObjectsOf(schema)
        val batch = postgresSchemaMetadata(raws)
        val objects = raws.map { raw ->
            // 시퀀스에는 테이블 컬럼·키가 없다. 드라이버에 테이블 메타데이터로
            // 질의하면 불필요한 카탈로그 작업이나 방언별 오류를 일으킨다.
            val columns = if (raw.kind == "sequence") emptyList() else columnsOf(raw, batch)
            val (constraints, pkPos) = if (raw.kind == "sequence")
                emptyList<ConstraintDoc>() to emptyMap<String, Int>() else constraintsOf(raw, columns, batch)
            ObjectDoc(
                name = raw.name,
                kind = raw.kind,
                columns = columns.map { it.copy(pkPosition = pkPos[it.name] ?: 0) }
                    .sortedBy { it.ordinal },
                constraints = constraints,
                // 인덱스는 테이블·물화뷰에만 있는 게 보통이라 거기만 수확한다(정확한
                // 통계를 요구하던 때 view에 getIndexInfo를 부르면 Oracle이 ORA-20000(DBMS_STATS)을 던졌다).
                indexes = if (raw.kind == "table" || raw.kind == "materialized-view")
                    indexesOf(raw, batch).map { idx ->
                        idx.copy(usage = usage.indexes[Triple(schema, raw.name, idx.name)])
                    }
                else emptyList(),
                triggers = bodies.triggers[schema to triggerTargetKey(raw.name)].orEmpty().sortedBy { it.name },
                body = bodies.views[schema to raw.name],
                usage = usage.tables[schema to raw.name],
            )
        }.sortedBy { it.name }
        if (dialect == "oracle") {
            // 전역 임시 테이블처럼 객체 목록에 없는 대상의 트리거다.
            val names = objects.map { it.name }.toSet()
            val orphans = bodies.triggers.filterKeys { it.first == schema && it.second !in names }.values.sumOf { it.size }
            if (orphans > 0) limitations += "$schema: $orphans triggers target tables missing from the scanned catalog and were not collected"
        }
        if (dialect == "postgres") checkPostgresVisibility(conn, schema, objects, limitations)
        val routines = routinesOf(schema, bodies, usage)
        if (objects.isEmpty() && routines.isEmpty()) return null
        return SchemaDoc(name = schema, objects = objects, routines = routines)
    }

    /** 방출할 스키마 후보 — getSchemas가 비는 드라이버(MySQL 계열: 스키마가
     *  카탈로그)는 카탈로그 목록과 전역 테이블 스캔의 합집합으로 채운다. */
    private var schemaViaCatalog = false

    private fun candidateSchemas(): List<String> {
        val discovered = discoveredSchemas()
        // getSchemas가 일부를 빠뜨리는 드라이버가 있어 테이블 행이 보고한
        // 스키마도 후보에 합산한다 — 옛 전역 수집과 같은 커버리지 보장.
        val fromTables = readTables(null, null).map { it.schema }
        if (discovered.isEmpty()) {
            // 스키마가 카탈로그인 계열(MySQL)은 카탈로그 목록도 후보다.
            schemaViaCatalog = true
            val catalogs = runCatching {
                meta.catalogs.use { rs -> buildList { while (rs.next()) add(rs.getString(1)) } }
            }.getOrElse { emptyList() }
            return (catalogs + fromTables)
                .filter { !isSystem(it) && (schemaFilter.isEmpty() || it in schemaFilter) }
                .distinct().sorted().also(::checkRequestedSchemas)
        }
        return (discovered + fromTables)
            .filter { !isSystem(it) && (schemaFilter.isEmpty() || it in schemaFilter) }
            .distinct().sorted().also(::checkRequestedSchemas)
    }

    /** 요청한 스키마가 보이지 않아도 완전한 빈 스냅샷으로 선언하지 않는다. */
    private fun checkRequestedSchemas(collected: List<String>) {
        for (schema in schemaFilter.distinct().sorted().filter { it !in collected }) {
            sessionComplete = false
            limitations += "requested schema '$schema' was not collected; verify existence and metadata permissions"
        }
    }

    /** 스키마 한정 객체 목록 — 카탈로그가 스키마인 드라이버는 catalog
     *  인자로, 나머지는 schemaPattern으로 긁는다. */
    private fun rawObjectsOf(schema: String): List<RawObject> = when (dialect) {
        "db2" -> db2Objects(conn, schema, limitations).map {
            RawObject(schema, null, schema, it.name, it.kind)
        }
        "informix" -> informixObjects(conn, schema, limitations).map {
            RawObject(schema, null, schema, it.name, it.kind)
        }
        else -> (if (schemaViaCatalog) readTables(schema, null) else readTables(null, schema))
            .filter { it.schema == schema }
    }

    // ---- 객체 수집: TABLE/VIEW 계열만 정점으로, 시스템 테이블은 버린다 ----

    private data class RawObject(
        val schema: String, val catalog: String?, val schemaName: String?,
        val name: String, val kind: String,
    )

    private fun readTables(catalog: String?, schema: String?): List<RawObject> = runCatching {
        meta.getTables(catalog, schema, null, null).use { rs ->
            buildList {
                while (rs.next()) {
                    val kind = tableKindOf(rs.strOrNull("TABLE_TYPE").orEmpty()) ?: continue
                    val schemaName = rs.strOrNull("TABLE_SCHEM")
                    val catalogName = rs.strOrNull("TABLE_CAT")
                    // sqlite-jdbc는 둘 다 null로 온다 — SQLite의 유일 스키마는 main이다.
                    val schema = schemaName ?: catalogName
                        ?: if (dialect == "sqlite") "main" else continue
                    if (isSystem(schema)) continue
                    if (schemaFilter.isNotEmpty() && schema !in schemaFilter) continue
                    add(RawObject(schema, catalogName, schemaName, rs.getString("TABLE_NAME"), kind))
                }
            }
        }
    }.getOrElse {
        limitations += "getTables failed: ${it.message}"
        emptyList()
    }

    /** pgjdbc로 읽는 PostgreSQL이면 스키마의 컬럼·키·인덱스를 묶음마다 한 번씩 읽는 원본(PostgresSchemaMetadata.kt)이다.
     *  다른 드라이버·방언은 table=null 지원이 제각각이라 객체마다 묻는다. 객체들은 같은 getTables 결과라
     *  catalog·schema 인자가 같으므로 첫 객체의 값을 쓴다. 객체가 없으면 묻지 않는다. */
    private fun postgresSchemaMetadata(objects: List<RawObject>): PostgresSchemaMetadata? {
        val first = objects.firstOrNull() ?: return null
        if (dialect != "postgres" || meta.driverName != PGJDBC_DRIVER_NAME) return null
        return PostgresSchemaMetadata(conn, meta, first.catalog, first.schemaName ?: first.schema)
    }

    private fun columnsOf(obj: RawObject, batch: PostgresSchemaMetadata?): List<ColumnDoc> = runCatching {
        if (dialect == "sqlite") return@runCatching sqliteCatalogColumns(conn, obj.schema, obj.name)
        if (batch != null) return@runCatching batch.columnsOf(obj.name)
        val schema = obj.schemaName?.let(::literalPattern)
        val table = literalPattern(obj.name)
        val rows = jdbcColumns(obj, schema, table)
        // 이스케이프 문자를 알려 주고도 해석하지 않는 드라이버에서는 이름이 맞는 행이 없다. 원래 이름으로 한 번 더 묻는다.
        if (rows.isEmpty() && (schema != obj.schemaName || table != obj.name)) jdbcColumns(obj, obj.schemaName, obj.name) else rows
    }.getOrElse {
        limitations += "${obj.schema}.${obj.name}: getColumns failed: ${it.message}"
        emptyList()
    }

    /** getColumns의 스키마·테이블 인자는 LIKE 패턴이라 `A_B`가 `A1B`의 컬럼까지 가져온다. 이름이 정확히 같은 행만 쓴다. */
    private fun jdbcColumns(obj: RawObject, schema: String?, table: String): List<ColumnDoc> =
        meta.getColumns(obj.catalog, schema, table, null).use { rs ->
            buildList {
                while (rs.next()) {
                    val rowSchema = rs.strOrNull("TABLE_SCHEM")
                    val sameSchema = rowSchema == null || obj.schemaName == null || rowSchema == obj.schemaName
                    if (sameSchema && rs.getString("TABLE_NAME") == obj.name) add(readColumnDoc(rs))
                }
            }
        }

    /** 드라이버가 패턴 인자에 쓰는 이스케이프 문자. 지원하지 않으면 빈 문자열이다. */
    private val searchEscape: String by lazy { runCatching { meta.searchStringEscape }.getOrNull().orEmpty() }

    /** 이름의 `_`·`%`와 이스케이프 문자를 글자 그대로 찾는 패턴으로 바꾼다. */
    private fun literalPattern(name: String): String =
        if (searchEscape.isEmpty()) name
        else name.replace(searchEscape, searchEscape + searchEscape).replace("_", searchEscape + "_").replace("%", "$searchEscape%")

    /** SQLite PK·FK를 드라이버 메타데이터 없이 읽는 경로(SQLiteConstraints.kt).
     *  sqlite-jdbc는 호출마다 sqlite_schema 전체를 훑어, 테이블마다 부르면 수집이 O(N²)이다. */
    private val sqliteKeys: SQLiteKeyReader? by lazy {
        if (dialect == "sqlite") SQLiteKeyReader(conn) else null
    }

    private val replicatesSqliteKeys: Boolean by lazy { replicatesSqliteDriver(meta) }

    /** PK 규칙은 옮긴 드라이버 버전이고 catalog·schema 인자가 없을 때만 드라이버와 같다. */
    private fun sqlitePrimaryKeysFor(obj: RawObject): SQLiteKeyReader? =
        sqliteKeys?.takeIf { replicatesSqliteKeys && obj.catalog == null && obj.schemaName == null }

    private fun constraintsOf(obj: RawObject, columns: List<ColumnDoc>, batch: PostgresSchemaMetadata?): Pair<List<ConstraintDoc>, Map<String, Int>> {
        val out = mutableListOf<ConstraintDoc>()
        val pkPos = mutableMapOf<String, Int>()
        runCatching {
            val rows = sqlitePrimaryKeysFor(obj)?.primaryKeyRows(obj.name)
                ?: batch?.primaryKeysOf(obj.name)
                ?: meta.getPrimaryKeys(obj.catalog, obj.schemaName, obj.name).use { rs -> readPrimaryKeyRows(rs) }
            addPrimaryKey(obj, if (dialect == "sqlite") catalogKeyOrder(rows, columns) else rows, out, pkPos)
        }.onFailure { limitations += "${obj.schema}.${obj.name}: getPrimaryKeys failed: ${it.message}" }

        runCatching {
            val sqlite = sqliteKeys
            if (sqlite != null) {
                addSqliteForeignKeys(obj, sqlite.foreignKeys(obj.schema, obj.name), out)
            } else {
                val rows = batch?.importedKeysOf(obj.name)
                    ?: meta.getImportedKeys(obj.catalog, obj.schemaName, obj.name).use { rs -> readImportedKeyRows(rs) }
                addForeignKeys(obj, rows, out)
            }
        }.onFailure { limitations += "${obj.schema}.${obj.name}: getImportedKeys failed: ${it.message}" }

        return out.sortedBy { it.name } to pkPos
    }

    /**
     * sqlite-jdbc는 PK 컬럼을 DDL 정규식으로 잘라 `PRIMARY KEY(id DESC)`의 컬럼을 `id DESC`로 준다. 그 이름은 어느 컬럼과도
     * 맞지 않아 PK 위치가 사라진다. 컬럼과 순서는 table_xinfo의 pk 값을 쓰고, 카탈로그에 없는 제약 이름만 드라이버에서 받는다.
     */
    private fun catalogKeyOrder(rows: PrimaryKeyRows, columns: List<ColumnDoc>): PrimaryKeyRows {
        val keyed = columns.filter { it.pkPosition > 0 }.map { it.pkPosition to it.name }
        return if (keyed.isEmpty()) rows else PrimaryKeyRows(keyed, rows.name)
    }

    /** getPrimaryKeys 결과를 읽는다. PK_NAME은 첫 non-null 값만 쓴다. */
    private fun readPrimaryKeyRows(rs: ResultSet): PrimaryKeyRows =
        buildList { while (rs.next()) add(readPrimaryKeyRow(rs)) }.toPrimaryKeyRows()

    /** KEY_SEQ 순서로 PK 하나를 만들고 컬럼별 PK 위치를 [pkPos]에 적는다. 이름이 없으면 `{table}_pk`다. */
    private fun addPrimaryKey(
        obj: RawObject, rows: PrimaryKeyRows, out: MutableList<ConstraintDoc>, pkPos: MutableMap<String, Int>,
    ) {
        if (rows.columns.isEmpty()) return
        val ordered = rows.columns.sortedBy { it.first }.map { it.second }
        ordered.forEachIndexed { i, c -> pkPos[c] = i + 1 }
        out += ConstraintDoc(rows.name ?: "${obj.name}_pk", "pk", ordered)
    }

    /** getImportedKeys 결과를 읽는다. */
    private fun readImportedKeyRows(rs: ResultSet): List<ImportedKeyRow> =
        buildList { while (rs.next()) add(readImportedKeyRow(rs)) }

    /** SQLite FK. 이름이 없으면 네이티브 reader·Go 프로브와 같은 `{table}_fk_{id}`다([syntheticForeignKeyNames]). */
    private fun addSqliteForeignKeys(obj: RawObject, keys: List<SQLiteForeignKey>, out: MutableList<ConstraintDoc>) {
        val declared = (out.map { it.name } + keys.mapNotNull { it.name }).toSet()
        val synthetic = syntheticForeignKeyNames(obj.name, keys.filter { it.name == null }.map { it.id }, declared)
        for (key in keys) {
            out += ConstraintDoc(
                name = key.name ?: synthetic.getValue(key.id),
                kind = "fk",
                columns = key.columns,
                referenced = ReferencedDoc(schema = null, table = key.table, columns = key.referenced),
            )
        }
    }

    /** FK 행을 이름(없으면 대상 테이블과 KEY_SEQ)으로 묶어 제약을 만든다. 이름 없는 묶음은 행 순서대로 `{table}_fk_{n}`이다. */
    private fun addForeignKeys(obj: RawObject, rows: List<ImportedKeyRow>, out: MutableList<ConstraintDoc>) {
        val groups = linkedMapOf<Pair<String?, String>, MutableList<ImportedKeyRow>>()
        for (row in rows) {
            val identity = if (row.name != null) row.name to "" else null to "${row.referencedSchema}@${row.referencedTable}"
            groups.getOrPut(identity) { mutableListOf() } += row
        }
        val collected = mutableListOf<List<ImportedKeyRow>>()
        for ((identity, group) in groups) {
            val keys = if (identity.first != null) listOf(group) else splitUnnamedKeys(group)
            if (keys == null) {
                limitations += "${obj.schema}.${obj.name}: foreign keys to ${group.first().referencedTable} were not collected; " +
                    "the driver gives no constraint name and interleaves ${group.size} rows of several keys"
                continue
            }
            keys.mapTo(collected) { key -> key.sortedBy { it.keySeq } }
        }
        val declared = (out.map { it.name } + collected.mapNotNull { it.first().name }).toSet()
        val synthetic = syntheticForeignKeyNames(
            obj.name, collected.filter { it.first().name == null }.indices.toList(), declared)
        var unnamed = 0
        for (key in collected) {
            out += ConstraintDoc(
                name = key.first().name ?: synthetic.getValue(unnamed++),
                kind = "fk",
                columns = key.map { it.column },
                referenced = ReferencedDoc(
                    schema = key.first().referencedSchema,
                    table = key.first().referencedTable,
                    columns = key.map { it.referencedColumn },
                ),
            )
        }
    }

    private fun indexesOf(obj: RawObject, batch: PostgresSchemaMetadata?): List<IndexDoc> {
        if (dialect == "postgres" || dialect == "sqlite") {
            try {
                return batch?.indexesOf(obj.name) ?: catalogIndexes(conn, dialect, obj.schema, obj.name).orEmpty()
            } catch (error: Exception) {
                limitations += "${obj.schema}.${obj.name}: index definition catalog unavailable; falling back to JDBC metadata with unknown definition completeness"
            }
        }
        return runCatching {
        // approximate=true — ojdbc는 false일 때 정확한 통계를 주려고 테이블마다
        // ANALYZE TABLE … COMPUTE STATISTICS(19.3)나 DBMS_STATS.GATHER_TABLE_STATS(23.x)를
        // 먼저 실행한다. 데이터 크기만큼 스캔하고 운영 통계를 바꾸며 권한이 없으면 인덱스가
        // 통째로 빠진다. 프로브는 tableIndexStatistic 행과 CARDINALITY·PAGES를 버리므로 결과는 같다.
        meta.getIndexInfo(obj.catalog, obj.schemaName, obj.name, false, true).use { rs ->
            val groups = linkedMapOf<String, Pair<Boolean, MutableList<Pair<Int, String>>>>()
            while (rs.next()) {
                if (rs.getShort("TYPE") == DatabaseMetaData.tableIndexStatistic.toShort()) continue
                val name = rs.strOrNull("INDEX_NAME") ?: continue
                val col = rs.strOrNull("COLUMN_NAME") ?: continue
                val g = groups.getOrPut(name) { (!rs.getBoolean("NON_UNIQUE")) to mutableListOf() }
                g.second += rs.getInt("ORDINAL_POSITION") to col
            }
            groups.map { (name, g) ->
                IndexDoc(name, g.first, g.second.sortedBy { it.first }.map { it.second })
            }.sortedBy { it.name }
        }
    }.getOrElse {
        limitations += "${obj.schema}.${obj.name}: getIndexInfo failed: ${it.message}"
        emptyList()
    }
    }

    private fun discoveredSchemas(): List<String> = runCatching {
        meta.schemas.use { rs ->
            buildList {
                while (rs.next()) add(rs.getString("TABLE_SCHEM"))
            }.filter { !isSystem(it) }
        }
    }.getOrElse { emptyList() }

    // ---- 몸체 수집: 표준 information_schema, 방언별 대체 테이블 ----

    private data class BodyHarvest(
        val views: Map<Pair<String, String>, String>,
        val triggers: Map<Pair<String, String>, List<TriggerDoc>>,
        /** (스키마, specific_name, doc) — 오버로드 구분엔 ROUTINE_NAME이 아니라
         *  SPECIFIC_NAME이 필요하다. */
        val routines: List<Triple<String, String, RoutineDoc>>,
        /** (스키마, specific_name) → 시그니처 문자열 */
        val routineParams: Map<Pair<String, String>, String>,
    )

    /** 스키마 이름은 DB에 스키마를 만들 수 있는 누구나 정하는 값이라 조회문에는 `?`로만 넣는다. */
    private fun collectBodies(schema: String): BodyHarvest {
        val views = mutableMapOf<Pair<String, String>, String>()
        val triggers = mutableMapOf<Pair<String, String>, MutableList<TriggerDoc>>()
        val routines = mutableListOf<Triple<String, String, RoutineDoc>>()
        val params = mutableMapOf<Pair<String, String>, String>()

        if (dialect == "db2") {
            val specialized = db2Bodies(conn, schema, limitations)
            return BodyHarvest(
                specialized.views,
                specialized.triggers,
                specialized.routines,
                specialized.routineParams,
            )
        }
        if (dialect == "informix") {
            val specialized = informixBodies(conn, schema, limitations)
            return BodyHarvest(
                specialized.views,
                specialized.triggers,
                specialized.routines,
                specialized.routineParams,
            )
        }

        when (dialect) {
            "oracle" -> {
                // Oracle엔 INFORMATION_SCHEMA가 없다 — ALL_* 딕셔너리로 대체.
                // TEXT/TRIGGER_BODY/QUERY는 LONG이라 스트림 주의가 필요하지만
                // ojdbc는 getString으로 읽어준다.
                bestEffort("views",
                    "SELECT OWNER, VIEW_NAME, TEXT FROM ALL_VIEWS WHERE OWNER = ?", schema) { rs ->
                    views[rs.getString(1) to rs.getString(2)] = rs.getString(3) ?: return@bestEffort
                }
                bestEffort("materialized views",
                    "SELECT OWNER, MVIEW_NAME, QUERY FROM ALL_MVIEWS WHERE OWNER = ?", schema) { rs ->
                    views[rs.getString(1) to rs.getString(2)] = rs.getString(3) ?: return@bestEffort
                }
                // 트리거 소유자는 테이블 소유자와 다를 수 있어 테이블 소유자로 묶는다. 문서에는 트리거 소유자를 실을
                // 자리가 없고 본문의 한정하지 않은 이름은 트리거 소유자 스키마에서 풀리므로, 소유자가 다르면 본문 없이
                // 대상만 남긴다. 스키마·DB 트리거는 TABLE_NAME이 NULL이고 붙일 테이블이 없다. Go collectTriggers와 같다.
                var foreignTriggers = 0
                var untargetedTriggers = 0
                bestEffort("triggers",
                    "SELECT OWNER, TABLE_OWNER, TABLE_NAME, TRIGGER_NAME, TRIGGER_BODY FROM ALL_TRIGGERS " +
                        "WHERE (TABLE_OWNER = ? OR (OWNER = ? AND TABLE_NAME IS NULL))", schema, schema) { rs ->
                    val owner = rs.getString(1)
                    val tableOwner = rs.getString(2)
                    val table = rs.getString(3)
                    if (tableOwner == null || table == null) {
                        if (owner == schema) untargetedTriggers++
                        return@bestEffort
                    }
                    val foreign = owner != tableOwner
                    if (foreign) foreignTriggers++
                    triggers.getOrPut(tableOwner to table) { mutableListOf() } +=
                        TriggerDoc(rs.getString(4), if (foreign) null else rs.getString(5))
                }
                if (foreignTriggers > 0) {
                    limitations += "$schema: $foreignTriggers triggers are owned by another schema; their bodies are " +
                        "omitted because unqualified names resolve in the trigger owner's schema"
                }
                if (untargetedTriggers > 0) {
                    limitations += "$schema: $untargetedTriggers schema or database triggers have no table and were not collected"
                }
                // routine — ALL_OBJECTS가 kind를, ALL_SOURCE가 LINE순 몸체를 준다.
                // PACKAGE는 스펙과 BODY를 따로 보관한다 — 멤버 몸체는 BODY
                // 텍스트를 멤버 헤더로 나눠 귀속하고, 경계를 못 찾은 멤버는
                // body 없이 limitation으로 센다(추측 귀속 금지).
                val oracleBodies = mutableMapOf<Triple<String, String, String>, StringBuilder>()
                bestEffort("routines",
                    "SELECT o.OWNER, o.OBJECT_NAME, o.OBJECT_TYPE, s.LINE, s.TEXT " +
                        "FROM ALL_OBJECTS o " +
                        "JOIN ALL_SOURCE s ON s.OWNER = o.OWNER " +
                        "  AND s.NAME = o.OBJECT_NAME AND s.TYPE = o.OBJECT_TYPE " +
                        "WHERE o.OBJECT_TYPE IN ('PROCEDURE','FUNCTION','PACKAGE','PACKAGE BODY') " +
                        "  AND o.OWNER = ? " +
                        "ORDER BY o.OWNER, o.OBJECT_NAME, s.LINE", schema) { rs ->
                    val key = Triple(rs.getString(1), rs.getString(2), rs.getString(3))
                    oracleBodies.getOrPut(key) { StringBuilder() }.append(rs.getString(5))
                }
                // 패키지 멤버 목록 — ALL_PROCEDURES가 카탈로그상 멤버를
                // SUBPROGRAM_ID(선언 순)로 준다. OVERLOAD는 같은 이름의
                // 오버로드를 구분한다(NULL이면 비오버로드).
                val pkgMembers = mutableMapOf<Pair<String, String>, MutableList<Pair<String, String?>>>()
                bestEffort("package members",
                    "SELECT OWNER, OBJECT_NAME, PROCEDURE_NAME, OVERLOAD " +
                        "FROM ALL_PROCEDURES WHERE PROCEDURE_NAME IS NOT NULL " +
                        "AND OWNER = ? " +
                        "ORDER BY OWNER, OBJECT_NAME, SUBPROGRAM_ID", schema) { rs ->
                    pkgMembers.getOrPut(rs.getString(1) to rs.getString(2)) { mutableListOf() } +=
                        (rs.getString(3) to rs.getString(4))
                }
                // 멤버 시그니처와 kind — PACKAGE_NAME이 있는 인자 행.
                // POSITION=0은 반환값이라 함수의 표시다.
                val memberParams = mutableMapOf<Triple<String, String, String>, String>()
                val memberFunctions = mutableSetOf<Triple<String, String, String>>()
                bestEffort("package member arguments",
                    "SELECT OWNER, PACKAGE_NAME, OBJECT_NAME, DATA_TYPE, POSITION, OVERLOAD " +
                        "FROM ALL_ARGUMENTS WHERE PACKAGE_NAME IS NOT NULL " +
                        "AND OWNER = ? " +
                        "ORDER BY OWNER, PACKAGE_NAME, OBJECT_NAME, OVERLOAD, SEQUENCE", schema) { rs ->
                    val key = Triple(rs.getString(1), rs.getString(2),
                        rs.getString(3) + (rs.getString(6)?.let { "#$it" } ?: ""))
                    if (rs.getInt(5) == 0) memberFunctions += key
                    else memberParams.merge(key, rs.getString(4).lowercase()) { a, b -> "$a, $b" }
                }
                val specBodies = mutableMapOf<Pair<String, String>, String>()
                val implBodies = mutableMapOf<Pair<String, String>, String>()
                for ((key, body) in oracleBodies) {
                    when (key.third) {
                        "PACKAGE" -> specBodies[key.first to key.second] = body.toString()
                        "PACKAGE BODY" -> implBodies[key.first to key.second] = body.toString()
                        else -> routines += Triple(key.first, key.second, RoutineDoc(
                            name = key.second,
                            kind = key.third.lowercase(),
                            // PL/SQL — plpgsql과 같은 계약이라 엔진이 문장 추출로 파싱한다.
                            language = "plsql",
                            body = body.toString(),
                        ))
                    }
                }
                for (pkg in (specBodies.keys + implBodies.keys).sortedBy { it.second }) {
                    val (owner, pname) = pkg
                    val spec = specBodies[pkg]
                    val impl = implBodies[pkg]
                    val members = if (impl != null) pkgMembers[pkg].orEmpty() else emptyList()
                    val memberDocs = mutableListOf<Triple<String, String, RoutineDoc>>()
                    if (impl != null && members.isNotEmpty()) {
                        val keys = members.map { (mname, overload) ->
                            Triple(owner, pname, mname + (overload?.let { "#$it" } ?: ""))
                        }
                        val catalog = members.zip(keys) { (mname, _), key ->
                            PackageMember(mname, key in memberFunctions, memberParams[key].orEmpty())
                        }
                        // 분할 실패는 이 패키지 멤버의 limitation으로만 남긴다 — 컴파일 오류가 난
                        // 본문 하나 때문에 다른 패키지와 문서 전체의 수집을 끝내지 않는다.
                        // 정의 수·오버로드 형이 카탈로그와 맞지 않는 멤버도 추측하지 않고 limitation이다.
                        val slices = runCatching { attributePackageMembers(impl, catalog) }
                            .getOrElse { error ->
                                val msg = error.message?.replace(Regex("\\s+"), " ")?.let { ": $it" }.orEmpty()
                                limitations += "$owner.$pname: package body could not be split into members " +
                                    "(${error.javaClass.simpleName}$msg); member body edges are omitted"
                                catalog.map { PackageMemberSlice(null, PACKAGE_BOUNDARY_NOT_FOUND) }
                            }
                        for ((index, member) in catalog.withIndex()) {
                            val key = keys[index]
                            // specific 키는 `pkg.m#ov` — 같은 이름의 독립 routine이나
                            // 오버로드된 형제 멤버와 병합 키가 충돌하지 않게 한다.
                            memberDocs += Triple(owner, "$pname.${key.third}", RoutineDoc(
                                name = member.name,
                                kind = if (member.function) "function" else "procedure",
                                language = "plsql",
                                body = slices[index].body,
                                signature = memberParams[key],
                                memberOf = pname,
                            ))
                            slices[index].reason?.let { limitations += "$owner.$pname.${member.name}: $it" }
                        }
                    }
                    // 멤버를 냈으면 패키지 몸체는 스펙이 대표다 — 실행 문장은
                    // 멤버 몸체에 있다. 못 냈으면 옛 동작(BODY 통째 귀속)을 유지.
                    routines += Triple(owner, pname, RoutineDoc(
                        name = pname,
                        kind = "package",
                        language = "plsql",
                        body = if (memberDocs.isNotEmpty()) spec ?: impl else impl ?: spec,
                    ))
                    routines += memberDocs
                }
                // 파라미터 — POSITION=0은 반환값이라 제외(MySQL ordinal=0 함정과 같다).
                bestEffort("routine parameters",
                    "SELECT OWNER, OBJECT_NAME, DATA_TYPE FROM ALL_ARGUMENTS " +
                        "WHERE POSITION > 0 AND PACKAGE_NAME IS NULL " +
                        "AND OWNER = ? " +
                        "ORDER BY OWNER, OBJECT_NAME, SEQUENCE", schema) { rs ->
                    params.merge(rs.getString(1) to rs.getString(2),
                        rs.getString(3).lowercase()) { a, b -> "$a, $b" }
                }
            }
            "sqlite" -> {
                // SQLite도 INFORMATION_SCHEMA가 없다 — sqlite_master가 원문을 가진다.
                // 네이티브 reader가 쓰는 것과 같은 소스라 몸체 패리티가 맞는다.
                bestEffort("views",
                    "SELECT name, sql FROM sqlite_master WHERE type = 'view'") { rs ->
                    views["main" to rs.getString(1)] = rs.getString(2) ?: return@bestEffort
                }
                bestEffort("triggers",
                    "SELECT name, tbl_name, sql FROM sqlite_master WHERE type = 'trigger'") { rs ->
                    triggers.getOrPut("main" to triggerTargetKey(rs.getString(2))) { mutableListOf() } +=
                        TriggerDoc(rs.getString(1), rs.getString(3))
                }
            }
            "sqlserver" -> {
                // MSSQL의 INFORMATION_SCHEMA는 몸체를 4000자에서 자른다 —
                // sys.sql_modules.definition이 nvarchar(max)라 온전한 원문이다.
                bestEffort("views",
                    "SELECT SCHEMA_NAME(o.schema_id), o.name, m.definition " +
                        "FROM sys.views o " +
                        "JOIN sys.sql_modules m ON m.object_id = o.object_id " +
                        "WHERE SCHEMA_NAME(o.schema_id) = ?", schema) { rs ->
                    views[rs.getString(1) to rs.getString(2)] =
                        rs.getString(3) ?: return@bestEffort
                }
                bestEffort("triggers",
                    "SELECT SCHEMA_NAME(p.schema_id), p.name, t.name, m.definition " +
                        "FROM sys.triggers t " +
                        "JOIN sys.objects p ON p.object_id = t.parent_id " +
                        "JOIN sys.sql_modules m ON m.object_id = t.object_id " +
                        "WHERE t.parent_class = 1 AND SCHEMA_NAME(p.schema_id) = ?", schema) { rs ->
                    triggers.getOrPut(rs.getString(1) to rs.getString(2)) { mutableListOf() } +=
                        TriggerDoc(rs.getString(3), rs.getString(4))
                }
                bestEffort("routines",
                    "SELECT SCHEMA_NAME(o.schema_id), o.name, o.type, m.definition " +
                        "FROM sys.objects o " +
                        "JOIN sys.sql_modules m ON m.object_id = o.object_id " +
                        "WHERE o.type IN ('P','FN','IF','TF') " +
                        "  AND SCHEMA_NAME(o.schema_id) = ?", schema) { rs ->
                    val name = rs.getString(2)
                    routines += Triple(
                        rs.getString(1),
                        name, // T-SQL은 오버로드가 없어 specific=name
                        RoutineDoc(
                            name = name,
                            // type은 char(2)라 'P '처럼 후행 공백이 온다.
                            kind = if (rs.getString(3).trim() == "P") "procedure" else "function",
                            // T-SQL 본문 — 엔진이 BEGIN..END 껍질을 벗겨 파싱한다.
                            language = "sql",
                            body = rs.getString(4),
                        ),
                    )
                }
                bestEffort("routine parameters",
                    "SELECT SCHEMA_NAME(o.schema_id), o.name, TYPE_NAME(p.user_type_id) " +
                        "FROM sys.parameters p " +
                        "JOIN sys.objects o ON o.object_id = p.object_id " +
                        "WHERE o.type IN ('P','FN','IF','TF') AND p.parameter_id > 0 " +
                        "  AND SCHEMA_NAME(o.schema_id) = ? " +
                        "ORDER BY o.name, p.parameter_id", schema) { rs ->
                    // parameter_id=0은 반환값 — MySQL의 ordinal=0과 같은 함정.
                    params.merge(rs.getString(1) to rs.getString(2),
                        rs.getString(3).lowercase()) { a, b -> "$a, $b" }
                }
            }
            else -> {
            // PostgreSQL 정보 스키마는 비소유자의 정의를 NULL로 숨긴다.
            // 네이티브 reader와 같은 원본 카탈로그에서 이름·정의를 옮긴다.
            val viewSql = if (dialect == "postgres")
                "SELECT schemaname, viewname, definition FROM pg_views WHERE schemaname = ? " +
                    "UNION ALL SELECT schemaname, matviewname, definition FROM pg_matviews WHERE schemaname = ?"
            else "SELECT TABLE_SCHEMA, TABLE_NAME, VIEW_DEFINITION FROM INFORMATION_SCHEMA.VIEWS WHERE TABLE_SCHEMA = ?"
            // PostgreSQL은 뷰와 물화뷰를 UNION ALL로 함께 읽어 같은 스키마를 두 번 바인드한다.
            val viewParams = if (dialect == "postgres") arrayOf(schema, schema) else arrayOf(schema)
            bestEffort("views",
                viewSql, *viewParams) { rs ->
                views[rs.getString(1) to rs.getString(2)] = rs.getString(3) ?: return@bestEffort
            }
            val triggerSql = if (dialect == "postgres")
                "SELECT n.nspname, c.relname, t.tgname, pg_get_triggerdef(t.oid) FROM pg_trigger t " +
                    "JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace " +
                    "WHERE NOT t.tgisinternal AND n.nspname = ?"
            else "SELECT TRIGGER_SCHEMA, EVENT_OBJECT_TABLE, TRIGGER_NAME, ACTION_STATEMENT " +
                "FROM INFORMATION_SCHEMA.TRIGGERS WHERE TRIGGER_SCHEMA = ?"
            bestEffort("triggers",
                triggerSql, schema) { rs ->
                val key = rs.getString(1) to rs.getString(2)
                triggers.getOrPut(key) { mutableListOf() } +=
                    TriggerDoc(rs.getString(3), rs.getString(4))
            }
            if (dialect == "postgres") {
                // PostgreSQL INFORMATION_SCHEMA는 집계 시그니처를 생략하고
                // ROUTINE_TYPE을 NULL로 돌려줄 수 있다. pg_proc가 종류·언어·
                // 오버로드 식별자·identity-argument 시그니처의 권위 있는 원천이다.
                bestEffort("routines",
                    "SELECT n.nspname, p.oid, p.proname, p.prokind::text, l.lanname, " +
                        "pg_get_function_identity_arguments(p.oid), " +
                        "CASE WHEN p.prokind = 'a' THEN NULL ELSE pg_get_functiondef(p.oid) END " +
                        "FROM pg_proc p " +
                        "JOIN pg_namespace n ON n.oid = p.pronamespace " +
                        "JOIN pg_language l ON l.oid = p.prolang " +
                        "WHERE n.nspname = ? AND p.prokind IN ('f', 'p', 'a', 'w') " +
                        "ORDER BY p.proname, pg_get_function_identity_arguments(p.oid), p.oid", schema) { rs ->
                    val name = rs.getString(3)
                    val kind = when (rs.getString(4)) {
                        "f", "a", "w" -> "function"
                        "p" -> "procedure"
                        else -> return@bestEffort
                    }
                    routines += Triple(
                        rs.getString(1),
                        "${name}_${rs.getLong(2)}",
                        RoutineDoc(
                            name = name,
                            kind = kind,
                            language = rs.getString(5),
                            signature = rs.getString(6),
                            body = rs.getString(7),
                        ),
                    )
                }
            } else if (dialect == "mysql" || dialect == "mariadb") {
                collectMySQLRoutines(schema, routines)
            } else {
                bestEffort("routines",
                    "SELECT ROUTINE_SCHEMA, ROUTINE_NAME, SPECIFIC_NAME, ROUTINE_TYPE, " +
                        "ROUTINE_DEFINITION, EXTERNAL_LANGUAGE FROM INFORMATION_SCHEMA.ROUTINES " +
                        "WHERE ROUTINE_SCHEMA = ?", schema) { rs ->
                    val rtype = rs.getString(4) ?: return@bestEffort
                    routines += Triple(
                        rs.getString(1),
                        rs.getString(3),
                        RoutineDoc(
                            name = rs.getString(2),
                            kind = when (rtype.uppercase()) {
                                "PROCEDURE" -> "procedure"
                                else -> "function"
                            },
                            language = rs.getString(6)?.lowercase(),
                            body = rs.getString(5),
                        ),
                    )
                }
                bestEffort("routine parameters",
                    "SELECT SPECIFIC_SCHEMA, SPECIFIC_NAME, DATA_TYPE, ORDINAL_POSITION " +
                        "FROM INFORMATION_SCHEMA.PARAMETERS WHERE ORDINAL_POSITION > 0 " +
                        "AND SPECIFIC_SCHEMA = ? " +
                        "ORDER BY ORDINAL_POSITION", schema) { rs ->
                    val key = rs.getString(1) to rs.getString(2)
                    params.merge(key, rs.getString(3).lowercase()) { a, b -> "$a, $b" }
                }
            }
            }
        }

        // 스키마 필터 — INFORMATION_SCHEMA 쿼리엔 필터를 못 넣어 수확 후 거른다.
        // 시스템 스키마도 여기서 거른다(MySQL의 sys는 information_schema에서도 온다).
        fun keep(schema: String) =
            !isSystem(schema) && (schemaFilter.isEmpty() || schema in schemaFilter)
        views.keys.removeIf { !keep(it.first) }
        triggers.keys.removeIf { !keep(it.first) }
        routines.removeIf { !keep(it.first) }
        params.keys.removeIf { !keep(it.first) }
        return BodyHarvest(views, triggers, routines, params)
    }

    /**
     * MySQL·MariaDB의 저장 루틴이다. function과 procedure는 이름 공간이 따로라 이름이 같은 둘이 함께 있을 수 있다. 인자를
     * SPECIFIC_NAME만으로 묶으면 서로의 인자가 섞이므로 ROUTINE_TYPE까지 맞춘다. OUT·INOUT 인자도 시그니처에 든다
     * (ordinal 0은 반환값). 언어 열은 MariaDB에서 비어 있고 저장 루틴은 SQL뿐이라 "sql"로 둔다. 형은 길이까지 담은
     * DTD_IDENTIFIER를 쉼표로만 이어, 네이티브 reader·Go 프로브와 같은 시그니처가 되게 한다.
     */
    private fun collectMySQLRoutines(schema: String, routines: MutableList<Triple<String, String, RoutineDoc>>) {
        val signatures = mutableMapOf<Pair<String, String>, String>()
        bestEffort("routine parameters",
            "SELECT ROUTINE_TYPE, SPECIFIC_NAME, DTD_IDENTIFIER FROM INFORMATION_SCHEMA.PARAMETERS " +
                "WHERE SPECIFIC_SCHEMA = ? AND ORDINAL_POSITION > 0 " +
                "ORDER BY ROUTINE_TYPE, SPECIFIC_NAME, ORDINAL_POSITION", schema) { rs ->
            val type = rs.getString(3) ?: return@bestEffort
            signatures.merge(rs.getString(1) to rs.getString(2), type) { a, b -> "$a,$b" }
        }
        bestEffort("routines",
            "SELECT ROUTINE_NAME, ROUTINE_TYPE, ROUTINE_DEFINITION FROM INFORMATION_SCHEMA.ROUTINES " +
                "WHERE ROUTINE_SCHEMA = ?", schema) { rs ->
            val name = rs.getString(1)
            val type = rs.getString(2) ?: return@bestEffort
            routines += Triple(schema, name, RoutineDoc(
                name = name,
                kind = if (type == "PROCEDURE") "procedure" else "function",
                language = "sql",
                body = rs.getString(3),
                signature = signatures[type to name],
            ))
        }
    }

    /** getFunctions/getProcedures가 주는 (스키마, 이름, kind) — 몸체 없는
     *  메타 행이라 한 번만 긁어 스키마별로 재사용한다.
     *
     *  SQLite엔 routine 개념이 없다 — getFunctions는 NPE를 던지는 드라이버라
     *  무의미한 limitation만 남으므로 아예 건너뛴다. MSSQL도 건너뛴다 —
     *  getFunctions가 프로시저까지 함수로 돌려주고 이름에 ;N 접미사를 붙여
     *  sys.objects 수확과 충돌·오분류만 만든다(kind는 sys.objects가 권위).
     *  MySQL·MariaDB도 건너뛴다 — information_schema가 권위이고, Connector/J의 getProcedures는
     *  함수까지 돌려주어 없는 프로시저를 만든다.
     *  Oracle도 건너뛴다 — ALL_OBJECTS+ALL_SOURCE가 kind·몸체를 권위 있게
     *  주는데, getProcedures는 패키지 routine까지 섞어 귀속을 흐린다. */
    private data class MetaRoutine(val schema: String, val name: String, val kind: String)

    private val metaRoutineRows: List<MetaRoutine> by lazy {
        val rows = mutableListOf<MetaRoutine>()
        fun accept(schema: String?): String? =
            schema?.takeIf {
                !isSystem(it) && (schemaFilter.isEmpty() || it in schemaFilter)
            }
        if (dialect != "sqlite" && dialect != "sqlserver" && dialect != "oracle" &&
            dialect != "db2" && dialect != "informix" && dialect != "postgres" &&
            dialect != "mysql" && dialect != "mariadb") {
            runCatching {
                meta.getFunctions(null, null, null).use { rs ->
                    while (rs.next()) {
                        accept(rs.strOrNull("FUNCTION_SCHEM") ?: rs.strOrNull("FUNCTION_CAT"))
                            ?.let { rows += MetaRoutine(it, rs.getString("FUNCTION_NAME"), "function") }
                    }
                }
            }.onFailure { limitations += "getFunctions failed: ${it.message}" }
            runCatching {
                meta.getProcedures(null, null, null).use { rs ->
                    while (rs.next()) {
                        accept(rs.strOrNull("PROCEDURE_SCHEM") ?: rs.strOrNull("PROCEDURE_CAT"))
                            ?.let { rows += MetaRoutine(it, rs.getString("PROCEDURE_NAME"), "procedure") }
                    }
                }
            }.onFailure { limitations += "getProcedures failed: ${it.message}" }
        }
        rows
    }

    /** 스키마 하나의 routine — 메타 행과 몸체 수확분을 키로 병합하고
     *  usage를 귀속한다(오버로드는 funcname만으로 구분 못 해 미수집). */
    private fun routinesOf(schema: String, bodies: BodyHarvest, usage: UsageHarvest): List<RoutineDoc> {
        // MySQL은 이름이 같은 function과 procedure를 허용하고 specific_name도 같아 종류까지 키에 넣는다. 다른 방언의
        // 메타 행은 종류를 틀리게 알려 줄 수 있어(getProcedures가 함수까지 주는 드라이버) 이름으로만 합친다.
        val kindMatters = dialect == "mysql" || dialect == "mariadb"
        val byKey = linkedMapOf<Triple<String, String?, String>, RoutineDoc>()

        fun merge(name: String, kind: String, language: String?, body: String?, specific: String?,
                  signature: String? = null, memberOf: String? = null) {
            // MSSQL의 JDBC 메타는 이름을 `touch_customer;1`(numbered procedure
            // 명명)로 돌려준다 — sys.objects의 이름과 맞추려면 ;N을 떼야 한다.
            val normName = if (dialect == "sqlserver") name.substringBefore(';') else name
            // 키는 specific_name 우선 — 오버로드는 ROUTINE_NAME이 같아도 다르다.
            // meta 행이 먼저 이름키로 들어갔으면 특정키로 옮겨 흡수한다.
            val keyKind = kind.takeIf { kindMatters }
            val key = Triple(schema, keyKind, specific ?: normName)
            val nameKey = Triple(schema, keyKind, normName)
            // 멤버 행의 키는 `pkg.m` 형태라 이름키 흡수를 하면 같은 이름의
            // 독립 routine이 통째로 멤버 문서에 흡수된다 — 멤버는 흡수 안 한다.
            val stale = if (memberOf == null && key != nameKey) byKey.remove(nameKey) else null
            val prior = byKey[key] ?: stale
            val sig = bodies.routineParams[schema to (specific ?: normName)] ?: bodies.routineParams[schema to normName]
            byKey[key] = RoutineDoc(
                name = normName,
                kind = prior?.kind ?: kind,
                language = prior?.language ?: language,
                body = prior?.body ?: body,
                signature = prior?.signature ?: signature ?: sig,
                // memberOf·signature는 수확 단계에서만 온다 — 재조립 때 떨구면
                // 멤버 귀속과 오버로드 구분이 함께 사라진다.
                memberOf = prior?.memberOf ?: memberOf,
            )
        }

        for (row in metaRoutineRows) {
            if (row.schema == schema) merge(row.name, row.kind, null, null, null)
        }
        // information_schema 수확분 — 이미 수확 단계에서 스키마·specific_name이 붙어 있다.
        for ((rschema, specific, doc) in bodies.routines) {
            if (rschema != schema) continue
            merge(doc.name, doc.kind, doc.language, doc.body, specific,
                signature = doc.signature, memberOf = doc.memberOf)
        }

        val rts = byKey.values.toList()
        val nameCounts = rts.groupingBy { it.name }.eachCount()
        // funcname엔 시그니처가 없다 — 같은 이름의 오버로드가 있으면
        // 어느 것의 calls인지 모르므로 미귀속(네이티브와 같은 규칙).
        val ambiguous = rts.count {
            nameCounts[it.name] != 1 && usage.functions.containsKey(schema to it.name)
        }
        if (ambiguous > 0) {
            limitations += "$schema: usage was not collected for $ambiguous overloaded routine(s) " +
                "because funcname alone cannot attribute it"
        }
        return rts.map { rt ->
            rt.copy(usage = usage.functions[schema to rt.name].takeIf { nameCounts[rt.name] == 1 })
        }.sortedWith(compareBy({ it.name }, { it.signature ?: "" }, { it.kind }))
    }

    // ---- 사용 통계: 방언별 통계 뷰, 없는 방언은 빈 수확(0이 아니라 미수집) ----

    private data class UsageHarvest(
        val tables: Map<Pair<String, String>, UsageDoc>,
        val indexes: Map<Triple<String, String, String>, UsageDoc>,
        val functions: Map<Pair<String, String>, UsageDoc>,
    )

    /** 통계는 since 이후만 유효하다는 게 계약의 핵심 — 쿼리가 지원되는 방언만
     *  수확하고, 실패는 limitation으로 신고해 0으로 오독되지 않게 한다. */
    private fun collectUsage(): UsageHarvest {
        val tables = mutableMapOf<Pair<String, String>, UsageDoc>()
        val indexes = mutableMapOf<Triple<String, String, String>, UsageDoc>()
        val functions = mutableMapOf<Pair<String, String>, UsageDoc>()
        when (dialect) {
            "postgres" -> {
                // 테이블별 리셋 시각은 없다 — pg_stat_database.stats_reset이
                // 모든 카운터의 공통 하한(pg_stat_reset은 DB 전체를 리셋).
                // 리셋된 적 없는 클러스터에선 NULL이라 서버 기동 시각으로 폴백.
                val since = runCatching {
                    conn.createStatement().use { st ->
                        st.executeQuery(
                            "SELECT COALESCE(stats_reset::text, pg_postmaster_start_time()::text) " +
                                "FROM pg_stat_database WHERE datname = current_database()"
                        ).use { rs -> if (rs.next()) rs.getString(1) else null }
                    }
                }.getOrNull()
                // track_counts=off면 모든 카운터가 0인 행이 나온다 — 관측된 0이
                // 아니므로 테이블·인덱스 usage를 싣지 않고 limitation으로 남긴다.
                val counting = runCatching {
                    conn.createStatement().use { st ->
                        st.executeQuery("SELECT current_setting('track_counts')")
                            .use { rs -> if (rs.next()) rs.getString(1) else null }
                    }
                }.getOrNull()
                if (counting != "on") {
                    limitations += "track_counts=off: table/index usage was not collected (counters are disabled; zero rows are not observations)"
                } else {
                    // 파티션 부모(relkind p)는 스캔이 리프 파티션에 세어져 항상 0이라 제외한다.
                    bestEffort("table stats",
                        "SELECT s.schemaname, s.relname, " +
                            "s.seq_tup_read + COALESCE(s.idx_tup_fetch,0), " +
                            "s.n_tup_ins + s.n_tup_upd + s.n_tup_del, " +
                            "s.seq_scan + COALESCE(s.idx_scan,0) " +
                            "FROM pg_stat_user_tables s JOIN pg_class c ON c.oid = s.relid " +
                            "WHERE c.relkind <> 'p'") { rs ->
                        tables[rs.getString(1) to rs.getString(2)] =
                            UsageDoc(since, rs.getLong(3), rs.getLong(4), scans = rs.getLong(5))
                    }
                    bestEffort("index stats",
                        "SELECT schemaname, relname, indexrelname, idx_scan " +
                            "FROM pg_stat_user_indexes") { rs ->
                        indexes[Triple(rs.getString(1), rs.getString(2), rs.getString(3))] =
                            UsageDoc(since, rs.getLong(4), 0)
                    }
                }
                // routine 호출 수 — calls를 reads에 싣는다(단위는 kind별로 다르다는
                // 계약). funcname엔 시그니처가 없어 오버로드 귀속은 extract()에서
                // 이름 유일성으로 판별한다(네이티브 reader와 같은 규칙).
                // track_functions=none이면 뷰가 0행(0 호출이 아니라 미수집)이라
                // 비어 있는 이유를 limitation으로 남긴다.
                val tracking = runCatching {
                    conn.createStatement().use { st ->
                        st.executeQuery("SELECT current_setting('track_functions')")
                            .use { rs -> if (rs.next()) rs.getString(1) else null }
                    }
                }.getOrNull()
                if (tracking == "none") {
                    limitations += "track_functions=none: routine usage was not collected (function statistics are disabled)"
                } else {
                    bestEffort("function stats",
                        "SELECT schemaname, funcname, calls, total_time, self_time " +
                            "FROM pg_stat_user_functions") { rs ->
                        // track_calls는 track_functions와 별개 스위치 — 꺼져 있으면
                        // 시간 컬럼이 NULL이라 getObject+cast로 받는다.
                        functions[rs.getString(1) to rs.getString(2)] =
                            UsageDoc(
                                since, rs.getLong(3), 0,
                                rs.getObject(4) as? Double,
                                rs.getObject(5) as? Double,
                            )
                    }
                }
            }
            "mysql", "mariadb" -> {
                // MariaDB는 performance_schema=OFF가 기본값 — sys 통계 뷰는
                // 쿼리는 되지만 0행이라, 꺼져 있으면 그 이유를 limitation으로
                // 남기고 수확을 건너뛴다(0행을 "관측된 0"으로 오독하지 않기 위해).
                val pfs = runCatching {
                    conn.createStatement().use { st ->
                        st.executeQuery("SELECT CAST(@@performance_schema AS CHAR)")
                            .use { rs -> if (rs.next()) rs.getString(1) else null }
                    }
                }.getOrNull()
                if (pfs == "0" || pfs == "OFF") {
                    limitations += "performance_schema=OFF: usage was not collected (statistics are disabled, the MariaDB default)"
                } else {
                    // performance_schema·sys는 재시작에 리셋된다 — uptime 역산이 since.
                    val since = runCatching {
                        conn.createStatement().use { st ->
                            st.executeQuery(
                                "SELECT NOW() - INTERVAL VARIABLE_VALUE SECOND " +
                                    "FROM performance_schema.global_status " +
                                    "WHERE VARIABLE_NAME='Uptime'"
                            ).use { rs -> if (rs.next()) rs.getString(1) else null }
                        }
                    }.getOrNull()
                    bestEffort("table stats",
                        "SELECT table_schema, table_name, rows_fetched, " +
                            "rows_inserted + rows_updated + rows_deleted " +
                            "FROM sys.schema_table_statistics") { rs ->
                        tables[rs.getString(1) to rs.getString(2)] =
                            UsageDoc(since, rs.getLong(3), rs.getLong(4))
                    }
                    // 재시작 이후 한 번도 안 쓰인 인덱스 명단 — 명단에 없는 것은
                    // 사용량이 모르는 것이지 0이 아니라서, 명단의 것만 0으로 싣는다.
                    bestEffort("unused indexes",
                        "SELECT object_schema, object_name, index_name " +
                            "FROM sys.schema_unused_indexes") { rs ->
                        indexes[Triple(rs.getString(1), rs.getString(2), rs.getString(3))] =
                            UsageDoc(since, 0, 0)
                    }
                }
            }
        }
        fun keep(schema: String) =
            !isSystem(schema) && (schemaFilter.isEmpty() || schema in schemaFilter)
        tables.keys.removeIf { !keep(it.first) }
        indexes.keys.removeIf { !keep(it.first) }
        functions.keys.removeIf { !keep(it.first) }
        return UsageHarvest(tables, indexes, functions)
    }

    /** best-effort 쿼리 — 실패를 limitation으로 변환해 숨기지 않는다.
     *  [params]는 `?` 순서대로 바인드한다. 따옴표 이중화만으로는 백슬래시를 이스케이프로
     *  읽는 세션(MySQL 기본 sql_mode, PostgreSQL standard_conforming_strings=off)에서
     *  리터럴 경계가 지켜지지 않아, 값은 SQL 원문에 넣지 않는다. */
    private fun bestEffort(label: String, sql: String, vararg params: String, row: (ResultSet) -> Unit) {
        runCatching {
            conn.prepareStatement(sql).use { st ->
                // 연결 속성(defaultRowPrefetch) 없이 넘어온 연결에서도 원문 조회는 큰 묶음으로 받는다.
                if (dialect == "oracle") st.fetchSize = ORACLE_FETCH_ROWS
                params.forEachIndexed { index, value -> st.setString(index + 1, value) }
                st.executeQuery().use { rs -> while (rs.next()) row(rs) }
            }
        }.onFailure {
            // 한 줄로 — 줄바꿈이 들어가면 limitation 텍스트가 지저분해진다.
            val msg = it.message?.replace(Regex("\\s+"), " ")
            limitations += "$label source text was not collected (${it.javaClass.simpleName}: $msg); edges may be missing"
        }
    }
}
