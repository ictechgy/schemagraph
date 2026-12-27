// SQLite 수확기 — database/sql의 표준 인터페이스만 사용해 카탈로그 원문을
// 옮긴다. 파싱과 그래프 의미론은 엔진의 책임이므로 이 파일은 PRAGMA와
// sqlite_master가 돌려준 값만 document로 조립한다.

package main

import (
	"database/sql"
	"errors"
	"fmt"
	"sort"
	"strconv"
	"strings"

	sqlite3 "modernc.org/sqlite/lib"
)

type sqliteObject struct {
	name string
	kind string
	body *string
}

// extractSQLite — SQLite의 attached database마다 하나의 document schema를
// 만든다. temp는 연결 세션에만 존재하므로 네이티브 reader와 같이 건너뛴다.
func (h *harvester) extractSQLite() CatalogDocument {
	schemas := h.sqliteSchemas()
	doc := CatalogDocument{
		Version: documentVersion, Dialect: "sqlite", Reader: "probe-go",
		Schemas: []SchemaDoc{}, Limitations: []string{},
	}
	for _, schema := range schemas {
		doc.Schemas = append(doc.Schemas, h.sqliteSchema(schema))
	}
	sort.Slice(doc.Schemas, func(i, j int) bool { return doc.Schemas[i].Name < doc.Schemas[j].Name })
	doc.Limitations = append(doc.Limitations, h.limitations...)
	return doc
}

// unreadableDatabase — SQLite 파일 자체를 읽을 수 없는 오류면 failure에 남기고 true를 돌려준다. 이런 파일에서는
// 뒤 질의도 모두 실패하는데, limitation으로만 남기면 빈 문서가 종료 코드 0으로 나와 스키마가 모두 삭제된 것처럼
// 비교된다. 객체 목록(database_list, sqlite_master)은 하나라도 못 읽으면 무엇이 빠졌는지 알 수 없으므로 오류
// 종류와 관계없이 끝낸다. 뷰 하나의 PRAGMA 실패 같은 나머지 오류는 그 객체의 limitation으로 남는다.
func (h *harvester) unreadableDatabase(label string, err error) bool {
	if err == nil || h.dialect != "sqlite" {
		return false
	}
	if !sqliteRequiredLabels[label] && !sqliteFileError(err) {
		return false
	}
	h.catalogIncomplete = true
	h.failure = fmt.Errorf("%s could not be read: %w; check that the file is an intact SQLite database and is not locked", label, err)
	return true
}

// 객체 목록을 읽는 조회의 이름표다.
const (
	sqliteSchemasLabel  = "sqlite schemas"
	sqliteObjectsLabel  = "sqlite objects"
	sqliteTriggersLabel = "sqlite triggers"
)

var sqliteRequiredLabels = map[string]bool{sqliteSchemasLabel: true, sqliteObjectsLabel: true, sqliteTriggersLabel: true}

// sqliteFileError — 질의가 아니라 파일의 문제인 오류인지 본다. 확장 코드는 아래 8비트가 기본 코드다.
func sqliteFileError(err error) bool {
	var coded interface{ Code() int }
	if !errors.As(err, &coded) {
		return false
	}
	switch coded.Code() & 0xff {
	case sqlite3.SQLITE_BUSY, sqlite3.SQLITE_LOCKED, sqlite3.SQLITE_IOERR, sqlite3.SQLITE_CORRUPT, sqlite3.SQLITE_NOTADB:
		return true
	}
	return false
}

func (h *harvester) sqliteSchema(schema string) SchemaDoc {
	objects := h.sqliteObjects(schema)
	sd := SchemaDoc{Name: schema, Objects: []ObjectDoc{}, Routines: []RoutineDoc{}}
	for _, raw := range objects {
		columns := h.sqliteColumns(schema, raw.name)
		constraints := h.sqliteConstraints(schema, raw.name)
		indexes := h.sqliteIndexes(schema, raw.name)
		obj := ObjectDoc{
			Name: raw.name, Kind: raw.kind, Columns: columns,
			Constraints: constraints, Indexes: indexes, Triggers: []TriggerDoc{},
			Body: raw.body,
		}
		for i := range obj.Columns {
			obj.Columns[i].PkPosition = sqlitePrimaryPosition(obj.Columns[i])
		}
		sd.Objects = append(sd.Objects, obj)
	}
	h.sqliteTriggers(schema, sd.Objects)
	sort.Slice(sd.Objects, func(i, j int) bool { return sd.Objects[i].Name < sd.Objects[j].Name })
	return sd
}

