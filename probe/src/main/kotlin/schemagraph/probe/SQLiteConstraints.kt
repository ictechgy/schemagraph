package schemagraph.probe

import java.sql.Connection
import java.sql.DatabaseMetaData
import java.sql.SQLException
import java.util.regex.Pattern

// sqlite-jdbc의 getPrimaryKeys·getImportedKeys는 호출마다 sqlite_schema 전체를 lower(name)으로
// 훑고, FK 행마다 대상 테이블을 찾느라 한 번 더 훑는다. 테이블이 N개면 수집이 O(N²)이다.
//
// PK는 그 드라이버의 규칙(DDL 정규식, 같은 PRAGMA 원문)을 그대로 옮기고 DDL만 수집당 한 번 읽는다.
// 드라이버가 예외를 던지거나 결과문을 escape 없이 조립해 결과가 달라지는 입력은 흉내 내지 않는다.
// null을 돌려 드라이버 메타데이터에 맡기므로 실패 문구까지 이전과 같다.
//
// FK는 드라이버의 행을 쓰지 않는다. getImportedKeys에는 FK id가 없어 같은 테이블을 가리키는 복합 FK 둘이
// 섞이고, 생략한 대상 컬럼은 대상 PK의 첫 컬럼으로 채워진다. foreign_key_list가 둘 다 그대로 알려 준다.

/** 규칙을 옮겨 온 sqlite-jdbc 버전. 다른 버전은 그 드라이버의 규칙을 따르도록 메타데이터를 쓴다. */
internal const val REPLICATED_SQLITE_JDBC_VERSION = "3.51.1.0"

/** 드라이버는 결과 행마다 SELECT 항 하나를 UNION으로 잇는다. 번들 SQLite의 MAX_COMPOUND_SELECT(500)를
 *  넘으면 "too many terms in compound SELECT"로 실패하므로 그런 테이블은 드라이버에 맡긴다. */
private const val DRIVER_COMPOUND_TERMS = 500

// 아래 세 정규식은 sqlite-jdbc 3.51.1.0 JDBC3DatabaseMetaData의 원문과 플래그를 그대로 옮겼다.
/** PK_UNNAMED_PATTERN — 이름 없는 PK의 컬럼 목록. */
private val PK_UNNAMED = Pattern.compile(
    ".*PRIMARY\\s+KEY\\s*\\((.*?)\\).*", Pattern.CASE_INSENSITIVE or Pattern.DOTALL)

/** PK_NAMED_PATTERN — 이름 있는 PK. 앞의 `.*`가 탐욕적이라 PK 앞의 마지막 CONSTRAINT를 잡는다. */
private val PK_NAMED = Pattern.compile(
    ".*CONSTRAINT\\s*(.*?)\\s*PRIMARY\\s+KEY\\s*\\((.*?)\\).*", Pattern.CASE_INSENSITIVE or Pattern.DOTALL)

/** [ScannedDdl.masked]에서 이름 하나. 인용한 이름은 같은 따옴표가 이어진 한 덩어리다. */
private const val QUOTED_NAME = "\"+|`+|\\[+|'+"
private const val BARE_NAME = "[^\\s(),;\"'`\\[]++"

/**
 * 테이블 수준 FK 선언. 인용한 텍스트를 가린 DDL에 맞춰, 키워드가 인용이나 주석 밖에 있을 때만 일치한다.
 * 이름이 없거나 [DRIVER_NAME] 밖인 선언도 순서를 맞추기 위해 찾는다. 대상 컬럼 목록은 생략할 수 있다.
 */
private val FK_DECLARATION = Pattern.compile(
    "(?<![\\p{L}\\p{N}_$])(?:CONSTRAINT(?:\\s*($QUOTED_NAME)\\s*|\\s+($BARE_NAME)\\s+))?FOREIGN\\s+KEY\\s*\\(([^()]*)\\)" +
        "\\s*REFERENCES(?:\\s*($QUOTED_NAME)|\\s+($BARE_NAME))(?:\\s*\\(([^()]*)\\))?",
    Pattern.CASE_INSENSITIVE)

/** SQLite 토크나이저가 토큰 사이의 공백으로 보는 문자. ASCII 밖의 문자는 모두 식별자의 글자다. */
private const val SQLITE_SPACE = " \t\n\r\u000c"

/** 제약 이름으로 싣는 범위 — sqlite-jdbc의 ImportedKeyFinder.FK_NAMED_PATTERN과 같다. 밖이면 이름 없는 FK로 둔다. */
private val DRIVER_NAME = Regex("[A-Za-z_][A-Za-z\\d_]*")

