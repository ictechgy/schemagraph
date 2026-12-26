package main

import (
	"database/sql"
	"fmt"
	"strings"
)

// extractMySQL — MySQL/MariaDB information_schema를 읽어 원문 catalog
// document를 만든다. MariaDB의 SEQUENCE와 MySQL의 functional index처럼
// 방언별로 노출되는 항목도 가능한 한 같은 wire 계약으로 보존한다.
func (h *harvester) extractMySQL() CatalogDocument {
	schemas := h.mysqlSchemas()
	doc := CatalogDocument{
		Version: documentVersion, Dialect: "mysql", Reader: "probe-go",
		Schemas: []SchemaDoc{}, Limitations: []string{},
	}
	for _, schema := range schemas {
		doc.Schemas = append(doc.Schemas, h.mysqlSchema(schema))
	}
	doc.Limitations = append([]string{}, h.limitations...)
	return doc
}

func (h *harvester) mysqlSchema(schema string) SchemaDoc {
	objects := h.mysqlObjects(schema)
	h.mysqlRelationDetails(schema, objects)
	h.mysqlObjectUsage(schema, objects)
	sd := SchemaDoc{Name: schema, Objects: objects, Routines: h.mysqlRoutines(schema)}
	normalizeSchema(&sd)
	return sd
}

func (h *harvester) streamMySQL(stream *ndjsonStreamWriter) error {
	for _, schema := range h.mysqlSchemas() {
		if err := stream.schema(h.mysqlSchema(schema)); err != nil {
			return err
		}
		if err := h.streamDependencies(stream, schema); err != nil {
			return err
		}
	}
	return nil
}

// mysqlSchemaAllowed — information_schema의 시스템 schema는 기본 수확에서
// 제외하지만 명시된 schemaFilter는 그대로 존중한다. Oracle 전용 대문자
// systemSchemas 목록을 재사용하지 않는 이유는 MySQL 이름이 대소문자와
// 설치 설정에 따라 달라질 수 있기 때문이다.
func (h *harvester) mysqlSchemaAllowed(schema string) bool {
	if len(h.schemaFilter) > 0 {
		return h.schemaFilter[schema]
	}
	switch schema {
	case "mysql", "sys", "information_schema", "performance_schema":
		return false
	default:
		return true
	}
}

// mysqlSchemas — 목록을 끝까지 읽지 못하면 스키마가 빠졌을 수 있으므로 미완전으로 표시한다.
// 실패 처리와 요청 스키마 대조는 postgresSchemas와 같다.
func (h *harvester) mysqlSchemas() []string {
	rows, err := h.db.Query(`SELECT CAST(schema_name AS CHAR) FROM information_schema.schemata ORDER BY schema_name`)
	if err != nil {
		h.markIncomplete(fmt.Sprintf("schemas unavailable — %s", oneLine(err.Error())))
		return []string{}
	}
	defer rows.Close()
	var out []string
	for rows.Next() {
		var schema string
		if err := rows.Scan(&schema); err != nil {
			h.markIncomplete(fmt.Sprintf("schema row read failed — %s", oneLine(err.Error())))
			break
		}
		if h.mysqlSchemaAllowed(schema) {
			out = append(out, schema)
		}
	}
	if err := rows.Err(); err != nil {
		h.markIncomplete(fmt.Sprintf("schemas unavailable — %s", oneLine(err.Error())))
	}
	h.checkRequestedSchemas(out)
	return out
}

func (h *harvester) mysqlObjects(schema string) []ObjectDoc {
	objects := []ObjectDoc{}
	h.mysqlRows("objects", `
		SELECT CAST(table_name AS CHAR), CAST(table_type AS CHAR)
		FROM information_schema.tables WHERE table_schema = ? ORDER BY table_name`, []any{schema}, func(rows *sql.Rows) error {
		var name, rawKind string
		if err := rows.Scan(&name, &rawKind); err != nil {
			return err
		}
		kind := rawKind
		switch rawKind {
		case "BASE TABLE", "SYSTEM VERSIONED":
			kind = "table"
		case "VIEW":
			kind = "view"
		case "SEQUENCE":
			kind = "sequence"
		}
		objects = append(objects, newObject(name, kind))
		return nil
	})

	positions := objectPositions(objects)
	h.mysqlRows("views", `
		SELECT CAST(table_name AS CHAR), CAST(view_definition AS CHAR)
		FROM information_schema.views WHERE table_schema = ?`, []any{schema}, func(rows *sql.Rows) error {
		var name string
		var body sql.NullString
		if err := rows.Scan(&name, &body); err != nil {
			return err
		}
		for _, i := range positions[name] {
			objects[i].Body = ns(body)
		}
		return nil
	})
	return objects
}