func (h *harvester) streamSQLite(stream *ndjsonStreamWriter) error {
	for _, schema := range h.sqliteSchemas() {
		if err := stream.schema(h.sqliteSchema(schema)); err != nil {
			return err
		}
		if err := h.streamDependencies(stream, schema); err != nil {
			return err
		}
	}
	return nil
}

// sqliteSchemas — database_list의 attached 순서를 정렬해 결과를 결정적으로 만든다.
// 요청한 이름이 attached 목록에 없으면(--schema 오타 포함) 미완전으로 신고한다.
func (h *harvester) sqliteSchemas() []string {
	set := map[string]bool{}
	h.bestEffort(sqliteSchemasLabel, "PRAGMA database_list", func(rows *sql.Rows) error {
		v, err := sqliteRow(rows)
		if err != nil {
			return err
		}
		name := sqliteString(v, "name")
		if name != "temp" && (len(h.schemaFilter) == 0 || h.schemaFilter[name]) {
			set[name] = true
		}
		return nil
	})
	out := make([]string, 0, len(set))
	for name := range set {
		out = append(out, name)
	}
	sort.Strings(out)
	h.checkRequestedSchemas(out)
	return out
}

// sqliteObjects — sqlite_master의 table/view만 객체 정점으로 만든다. 인덱스와
// trigger는 각각 PRAGMA와 객체 연결 단계에서 수확한다.
func (h *harvester) sqliteObjects(schema string) []sqliteObject {
	objects := []sqliteObject{}
	inlineConstraints := false
	// SQLite가 예약한 `sqlite_` 접두(ASCII 대소문자 무시)만 내부 객체다. LIKE의 `_`는
	// 한 글자 와일드카드라 `sqlitex_users` 같은 사용자 객체까지 걸러서 직접 비교한다.
	query := fmt.Sprintf(`SELECT name, type, sql, tbl_name FROM %s.sqlite_master
                         WHERE %s ORDER BY name`, sqliteQuoteIdent(schema), sqliteUserObjectPredicate)
	h.bestEffort(sqliteObjectsLabel, query, func(rows *sql.Rows) error {
		v, err := sqliteRow(rows)
		if err != nil {
			return err
		}
		name, kind := sqliteString(v, "name"), sqliteString(v, "type")
		body := sqliteStringPtr(v, "sql")
		// 제약은 테이블 DDL에만 있다. 부분 문자열(`checksum`)이 아니라 키워드 토큰만 센다.
		if kind == "table" && body != nil && sqliteDeclaresInlineConstraint(*body) {
			inlineConstraints = true
		}
		switch kind {
		case "table", "view":
			objects = append(objects, sqliteObject{
				name: name, kind: kind, body: body,
			})
		}
		return nil
	})
	// 인라인 제약 미수집은 관계·컬럼 가시성과 무관해 카탈로그 완전성을 낮추지 않는다.
	if inlineConstraints {
		h.limitations = append(h.limitations,
			"inline UNIQUE/CHECK constraints are not exposed by the catalog; inline DDL constraint parsing is unsupported")
	}
	sort.Slice(objects, func(i, j int) bool { return objects[i].name < objects[j].name })
	return objects
}

// sqliteColumns — table_xinfo는 generated/hidden 컬럼도 포함하므로 ordinary
// table_info보다 네이티브 reader의 컬럼 집합과 맞는다.
func (h *harvester) sqliteColumns(schema, table string) []ColumnDoc {
	columns := []ColumnDoc{}
	initialLimitations := len(h.limitations)
	query := fmt.Sprintf("PRAGMA %s.table_xinfo(%s)", sqliteQuoteIdent(schema), sqliteQuoteIdent(table))
	h.bestEffort(sqliteObjectLabel(schema, table, "sqlite columns"), query, func(rows *sql.Rows) error {
		v, err := sqliteRow(rows)
		if err != nil {
			return err
		}
		pk := sqliteInt(v, "pk")
		columns = append(columns, ColumnDoc{
			Name: sqliteString(v, "name"), DataType: sqliteString(v, "type"),
			Nullable: sqliteInt(v, "notnull") == 0,
			Default:  sqliteStringPtr(v, "dflt_value"), Ordinal: len(columns) + 1,
			PkPosition: int(pk),
		})
		return nil
	})
	// rowid 별칭은 PK 인덱스가 없다. INTEGER PRIMARY KEY DESC와 복합 키는
	// 인덱스를 가지며, STRICT/WITHOUT ROWID의 NOT NULL은 xinfo에서 온다.
	hasPKIndex := false
	query = fmt.Sprintf("PRAGMA %s.index_list(%s)", sqliteQuoteIdent(schema), sqliteQuoteIdent(table))
	h.bestEffort(sqliteObjectLabel(schema, table, "sqlite primary key index"), query, func(rows *sql.Rows) error {
		v, err := sqliteRow(rows)
		if err != nil {
			return err
		}
		hasPKIndex = hasPKIndex || sqliteString(v, "origin") == "pk"
		return nil
	})
	pkCount := 0
	for _, column := range columns {
		if column.PkPosition > 0 {
			pkCount++
		}
	}
	for i := range columns {
		if len(h.limitations) == initialLimitations && columns[i].PkPosition > 0 && pkCount == 1 && !hasPKIndex && strings.EqualFold(columns[i].DataType, "INTEGER") {
			columns[i].Nullable = false
		}
	}
	return columns
}