/** Java String.split(",")와 같은 분할(끝의 빈 조각은 버린다). Kotlin split은 빈 조각을 남긴다. */
private val COMMA = Pattern.compile(",")

/** getPrimaryKeys 결과에서 Extractor가 읽는 값 — (KEY_SEQ, COLUMN_NAME) 쌍과 첫 PK_NAME. */
internal class PrimaryKeyRows(val columns: List<Pair<Int, String>>, val name: String?)

/** getImportedKeys 결과 한 행에서 Extractor가 FK를 묶을 때 읽는 값. 이름이 비면 null이다. */
internal data class ImportedKeyRow(
    val name: String?,
    val keySeq: Int,
    val column: String,
    val referencedSchema: String?,
    val referencedTable: String,
    val referencedColumn: String,
)

/** 규칙을 옮긴 번들 드라이버인지 본다. 다른 드라이버의 메타데이터 규칙은 옮기지 않았다. */
internal fun replicatesSqliteDriver(meta: DatabaseMetaData): Boolean =
    meta.driverName == "SQLite JDBC" && meta.driverVersion == REPLICATED_SQLITE_JDBC_VERSION

/** SQLite FK 하나. [referenced]의 빈 문자열은 대상 컬럼을 생략했다는 뜻이다. */
internal class SQLiteForeignKey(
    val id: Int, val name: String?, val table: String, val columns: List<String>, val referenced: List<String>,
)

/** foreign_key_list 한 행. to가 null이면 대상 컬럼을 생략한 참조다. */
private class ForeignKeyPart(val id: Int, val seq: Int, val table: String, val from: String, val to: String?)

/** DDL에 적힌 테이블 수준 FK 하나. [referenced]가 비면 대상 컬럼을 생략한 선언이다. */
private class DeclaredForeignKey(
    val name: String?, val columns: List<String>, val table: String, val referenced: List<String>,
) {
    fun hasColumnsOf(parts: List<ForeignKeyPart>): Boolean =
        parts.map { asciiLower(it.from) } == columns.map(::asciiLower)

    /** 자식 컬럼, 대상 테이블, 대상 컬럼이 모두 같은가. */
    fun describes(parts: List<ForeignKeyPart>): Boolean =
        hasColumnsOf(parts) && asciiLower(parts.first().table) == asciiLower(table) &&
            parts.mapNotNull { it.to }.map(::asciiLower) == referenced.map(::asciiLower)
}

/** PrimaryKeyFinder(table)의 결과. columns가 null이면 드라이버가 PK를 찾지 못한 것이다. */
private class FoundPrimaryKey(val name: String?, val columns: List<String>?)

/**
 * sqlite_schema를 한 번 읽은 이름 재료. 드라이버의 `lower(name) = lower('…')` 전체 훑기를 대신한다.
 * SQLite lower()는 ASCII만 바꾸고, 훑기는 첫 일치 행을 쓰므로 같은 순서로 읽어 처음 본 행만 둔다.
 */
private class SchemaText(
    /** type이 table·view인 첫 행의 DDL. */
    val relations: Map<String, String?>,
) {
    /** DDL이 없는 행이 있으면 드라이버의 PK 조회는 어느 테이블이든 NPE로 끝난다. */
    val complete: Boolean = relations.values.none { it == null }
}

/**
 * SQLite의 PK·FK를 드라이버 메타데이터 없이 읽는다.
 *
 * PK는 catalog·schema 인자가 null인 getPrimaryKeys만 대신한다(3.51.1.0의 getTables가 둘 다 NULL로 준다).
 * 드라이버처럼 스키마를 붙이지 않은 PRAGMA를 보내므로 temp·main·attach 순서로 찾는 것도 같다.
 * PK 조회의 반환이 null이면 드라이버 결과를 정확히 옮길 수 없는 입력(대개 드라이버가 예외를 던진다)이라,
 * 호출자는 드라이버 메타데이터를 그대로 불러 같은 결과(대개 같은 실패)를 남긴다.
 */
internal class SQLiteKeyReader(private val conn: Connection) {
    private val schemaText: SchemaText by lazy { readSchemaText() }