// objectPositions는 이름마다 objects 안의 위치를 모은다. 뷰 본문·사용 통계 행을 이름으로 귀속할
// 때 행마다 objects 전체를 훑으면 스키마마다 O(행 수 × 객체 수)가 된다. 같은 이름이 여러 번 있으면
// 예전 선형 탐색처럼 그 모두에 귀속하도록 위치를 전부 담는다.
func objectPositions(objects []ObjectDoc) map[string][]int {
	positions := make(map[string][]int, len(objects))
	for i := range objects {
		positions[objects[i].Name] = append(positions[objects[i].Name], i)
	}
	return positions
}

// indexPosition은 objects[object].Indexes[index]를 가리킨다.
type indexPosition struct{ object, index int }

// indexPositions는 "테이블\x00인덱스" 키마다 인덱스 위치를 모은다. MySQL 식별자에는 NUL이 없어
// 두 이름의 경계가 섞이지 않는다(postgresObjectUsage의 인덱스 키와 같은 규칙).
func indexPositions(objects []ObjectDoc) map[string][]indexPosition {
	positions := map[string][]indexPosition{}
	for i := range objects {
		for j := range objects[i].Indexes {
			key := objects[i].Name + "\x00" + objects[i].Indexes[j].Name
			positions[key] = append(positions[key], indexPosition{object: i, index: j})
		}
	}
	return positions
}

// mysqlRelationDetails는 컬럼·PK 위치·제약·키 컬럼·인덱스·트리거를 스키마마다 한 번씩 읽어 테이블 이름으로 객체에
// 나눠 단다. 객체마다 다섯 번씩 물으면 고정 연결 하나에서 직렬 왕복이 객체 수에 비례한다. go-sql-driver/mysql은 interpolateParams가
// 꺼져 있으면 인자 있는 질의를 prepare와 execute 두 번 왕복으로 보내, 원격 DB에서는 테이블당 약 10왕복이었다.
// 컬럼·PK 위치·인덱스·트리거를 테이블마다 묻던 table_name = ? 조건은 그 이름의 테이블 행만 돌려줬다
// (lower_case_table_names=0인 MySQL 8.4와 MariaDB 11.4에서 대소문자·악센트만 다른 T·t, cafe·café로 확인). 그래서 정확한
// 이름으로 나눈 결과가 테이블마다 묻던 결과와 같다. 제약은 mysqlSchemaConstraints를 본다. 객체가 없는 스키마에는 묻지
// 않는다 — 예전에도 질의가 없었으니 그 스키마에서 실패 limitation이 새로 생기지 않는다.
func (h *harvester) mysqlRelationDetails(schema string, objects []ObjectDoc) {
	if len(objects) == 0 {
		return
	}
	columns := h.mysqlSchemaColumns(schema)
	constraints := h.mysqlSchemaConstraints(schema)
	indexes, expressionColumns := h.mysqlSchemaIndexes(schema)
	triggers := h.mysqlSchemaTriggers(schema)
	for i := range objects {
		obj := &objects[i]
		obj.Columns, obj.Constraints = nonNil(columns[obj.Name]), nonNil(constraints[obj.Name])
		obj.Indexes, obj.Triggers = nonNil(indexes[obj.Name]), nonNil(triggers[obj.Name])
		if count := expressionColumns[obj.Name]; count > 0 {
			h.limitations = append(h.limitations, fmt.Sprintf("%s.%s: omitted %d functional index columns because they have no names", schema, obj.Name, count))
		}
	}
}