// sqliteConstraints — foreign_key_list의 id로 다중 컬럼 FK를 묶고,
// table_xinfo의 pk 위치로 SQLite가 이름을 주지 않는 PK를 복원한다.
func (h *harvester) sqliteConstraints(schema, table string) []ConstraintDoc {
	type fkPart struct {
		seq  int
		from string
		to   string
	}
	groups := map[int][]fkPart{}
	targets := map[int]string{}
	query := fmt.Sprintf("PRAGMA %s.foreign_key_list(%s)", sqliteQuoteIdent(schema), sqliteQuoteIdent(table))
	h.bestEffort(sqliteObjectLabel(schema, table, "sqlite foreign keys"), query, func(rows *sql.Rows) error {
		v, err := sqliteRow(rows)
		if err != nil {
			return err
		}
		id := int(sqliteInt(v, "id"))
		targets[id] = sqliteString(v, "table")
		groups[id] = append(groups[id], fkPart{
			seq: int(sqliteInt(v, "seq")), from: sqliteString(v, "from"), to: sqliteString(v, "to"),
		})
		return nil
	})
	constraints := []ConstraintDoc{}
	ids := make([]int, 0, len(groups))
	for id := range groups {
		ids = append(ids, id)
	}
	sort.Ints(ids)
	for _, id := range ids {
		parts := groups[id]
		sort.Slice(parts, func(i, j int) bool { return parts[i].seq < parts[j].seq })
		columns, referenced := []string{}, []string{}
		for _, part := range parts {
			columns = append(columns, part.from)
			referenced = append(referenced, part.to)
		}
		constraints = append(constraints, ConstraintDoc{
			Name: fmt.Sprintf("%s_fk_%d", table, id), Kind: "fk", Columns: columns,
			Referenced: &ReferencedDoc{Table: targets[id], Columns: referenced},
		})
	}

	pkColumns := []ColumnDoc{}
	for _, column := range h.sqliteColumns(schema, table) {
		if column.PkPosition > 0 {
			pkColumns = append(pkColumns, column)
		}
	}
	sort.Slice(pkColumns, func(i, j int) bool { return pkColumns[i].PkPosition < pkColumns[j].PkPosition })
	if len(pkColumns) > 0 {
		columns := make([]string, 0, len(pkColumns))
		for _, column := range pkColumns {
			columns = append(columns, column.Name)
		}
		constraints = append(constraints, ConstraintDoc{
			Name: table + "_pk", Kind: "pk", Columns: columns,
		})
	}
	sort.Slice(constraints, func(i, j int) bool { return constraints[i].Name < constraints[j].Name })
	return constraints
}

// sqliteIndexes — index_xinfo의 rowid/표현식 항목(cid < 0)은 컬럼 이름이
// 없으므로 정점은 보존하되 컬럼 목록에서는 제외한다.
func (h *harvester) sqliteIndexes(schema, table string) []IndexDoc {
	type indexRow struct {
		name    string
		unique  bool
		partial bool
	}
	indexes := []indexRow{}
	listQuery := fmt.Sprintf("PRAGMA %s.index_list(%s)", sqliteQuoteIdent(schema), sqliteQuoteIdent(table))
	h.bestEffort(sqliteObjectLabel(schema, table, "sqlite indexes"), listQuery, func(rows *sql.Rows) error {
		v, err := sqliteRow(rows)
		if err != nil {
			return err
		}
		name := sqliteString(v, "name")
		if name != "" {
			indexes = append(indexes, indexRow{name: name, unique: sqliteInt(v, "unique") == 1, partial: sqliteInt(v, "partial") == 1})
		}
		return nil
	})
	out := make([]IndexDoc, 0, len(indexes))
	for _, index := range indexes {
		columns := []string{}
		complete := true
		notesBefore := len(h.limitations)
		query := fmt.Sprintf("PRAGMA %s.index_xinfo(%s)", sqliteQuoteIdent(schema), sqliteQuoteIdent(index.name))
		h.bestEffort(sqliteObjectLabel(schema, index.name, "sqlite index columns"), query, func(rows *sql.Rows) error {
			v, err := sqliteRow(rows)
			if err != nil {
				return err
			}
			if sqliteInt(v, "key") == 0 {
				return nil
			}
			if sqliteInt(v, "cid") >= 0 && sqliteString(v, "name") != "" {
				if name := sqliteString(v, "name"); name != "" {
					columns = append(columns, name)
				}
			} else {
				complete = false
			}
			return nil
		})
		out = append(out, IndexDoc{Name: index.name, Unique: index.unique, Columns: columns, DefinitionComplete: boolValue(complete && len(columns) > 0 && len(h.limitations) == notesBefore), HasPredicate: boolValue(index.partial)})
	}
	sort.Slice(out, func(i, j int) bool { return out[i].Name < out[j].Name })
	return out
}