    /** getPrimaryKeys(null, null, table)과 같은 행. */
    fun primaryKeyRows(table: String): PrimaryKeyRows? = declineOnSqlError {
        val found = findPrimaryKey(table) ?: return null
        val columns = found.columns ?: return PrimaryKeyRows(emptyList(), null)
        // 빈 목록이면 드라이버 결과문이 `from ()`로 깨지고, 항이 많으면 UNION 상한에 걸린다.
        if (columns.isEmpty() || columns.size > DRIVER_COMPOUND_TERMS) return null
        // 드라이버는 찾은 컬럼을 결과문에 넣으며 인용 해제를 한 번 더 한다.
        PrimaryKeyRows(columns.mapIndexed { index, column -> index + 1 to unquoteIdentifier(column) }, found.name)
    }

    /** [schema].[table]의 FK를 id 순으로 읽는다. 네이티브 reader·Go 프로브와 같은 사실(id, seq, 생략한 대상)을 쓴다. */
    fun foreignKeys(schema: String, table: String): List<SQLiteForeignKey> {
        val keys = foreignKeyList(schema, table).groupBy { it.id }.toSortedMap()
            .mapValues { (_, parts) -> parts.sortedBy { it.seq } }
        if (keys.isEmpty()) return emptyList()
        val names = foreignKeyNames(schemaText.relations[asciiLower(table)].orEmpty(), keys)
        return keys.map { (id, parts) ->
            SQLiteForeignKey(id, names[id], parts.first().table, parts.map { it.from }, parts.map { it.to.orEmpty() })
        }
    }

    /** PrimaryKeyFinder 생성자. 드라이버가 SQLException을 던지는 입력(공백 이름, 없는 테이블)은 null이다. */
    private fun findPrimaryKey(table: String): FoundPrimaryKey? {
        // 드라이버는 시스템 표에 빈 결과를 주려고 이 두 이름만 대소문자까지 비교해 건너뛴다.
        if (table == "sqlite_schema" || table == "sqlite_master") return FoundPrimaryKey(null, null)
        if (isJavaBlank(table)) return null
        val sql = schemaText.takeIf { it.complete }?.relations?.get(asciiLower(table)) ?: return null
        return declaredPrimaryKey(sql) ?: FoundPrimaryKey(null, tableInfoPrimaryKey(table)?.let { listOf(unquoteIdentifier(it)) })
    }

    /** 정규식으로 PK를 찾지 못하면 드라이버는 table_info에서 pk가 0이 아닌 마지막 컬럼 하나만 쓴다. */
    private fun tableInfoPrimaryKey(table: String): String? = conn.createStatement().use { statement ->
        statement.executeQuery("pragma table_info('${escapeLiteral(table)}');").use { rows ->
            var column: String? = null
            while (rows.next()) if (rows.getInt(6) != 0) column = rows.getString(2)
            column
        }
    }

    private fun foreignKeyList(schema: String, table: String): List<ForeignKeyPart> = conn.createStatement().use { statement ->
        statement.executeQuery("PRAGMA ${quoted(schema)}.foreign_key_list(${quoted(table)})").use { rows ->
            buildList {
                while (rows.next()) {
                    add(ForeignKeyPart(rows.getInt(1), rows.getInt(2), rows.getString(3), rows.getString(4), rows.getString(5)))
                }
            }
        }
    }

    /** sqlite_schema를 드라이버의 훑기와 같은 순서로 한 번 읽는다. */
    private fun readSchemaText(): SchemaText {
        val relations = HashMap<String, String?>()
        conn.createStatement().use { statement ->
            statement.executeQuery("SELECT type, name, sql FROM sqlite_schema").use { rows ->
                while (rows.next()) {
                    val key = asciiLower(rows.getString(2) ?: continue)
                    if (rows.getString(1) in RELATION_TYPES && !relations.containsKey(key)) relations[key] = rows.getString(3)
                }
            }
        }
        return SchemaText(relations)
    }
}

/** PrimaryKeyFinder가 찾는 sqlite_schema type(`type in ('table', 'view')`). */
private val RELATION_TYPES = setOf("table", "view")

/** 옮긴 경로의 SQLite 오류는 드라이버 경로가 같은 조회를 다시 해 자기 문구로 남기게 한다(null로 넘긴다). */
private inline fun <T> declineOnSqlError(block: () -> T?): T? =
    try {
        block()
    } catch (error: SQLException) {
        null
    }

/** 드라이버의 PK 정규식 두 개 — 이름 있는 PK를 먼저 찾는다. */
private fun declaredPrimaryKey(sql: String): FoundPrimaryKey? {
    val named = PK_NAMED.matcher(sql)
    // 드라이버는 escape한 이름을 인용 해제해 문자열 리터럴로 되돌린다. 값은 원문을 인용 해제한 것과 같다.
    if (named.find()) return FoundPrimaryKey(unquoteIdentifier(named.group(1)), splitColumns(named.group(2)))
    val unnamed = PK_UNNAMED.matcher(sql)
    return if (unnamed.find()) FoundPrimaryKey(null, splitColumns(unnamed.group(1))) else null
}