// mysqlPrimaryKeyPositions는 테이블마다 PK 컬럼의 PK 안 위치(1부터)를 읽는다. 끝까지 읽지 못하면 모든 위치를 비운다
// (일부 테이블에만 위치가 남지 않게).
func (h *harvester) mysqlPrimaryKeyPositions(schema string) map[string]map[string]int {
	positions := map[string]map[string]int{}
	complete := h.mysqlRows("primary key columns", `
		SELECT CAST(table_name AS CHAR), CAST(column_name AS CHAR), CAST(ordinal_position AS SIGNED)
		FROM information_schema.key_column_usage
		WHERE table_schema = ? AND constraint_name = 'PRIMARY'
		ORDER BY table_name, ordinal_position`, []any{schema}, func(rows *sql.Rows) error {
		var table, name string
		var position int
		if err := rows.Scan(&table, &name, &position); err != nil {
			return err
		}
		if positions[table] == nil {
			positions[table] = map[string]int{}
		}
		positions[table][name] = position
		return nil
	})
	if !complete {
		return map[string]map[string]int{}
	}
	return positions
}

// mysqlSchemaColumns는 스키마의 컬럼을 테이블마다 ordinal_position 순으로 읽어 나누고, PK 컬럼에 PK 안 위치를 단다.
// 컬럼을 끝까지 읽지 못하면 모든 테이블의 컬럼을 비운다(일부 컬럼만 남지 않게).
func (h *harvester) mysqlSchemaColumns(schema string) map[string][]ColumnDoc {
	pkPositions := h.mysqlPrimaryKeyPositions(schema)
	columns := map[string][]ColumnDoc{}
	complete := h.mysqlRows("columns", `
		SELECT CAST(table_name AS CHAR), CAST(column_name AS CHAR), CAST(data_type AS CHAR), CAST(is_nullable AS CHAR),
		       CAST(column_default AS CHAR), CAST(ordinal_position AS SIGNED)
		FROM information_schema.columns
		WHERE table_schema = ? ORDER BY table_name, ordinal_position`, []any{schema}, func(rows *sql.Rows) error {
		var table, name, dataType, nullable string
		var def sql.NullString
		var ordinal int
		if err := rows.Scan(&table, &name, &dataType, &nullable, &def, &ordinal); err != nil {
			return err
		}
		columns[table] = append(columns[table], ColumnDoc{Name: name, DataType: dataType, Nullable: nullable == "YES", Default: ns(def), Ordinal: ordinal, PkPosition: pkPositions[table][name]})
		return nil
	})
	if !complete {
		return map[string][]ColumnDoc{}
	}
	return columns
}

// mysqlSchemaConstraints는 PK·FK·UNIQUE·CHECK 제약을 스키마마다 한 번 읽어 테이블 이름별로 나눈다. 테이블 안의
// 순서는 (제약 이름, 종류)이고 제약 안의 컬럼은 키 순서다.
//
// 제약 행(table_constraints)과 키 컬럼 행(key_column_usage)은 따로 읽어, 스키마·테이블·제약 이름이 정확히 같은 것끼리
// 여기서 잇는다. 서버에서 LEFT JOIN으로 이으면 MariaDB 11.4는 두 information_schema 표를 인덱스 없이 블록 중첩
// 반복(BNL)으로 이어, 4,000테이블 스키마에서 약 8,000행끼리 6,400만 번 비교하는 데 4초쯤 걸렸고 테이블 수의 제곱으로
// 늘었다. 서버 조인은 MariaDB에서 대소문자·악센트만 다른 테이블·스키마의 같은 이름 제약끼리도 짝지었다.
//
// 제약 이름은 종류마다 따로 유일하다. MariaDB는 한 테이블에 이름이 같은 UNIQUE와 FK를 허용하고, 그 키 컬럼 행은 이름만
// 보면 섞인다. 이름으로만 이으면 두 제약이 하나가 되고 컬럼이 제약 수만큼 되풀이된다. 참조 테이블이 있는 행은 FK의
// 것이고 없는 행은 PK·UNIQUE의 것이라 그 구분을 키에 넣는다. 네이티브 reader(engine/source/src/mysql.rs)와 같은 규칙이다.
// 키 컬럼이나 제약 행을 끝까지 읽지 못하면 일부 컬럼만 가진 제약이나 일부 제약만 내지 않도록 그 스키마의 제약을 모두
// 비운다(limitation은 남는다).
func (h *harvester) mysqlSchemaConstraints(schema string) map[string][]ConstraintDoc {
	keys, complete := h.mysqlSchemaKeyColumns(schema)
	if !complete {
		return map[string][]ConstraintDoc{}
	}
	groups := newRelationGroups[ConstraintDoc]()
	complete = h.mysqlRows("constraints", `
		SELECT CAST(table_name AS CHAR), CAST(constraint_name AS CHAR), CAST(constraint_type AS CHAR)
		FROM information_schema.table_constraints
		WHERE table_schema = ? AND constraint_type IN ('PRIMARY KEY','FOREIGN KEY','UNIQUE','CHECK')
		ORDER BY table_name, constraint_name, constraint_type`, []any{schema}, func(rows *sql.Rows) error {
		var table string
		var name, kind sql.NullString
		if err := rows.Scan(&table, &name, &kind); err != nil {
			return err
		}
		if !name.Valid || !kind.Valid {
			return nil
		}
		constraint := groups.entry(table, name.String+"\x00"+kind.String, func() ConstraintDoc {
			return ConstraintDoc{Name: name.String, Kind: mysqlConstraintKind(kind.String), Columns: []string{}}
		})
		// CHECK에는 키 컬럼 행이 없다. 이름이 같은 다른 제약의 행을 가져오지 않는다.
		if kind.String == "CHECK" {
			return nil
		}
		for _, key := range keys[mysqlConstraintKey{table, name.String, kind.String == "FOREIGN KEY"}] {
			addMySQLKeyColumn(constraint, key)
		}
		return nil
	})
	if !complete {
		return map[string][]ConstraintDoc{}
	}
	return groups.lists()
}