// sqliteTriggers — master 행은 trigger의 tbl_name만 주므로 이미 수확한
// 객체에 이름으로 귀속한다. 대상이 없으면 유령 정점을 만들지 않고 limitation만 남긴다.
func (h *harvester) sqliteTriggers(schema string, objects []ObjectDoc) {
	// tbl_name은 DDL 철자 그대로다. SQLite 식별자는 ASCII 대소문자를 구분하지 않고,
	// 한 스키마에 대소문자만 다른 두 테이블은 있을 수 없어 접은 이름으로 귀속한다.
	byName := map[string]*ObjectDoc{}
	for i := range objects {
		byName[sqliteFoldName(objects[i].Name)] = &objects[i]
	}
	query := fmt.Sprintf(`SELECT name, tbl_name, sql FROM %s.sqlite_master
                         WHERE type = 'trigger' AND %s ORDER BY name`, sqliteQuoteIdent(schema), sqliteUserObjectPredicate)
	h.bestEffort(sqliteTriggersLabel, query, func(rows *sql.Rows) error {
		v, err := sqliteRow(rows)
		if err != nil {
			return err
		}
		table := sqliteString(v, "tbl_name")
		obj := byName[sqliteFoldName(table)]
		if obj == nil {
			h.catalogIncomplete = true
			h.limitations = append(h.limitations, fmt.Sprintf("trigger %s.%s targets %s, which is missing from the scanned catalog", schema, sqliteString(v, "name"), table))
			return nil
		}
		obj.Triggers = append(obj.Triggers, TriggerDoc{Name: sqliteString(v, "name"), Body: sqliteStringPtr(v, "sql")})
		return nil
	})
	for _, obj := range objects {
		sort.Slice(obj.Triggers, func(i, j int) bool { return obj.Triggers[i].Name < obj.Triggers[j].Name })
	}
}

// sqliteObjectLabel — 객체 하나에 대한 PRAGMA 실패 문구의 머리다. 객체 이름이 없으면
// 같은 SQLite 메시지로 실패한 뷰 여러 개가 한 문구로 합쳐져(limitations는 중복을 뺀다)
// 어느 객체가 몇 개 빠졌는지 알 수 없다. JDBC 프로브의 `schema.object: …`와 같은 모양이다.
// 이름은 DB가 정한 임의의 문자열이라 제어문자를 이스케이프한다.
func sqliteObjectLabel(schema, object, label string) string {
	return fmt.Sprintf("%s.%s: %s", printableText(schema), printableText(object), label)
}

// sqliteQuoteIdent는 PRAGMA에도 사용할 수 있는 SQLite 식별자 인용이다.
// 입력을 SQL 조각으로 취급하지 않고 큰따옴표를 두 배로 만들어 주입을 막는다.
func sqliteQuoteIdent(name string) string {
	return `"` + strings.ReplaceAll(name, `"`, `""`) + `"`
}

// sqliteRow는 PRAGMA 버전별 추가 컬럼을 허용하기 위해 열 이름으로 한 행을
// 읽는다. database/sql.Rows는 반드시 이 함수가 끝난 뒤 닫히므로 단일 연결
// 풀에서도 다음 메타데이터 질의가 기다리지 않는다.
func sqliteRow(rows *sql.Rows) (map[string]any, error) {
	columns, err := rows.Columns()
	if err != nil {
		return nil, err
	}
	values := make([]any, len(columns))
	dest := make([]any, len(columns))
	for i := range values {
		dest[i] = &values[i]
	}
	if err := rows.Scan(dest...); err != nil {
		return nil, err
	}
	row := make(map[string]any, len(columns))
	for i, name := range columns {
		row[name] = values[i]
	}
	return row, nil
}