/**
 * DDL의 FK 이름을 foreign_key_list의 id에 붙인다. id는 마지막 선언이 0이라 선언 순서는 id의 역순이다.
 *
 * 순번만 맞추면 읽지 못한 선언 하나로 이름이 옆 FK로 밀리고, 자식 컬럼만 맞추면 같은 컬럼을 쓰는 다른 FK가
 * 이름을 가져간다. 자식 컬럼·대상 테이블·대상 컬럼이 같은 FK에 붙이고, 셋이 모두 같은 FK끼리는 이름 없는
 * 선언도 제 순서의 id를 차지하게 한다.
 */
private fun foreignKeyNames(sql: String, keys: Map<Int, List<ForeignKeyPart>>): Map<Int, String> {
    val open = keys.entries.sortedByDescending { it.key }.toMutableList()
    val names = HashMap<Int, String>()
    val unplaced = mutableListOf<DeclaredForeignKey>()
    for (declared in declaredForeignKeys(sql)) {
        val owner = open.firstOrNull { (_, parts) -> declared.describes(parts) }
        if (owner == null) {
            unplaced += declared
            continue
        }
        open.remove(owner)
        // 같은 이름을 두 번 쓴 스키마도 있다. 이름이 겹친 제약은 서로를 덮으므로 처음 하나만 이름을 갖는다.
        if (declared.name != null && declared.name !in names.values) names[owner.key] = declared.name
    }
    // 대상 이름을 다르게 읽은 선언(겹따옴표가 든 이름 등)은 자식 컬럼이 같은 FK가 하나뿐일 때만 잇는다.
    for (declared in unplaced) {
        val name = declared.name?.takeIf { it !in names.values } ?: continue
        val owner = open.singleOrNull { (_, parts) -> declared.hasColumnsOf(parts) } ?: continue
        open.remove(owner)
        names[owner.key] = name
    }
    return names
}

private fun declaredForeignKeys(sql: String): List<DeclaredForeignKey> = buildList {
    val ddl = ScannedDdl(sql)
    val matcher = FK_DECLARATION.matcher(ddl.masked)
    fun name(quoted: Int, bare: Int): String? {
        val group = if (matcher.start(quoted) >= 0) quoted else bare
        return if (matcher.start(group) < 0) null else ddl.name(matcher.start(group), matcher.end(group))
    }
    while (matcher.find()) {
        add(DeclaredForeignKey(
            name(1, 2)?.takeIf { DRIVER_NAME.matches(it) && !ddl.usesOtherQuote(matcher.start(1)) },
            ddl.names(matcher.start(3), matcher.end(3)),
            name(4, 5).orEmpty(),
            if (matcher.start(6) < 0) emptyList() else ddl.names(matcher.start(6), matcher.end(6)),
        ))
    }
}

/**
 * 토큰 경계를 찾은 DDL. 주석은 빈칸으로 바꾼다 — 주석 속 선언은 FK가 아니고, 토큰 사이의 주석은 선언을 끊지 않는다.
 *
 * `CONSTRAINT "ghost FOREIGN KEY(x) REFERENCES p(a)" CHECK(x>0)`처럼 문자열과 인용 이름에도 키워드·괄호·쉼표가
 * 들어간다. 그 글자를 선언으로 읽으면 진짜 선언의 FK를 차지하므로, 자리가 같은 [masked]에서만 구문을 찾는다.
 */
private class ScannedDdl(sql: String) {
    private val text: String

    /** 인용한 구간의 모든 글자를 여는 따옴표로 바꾼 [text]. 두 겹 따옴표(`""`)로 이어진 이름도 한 덩어리가 된다. */
    val masked: String

    init {
        val plain = StringBuilder(sql.length)
        val mask = StringBuilder(sql.length)
        var index = 0
        while (index < sql.length) {
            val char = sql[index]
            val end = when {
                sql.startsWith("--", index) -> sql.indexOf('\n', index)
                sql.startsWith("/*", index) -> sql.indexOf("*/", index + 2).let { if (it < 0) it else it + 2 }
                char in "'\"`" -> sql.indexOf(char, index + 1).let { if (it < 0) it else it + 1 }
                char == '[' -> sql.indexOf(']', index).let { if (it < 0) it else it + 1 }
                else -> index + 1
            }.let { if (it < 0) sql.length else it }
            if (end - index > 1 && char in "-/") {
                plain.append(' ')
                mask.append(' ')
            } else {
                plain.append(sql, index, end)
                if (char in "'\"`[") repeat(end - index) { mask.append(char) } else mask.append(char)
            }
            index = end
        }
        text = plain.toString()
        masked = mask.toString()
    }