// mysqlKeyColumn은 key_column_usage 행 하나의 키 컬럼과 FK 대상이다.
type mysqlKeyColumn struct {
	column, refSchema, refTable, refColumn sql.NullString
}

// mysqlConstraintKey는 키 컬럼 행을 제약에 잇는 키다. foreign은 참조 테이블이 있는 행(FK)인지다.
type mysqlConstraintKey struct {
	table, constraint string
	foreign           bool
}

// mysqlSchemaKeyColumns는 스키마의 키 컬럼 행을 (테이블, 제약, FK 여부)마다 ordinal_position 순으로 모은다. 스키마 이름이
// 정확히 같은 행만 쓴다. MariaDB는 information_schema 이름을 대소문자 무시로 비교하므로 대소문자만 다른 스키마의 행이
// 섞여 올 수 있다. 끝까지 읽었는지도 돌려준다.
func (h *harvester) mysqlSchemaKeyColumns(schema string) (map[mysqlConstraintKey][]mysqlKeyColumn, bool) {
	keys := map[mysqlConstraintKey][]mysqlKeyColumn{}
	complete := h.mysqlRows("constraints", `
		SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(constraint_name AS CHAR),
		       CAST(column_name AS CHAR), CAST(referenced_table_schema AS CHAR),
		       CAST(referenced_table_name AS CHAR), CAST(referenced_column_name AS CHAR)
		FROM information_schema.key_column_usage
		WHERE table_schema = ?
		ORDER BY table_name, constraint_name, ordinal_position`, []any{schema}, func(rows *sql.Rows) error {
		var owner, table, constraint string
		var key mysqlKeyColumn
		if err := rows.Scan(&owner, &table, &constraint, &key.column, &key.refSchema, &key.refTable, &key.refColumn); err != nil {
			return err
		}
		if owner == schema {
			id := mysqlConstraintKey{table, constraint, key.refTable.Valid}
			keys[id] = append(keys[id], key)
		}
		return nil
	})
	return keys, complete
}

// addMySQLKeyColumn은 제약에 키 컬럼 하나와, FK면 대상 테이블·컬럼을 덧붙인다.
func addMySQLKeyColumn(constraint *ConstraintDoc, key mysqlKeyColumn) {
	if key.column.Valid {
		constraint.Columns = append(constraint.Columns, key.column.String)
	}
	if !key.refTable.Valid {
		return
	}
	if constraint.Referenced == nil {
		constraint.Referenced = &ReferencedDoc{Table: key.refTable.String, Columns: []string{}}
		if key.refSchema.Valid {
			v := key.refSchema.String
			constraint.Referenced.Schema = &v
		}
	}
	if key.refColumn.Valid {
		constraint.Referenced.Columns = append(constraint.Referenced.Columns, key.refColumn.String)
	}
}