func sqliteValue(row map[string]any, name string) any {
	if value, ok := row[name]; ok {
		return value
	}
	for key, value := range row {
		if strings.EqualFold(key, name) {
			return value
		}
	}
	return nil
}

func sqliteString(row map[string]any, name string) string {
	switch value := sqliteValue(row, name).(type) {
	case string:
		return value
	case []byte:
		return string(value)
	default:
		return ""
	}
}

func sqliteStringPtr(row map[string]any, name string) *string {
	if sqliteValue(row, name) == nil {
		return nil
	}
	value := sqliteString(row, name)
	return &value
}

func sqliteInt(row map[string]any, name string) int64 {
	switch value := sqliteValue(row, name).(type) {
	case int64:
		return value
	case int:
		return int64(value)
	case int32:
		return int64(value)
	case uint64:
		return int64(value)
	case []byte:
		parsed, _ := strconv.ParseInt(string(value), 10, 64)
		return parsed
	case string:
		parsed, _ := strconv.ParseInt(value, 10, 64)
		return parsed
	default:
		return 0
	}
}

func sqlitePrimaryPosition(column ColumnDoc) int {
	return column.PkPosition
}

// sqliteUserObjectPredicate는 sqlite_master에서 예약 객체가 아닌 행만 고르는 조건이다.
// 접두 일곱 글자를 ASCII 소문자로 접어 비교하므로 LIKE 와일드카드·PRAGMA
// case_sensitive_like 설정에 흔들리지 않는다.
const sqliteUserObjectPredicate = "lower(substr(name, 1, 7)) <> 'sqlite_'"

// sqliteFoldName은 SQLite의 식별자 비교 규칙(ASCII 대소문자만 무시)으로 이름을 접는다.
func sqliteFoldName(name string) string {
	return strings.Map(func(r rune) rune {
		if r >= 'A' && r <= 'Z' {
			return r + ('a' - 'A')
		}
		return r
	}, name)
}

// sqliteDeclaresInlineConstraint는 DDL에 UNIQUE나 CHECK 키워드 토큰이 있는지 본다.
// 문자열 리터럴, 인용 식별자(큰따옴표·백틱·대괄호), 주석 안의 글자는 키워드가 아니다.
// 키워드처럼 보이면 세는 쪽으로 보수성을 유지한다.
func sqliteDeclaresInlineConstraint(ddl string) bool {
	for _, word := range sqliteDDLWords(ddl) {
		if strings.EqualFold(word, "unique") || strings.EqualFold(word, "check") {
			return true
		}
	}
	return false
}

// sqliteDDLWords는 인용과 주석을 건너뛴 맨 단어([A-Za-z0-9_$]와 비ASCII 바이트)를 돌려준다.
func sqliteDDLWords(sql string) []string {
	words := []string{}
	for i := 0; i < len(sql); {
		switch c := sql[i]; {
		case c == '\'' || c == '"' || c == '`':
			i = sqliteSkipQuoted(sql, i, c)
		case c == '[':
			i = sqliteSkipQuoted(sql, i, ']')
		case c == '-' && i+1 < len(sql) && sql[i+1] == '-':
			if end := strings.IndexByte(sql[i:], '\n'); end >= 0 {
				i += end
			} else {
				i = len(sql)
			}
		case c == '/' && i+1 < len(sql) && sql[i+1] == '*':
			if end := strings.Index(sql[i+2:], "*/"); end >= 0 {
				i += end + 4
			} else {
				i = len(sql)
			}
		case sqliteWordByte(c):
			start := i
			for i < len(sql) && sqliteWordByte(sql[i]) {
				i++
			}
			words = append(words, sql[start:i])
		default:
			i++
		}
	}
	return words
}

// sqliteWordByte는 맨 단어를 이루는 바이트다. 비ASCII 바이트도 이름의 일부로 본다.
func sqliteWordByte(c byte) bool {
	return c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' || c == '_' || c == '$' || c >= 0x80
}

// sqliteSkipQuoted는 start의 여는 인용부터 close까지 건너뛴다. 닫는 문자를 두 번
// 쓰면 이스케이프다(대괄호 제외). 닫히지 않으면 끝까지 소비한다.
func sqliteSkipQuoted(sql string, start int, close byte) int {
	for i := start + 1; i < len(sql); i++ {
		if sql[i] != close {
			continue
		}
		if close != ']' && i+1 < len(sql) && sql[i+1] == close {
			i++
			continue
		}
		return i + 1
	}
	return len(sql)
}