    /**
     * 원문 구간의 이름 하나. SQLite처럼 인용을 벗기고 두 겹 따옴표를 하나로 읽는다.
     *
     * U+2003 같은 Unicode 공백은 SQLite에서 이름의 글자라 남긴다. 떼면 PRAGMA의 컬럼과 맞지 않아 FK 이름을 잃는다.
     */
    fun name(start: Int, end: Int): String {
        val token = text.substring(start, end).trim { it in SQLITE_SPACE }
        val quote = token.firstOrNull() ?: return token
        val close = if (quote == '[') ']' else quote
        if (quote !in "'\"`[" || token.length < 2 || token.last() != close) return token
        val inner = token.substring(1, token.length - 1)
        return if (quote == '[') inner else inner.replace("$quote$quote", "$quote")
    }

    /** [start]의 이름이 드라이버가 읽지 않는 따옴표(백틱, 대괄호, 작은따옴표)로 시작하는가. 음수면 인용하지 않은 이름이다. */
    fun usesOtherQuote(start: Int): Boolean = start >= 0 && masked[start] != '"'

    /** 괄호 안 이름 목록. 인용한 이름 속의 쉼표는 구분자가 아니다. */
    fun names(start: Int, end: Int): List<String> = buildList {
        var from = start
        for (index in start..end) {
            if (index == end || masked[index] == ',') {
                add(name(from, index))
                from = index + 1
            }
        }
    }
}

/**
 * 이름 없는 FK의 이름을 정한다. [preferred]는 수집기 셋이 함께 쓰는 `{table}_fk_{n}`이다.
 *
 * DDL이 이미 그 이름을 다른 제약에 붙였으면 두 제약의 식별자가 같아져 한쪽의 변경이 비교에서 사라진다. 그때만
 * 어느 이름과도 겹치지 않는 번호로 옮긴다. 겹치지 않는 FK가 먼저 제 이름을 가지므로 옮긴 이름도 안정적이다.
 */
internal fun syntheticForeignKeyNames(table: String, preferred: List<Int>, declared: Set<String>): Map<Int, String> {
    val names = preferred.associateWith { "${table}_fk_$it" }
    val taken = (declared + names.values).toMutableSet()
    var next = (preferred.maxOrNull() ?: -1) + 1
    return names.mapValues { (_, name) ->
        if (name !in declared) return@mapValues name
        while (!taken.add("${table}_fk_$next")) next++
        "${table}_fk_$next"
    }
}

/** 드라이버의 `group.split(",")` 뒤 컬럼마다 인용 해제. COLLATE·DESC 같은 꼬리도 이름에 남는다. */
private fun splitColumns(text: String): List<String> = COMMA.split(text).map(::unquoteIdentifier)

/** 드라이버의 unquoteIdentifier — Java trim(U+0020 이하 제거) 뒤 한 겹의 "", ``, []를 벗긴다. */
private fun unquoteIdentifier(name: String): String {
    val trimmed = name.trim { it <= ' ' }
    if (trimmed.length <= 2) return trimmed
    val first = trimmed.first()
    val last = trimmed.last()
    val quoted = (first == '`' && last == '`') || (first == '"' && last == '"') || (first == '[' && last == ']')
    return if (quoted) trimmed.substring(1, trimmed.length - 1) else trimmed
}

/** Java `name.trim().length() == 0`과 같은 판정 — 드라이버가 "Invalid table name"으로 거부한다. */
private fun isJavaBlank(name: String): Boolean = name.all { it <= ' ' }

/** SQLite lower()와 같은 소문자화 — ASCII A-Z만 바꾼다(번들 SQLite에는 ICU가 없다). */
private fun asciiLower(value: String): String =
    buildString(value.length) { for (char in value) append(if (char in 'A'..'Z') char + ('a' - 'A') else char) }

/** 드라이버의 escape — 작은따옴표만 두 겹으로 만든다. */
private fun escapeLiteral(value: String): String = value.replace("'", "''")

/** SQL 식별자로 인용한다. */
private fun quoted(name: String): String = "\"" + name.replace("\"", "\"\"") + "\""