func mysqlConstraintKind(kind string) string {
	switch kind {
	case "PRIMARY KEY":
		return "pk"
	case "FOREIGN KEY":
		return "fk"
	case "UNIQUE":
		return "unique"
	default:
		return "check"
	}
}

// mysqlSchemaIndexes는 PRIMARY가 아닌 인덱스를 스키마마다 한 번 읽어 테이블 이름별로 나눈다. 테이블 안의 순서는
// 테이블마다 읽던 때와 같은 (인덱스 이름, 키 순서)다. 이름 없는 키 컬럼(MySQL functional index)은 컬럼에 넣지 않고
// 정의를 불완전으로 표시하며, 그 수를 테이블마다 돌려준다 — limitation은 객체 목록에 있는 테이블에만 남긴다.
// 끝까지 읽지 못하면 모든 테이블의 인덱스와 그 수를 비운다(일부 인덱스·키 컬럼만 남지 않게).
func (h *harvester) mysqlSchemaIndexes(schema string) (map[string][]IndexDoc, map[string]int) {
	groups := newRelationGroups[IndexDoc]()
	expressionColumns := map[string]int{}
	complete := h.mysqlRows("indexes", `
		SELECT CAST(table_name AS CHAR), CAST(index_name AS CHAR), CAST(non_unique AS SIGNED), CAST(column_name AS CHAR)
		FROM information_schema.statistics
		WHERE table_schema = ? AND index_name <> 'PRIMARY'
		ORDER BY table_name, index_name, seq_in_index`, []any{schema}, func(rows *sql.Rows) error {
		var table, name string
		var nonUnique int64
		var column sql.NullString
		if err := rows.Scan(&table, &name, &nonUnique, &column); err != nil {
			return err
		}
		idx := groups.entry(table, name, func() IndexDoc {
			return IndexDoc{Name: name, Unique: nonUnique == 0, Columns: []string{}, DefinitionComplete: boolValue(true), HasPredicate: boolValue(false)}
		})
		if column.Valid {
			idx.Columns = append(idx.Columns, column.String)
		} else {
			expressionColumns[table]++
			idx.DefinitionComplete = boolValue(false)
		}
		return nil
	})
	if !complete {
		return map[string][]IndexDoc{}, map[string]int{}
	}
	return groups.lists(), expressionColumns
}

// mysqlSchemaTriggers는 트리거를 스키마마다 한 번 읽어 대상 테이블 이름별로 나눈다. MySQL 트리거는 대상 테이블과 같은
// 스키마에만 있으므로 trigger_schema로 고른다(테이블마다 읽던 때와 같은 조건). 끝까지 읽지 못하면 모든 트리거를 비운다.
func (h *harvester) mysqlSchemaTriggers(schema string) map[string][]TriggerDoc {
	triggers := map[string][]TriggerDoc{}
	complete := h.mysqlRows("triggers", `
		SELECT CAST(event_object_table AS CHAR), CAST(trigger_name AS CHAR), CAST(action_statement AS CHAR)
		FROM information_schema.triggers WHERE trigger_schema = ?
		ORDER BY event_object_table, trigger_name`, []any{schema}, func(rows *sql.Rows) error {
		var table, name string
		var body sql.NullString
		if err := rows.Scan(&table, &name, &body); err != nil {
			return err
		}
		triggers[table] = append(triggers[table], TriggerDoc{Name: name, Body: ns(body)})
		return nil
	})
	if !complete {
		return map[string][]TriggerDoc{}
	}
	return triggers
}

func (h *harvester) mysqlRoutines(schema string) []RoutineDoc {
	routines := []RoutineDoc{}
	nullBodies := 0
	type rawRoutine struct {
		name string
		kind sql.NullString
		body sql.NullString
	}
	raw := []rawRoutine{}
	h.mysqlRows("routines", `
		SELECT CAST(routine_name AS CHAR), CAST(routine_type AS CHAR), CAST(routine_definition AS CHAR)
		FROM information_schema.routines WHERE routine_schema = ?
		ORDER BY routine_name, routine_type`, []any{schema}, func(rows *sql.Rows) error {
		var item rawRoutine
		if err := rows.Scan(&item.name, &item.kind, &item.body); err != nil {
			return err
		}
		raw = append(raw, item)
		return nil
	})
	typed := false
	for _, item := range raw {
		typed = typed || item.kind.Valid
	}
	parameters := map[mysqlRoutineKey][]string{}
	if typed {
		parameters = h.mysqlRoutineParameters(schema)
	}
	for _, item := range raw {
		if !item.kind.Valid {
			h.limitations = append(h.limitations, fmt.Sprintf("%s.%s: ROUTINE_TYPE is NULL; routine kind cannot be determined", schema, item.name))
			continue
		}
		if !item.body.Valid {
			nullBodies++
		}
		signature := joinedSignature(parameters[mysqlRoutineKey{item.kind.String, item.name}])
		kind := "function"
		if item.kind.String == "PROCEDURE" {
			kind = "procedure"
		}
		language := "sql"
		routines = append(routines, RoutineDoc{Name: item.name, Kind: kind, Language: &language, Body: ns(item.body), Signature: signature})
	}
	if nullBodies > 0 {
		h.limitations = append(h.limitations, fmt.Sprintf("%s: %d routine bodies were unavailable (ROUTINE_DEFINITION is NULL; check permissions)", schema, nullBodies))
	}
	return routines
}

// mysqlRoutineKey는 routine 하나의 이름표다. MySQL은 function과 procedure의 이름 공간이 따로라 이름이 같은 둘이
// 함께 있을 수 있고, 파라미터 행의 specific_name만으로는 어느 쪽 것인지 알 수 없다. 한 종류 안에서는 이름이 서버
// 콜레이션(대소문자·악센트 무시)으로도 유일하므로 정확한 철자로 찾으면 다른 routine의 행이 섞이지 않는다.
type mysqlRoutineKey struct{ kind, name string }

// mysqlRoutineParameters는 스키마 routine의 파라미터 형을 한 번 읽어 (종류, 이름)마다 ordinal_position 순으로 모은다
// (NULL 형은 뺀다). 읽지 못하면 시그니처 없는 routine이 오버로드 없는 다른 routine으로 비교되지 않게 미완전으로 표시한다.
func (h *harvester) mysqlRoutineParameters(schema string) map[mysqlRoutineKey][]string {
	types := map[mysqlRoutineKey][]string{}
	complete := h.mysqlRows(schema+": routine parameters", `
		SELECT CAST(routine_type AS CHAR), CAST(specific_name AS CHAR), CAST(dtd_identifier AS CHAR)
		FROM information_schema.parameters
		WHERE specific_schema = ? AND ordinal_position > 0
		ORDER BY routine_type, specific_name, ordinal_position`, []any{schema}, func(rows *sql.Rows) error {
		var routine mysqlRoutineKey
		var typ sql.NullString
		if err := rows.Scan(&routine.kind, &routine.name, &typ); err != nil {
			return err
		}
		if typ.Valid {
			types[routine] = append(types[routine], typ.String)
		}
		return nil
	})
	if !complete {
		return map[mysqlRoutineKey][]string{}
	}
	return types
}

// joinedSignature는 파라미터 형을 쉼표로 잇는다. 형이 하나도 없으면 시그니처가 없다(nil).
func joinedSignature(types []string) *string {
	if len(types) == 0 {
		return nil
	}
	signature := strings.Join(types, ",")
	return &signature
}

func (h *harvester) mysqlObjectUsage(schema string, objects []ObjectDoc) {
	var pfs string
	if err := h.db.QueryRow(`SELECT CAST(@@performance_schema AS CHAR)`).Scan(&pfs); err != nil {
		h.limitations = append(h.limitations, fmt.Sprintf("%s: failed to inspect performance_schema — %s", schema, oneLine(err.Error())))
		return
	}
	if pfs == "0" || strings.EqualFold(pfs, "OFF") {
		h.limitations = append(h.limitations, "performance_schema=OFF — usage unavailable because statistics are disabled (MariaDB default)")
		return
	}
	var since sql.NullString
	if err := h.db.QueryRow(`SELECT CAST(NOW() - INTERVAL VARIABLE_VALUE SECOND AS CHAR)
		FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Uptime'`).Scan(&since); err != nil {
		h.limitations = append(h.limitations, fmt.Sprintf("%s: performance_schema Uptime unavailable — %s", schema, oneLine(err.Error())))
	}
	tableRows, err := h.db.Query(`SELECT CAST(table_name AS CHAR), CAST(rows_fetched AS SIGNED),
		CAST(rows_inserted + rows_updated + rows_deleted AS SIGNED)
		FROM sys.schema_table_statistics WHERE table_schema = ?`, schema)
	if err != nil {
		h.limitations = append(h.limitations, fmt.Sprintf("%s: sys.schema_table_statistics unavailable; no usage evidence — %s", schema, oneLine(err.Error())))
	} else {
		positions := objectPositions(objects)
		for tableRows.Next() {
			var table string
			var reads, writes int64
			if err := tableRows.Scan(&table, &reads, &writes); err != nil {
				h.limitations = append(h.limitations, fmt.Sprintf("%s: sys.schema_table_statistics row read failed — %s", schema, oneLine(err.Error())))
				break
			}
			for _, i := range positions[table] {
				objects[i].Usage = &UsageDoc{Since: ns(since), Reads: maxInt64(reads), Writes: maxInt64(writes)}
			}
		}
		if err := tableRows.Err(); err != nil {
			h.limitations = append(h.limitations, fmt.Sprintf("%s: sys.schema_table_statistics unavailable — %s", schema, oneLine(err.Error())))
		}
		_ = tableRows.Close()
	}
	rows, err := h.db.Query(`SELECT CAST(object_name AS CHAR), CAST(index_name AS CHAR)
		FROM sys.schema_unused_indexes WHERE object_schema = ?`, schema)
	if err != nil {
		h.limitations = append(h.limitations, fmt.Sprintf("%s: sys.schema_unused_indexes unavailable; no index usage evidence — %s", schema, oneLine(err.Error())))
		return
	}
	defer rows.Close()
	indexes := indexPositions(objects)
	for rows.Next() {
		var table, index string
		if err := rows.Scan(&table, &index); err != nil {
			h.limitations = append(h.limitations, fmt.Sprintf("%s: sys.schema_unused_indexes row read failed — %s", schema, oneLine(err.Error())))
			return
		}
		for _, position := range indexes[table+"\x00"+index] {
			objects[position.object].Indexes[position.index].Usage = &UsageDoc{Since: ns(since), Reads: 0, Writes: 0}
		}
	}
	if err := rows.Err(); err != nil {
		h.limitations = append(h.limitations, fmt.Sprintf("%s: sys.schema_unused_indexes unavailable — %s", schema, oneLine(err.Error())))
	}
}

// mysqlRows는 metadata query 실패를 빈 성공으로 숨기지 않고 limitation으로
// 기록한다. 끝까지 읽었으면 true다. 스키마 단위 세부 조회(컬럼·PK 위치·제약·키 컬럼·인덱스·트리거)는 false면
// 그때까지 읽은 행도 버리고 그 부분을 스키마의 모든 객체에서 비운다 — 커서가 도중에 끊기면 어느 객체까지
// 채워지는지가 실패 시점에 따라 달라지기 때문이다. 객체 목록·뷰 본문·routine 같은 나머지 호출은 이 값을 보지 않는다.
func (h *harvester) mysqlRows(label, query string, args []any, scan func(*sql.Rows) error) bool {
	rows, err := h.db.Query(query, args...)
	if err != nil {
		h.catalogIncomplete = true
		h.limitations = append(h.limitations, fmt.Sprintf("%s unavailable — %s", label, oneLine(err.Error())))
		return false
	}
	defer rows.Close()
	for rows.Next() {
		if err := scan(rows); err != nil {
			h.catalogIncomplete = true
			h.limitations = append(h.limitations, fmt.Sprintf("%s row read failed — %s", label, oneLine(err.Error())))
			return false
		}
	}
	if err := rows.Err(); err != nil {
		h.catalogIncomplete = true
		h.limitations = append(h.limitations, fmt.Sprintf("%s unavailable — %s", label, oneLine(err.Error())))
		return false
	}
	return true
}
