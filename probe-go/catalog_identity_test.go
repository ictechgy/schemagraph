package main

import (
	"database/sql/driver"
	"reflect"
	"slices"
	"strings"
	"testing"
)

// objectsOf는 문서의 객체를 "스키마/이름"으로 찾게 한다.
func objectsOf(doc CatalogDocument) map[string]ObjectDoc {
	objects := map[string]ObjectDoc{}
	for _, schema := range doc.Schemas {
		for _, object := range schema.Objects {
			objects[schema.Name+"/"+object.Name] = object
		}
	}
	return objects
}

// 트리거는 대상 테이블에 붙는다. AUDIT.TRG가 APP.ORDERS에 걸려 있으면 AUDIT.ORDERS가 아니라 APP.ORDERS의 것이다.
// DB 트리거는 TABLE_NAME이 NULL이라 예전에는 그 행에서 스캔이 끝나 뒤의 트리거를 모두 잃었다.
func TestOracleTriggersBelongToTheTableOwner(t *testing.T) {
	catalog := &oracleCatalog{
		owners:  []string{"APP", "AUDIT"},
		objects: [][]driver.Value{{"APP", "ORDERS", "table"}, {"AUDIT", "ORDERS", "table"}},
		details: map[string][][]driver.Value{"FROM ALL_TRIGGERS": {
			{"AUDIT", nil, nil, "ON_LOGON", "BEGIN NULL; END;"},
			{"AUDIT", "AUDIT", nil, "ON_DDL", "BEGIN NULL; END;"},
			{"AUDIT", "APP", "ORDERS", "TRG", "BEGIN INSERT INTO LOG VALUES (1); END;"},
			{"APP", "APP", "ORDERS", "OWN", "BEGIN NULL; END;"},
			{"APP", "APP", "STAGE_TEMP", "LOST", "BEGIN NULL; END;"},
		}},
	}
	db, _ := newScriptedDB(catalog.reply)
	defer closeScriptedDB(t, db)
	h := &harvester{db: db, dialect: "oracle", schemaFilter: map[string]bool{}}
	doc := h.extract()
	objects := objectsOf(doc)
	own := "BEGIN NULL; END;"
	want := []TriggerDoc{{Name: "OWN", Body: &own}, {Name: "TRG"}}
	if got := objects["APP/ORDERS"].Triggers; !reflect.DeepEqual(got, want) {
		t.Fatalf("APP.ORDERS triggers = %+v", got)
	}
	if got := objects["AUDIT/ORDERS"].Triggers; len(got) != 0 {
		t.Fatalf("AUDIT.ORDERS took another table's trigger: %+v", got)
	}
	for _, limitation := range []string{
		"APP: 1 triggers are owned by another schema; their bodies are omitted because unqualified names resolve in the trigger owner's schema",
		"APP: 1 triggers target tables missing from the scanned catalog and were not collected",
		"AUDIT: 2 schema or database triggers have no table and were not collected",
	} {
		if !slices.Contains(doc.Limitations, limitation) {
			t.Errorf("missing %q in %q", limitation, doc.Limitations)
		}
	}
	if len(doc.Limitations) != 3 || doc.Context.CatalogComplete {
		t.Errorf("omitted trigger bodies must mark the catalog incomplete: %q", doc.Limitations)
	}
}

// SQL Server에서 SYSTEM과 PUBLIC은 평범한 사용자 스키마 이름이다. Oracle 목록을 함께 쓰면 말없이 빠졌다.
func TestSystemSchemasAreChosenByDialect(t *testing.T) {
	for _, test := range []struct {
		dialect, schema string
		kept            bool
	}{
		{"sqlserver", "SYSTEM", true}, {"sqlserver", "PUBLIC", true}, {"sqlserver", "sys", false},
		{"sqlserver", "INFORMATION_SCHEMA", false}, {"oracle", "SYSTEM", false}, {"oracle", "PUBLIC", false},
		{"oracle", "APP", true},
	} {
		if got := (&harvester{dialect: test.dialect}).keepSchema(test.schema); got != test.kept {
			t.Errorf("%s keeps %s = %v, want %v", test.dialect, test.schema, got, test.kept)
		}
	}
}

// mssqlDottedCatalog는 [a].[b.c]와 [a.b].[c]가 함께 있는 SQL Server다. "schema.name"으로 이으면 둘이 같은 이름이다.
// 뷰 [a].[hidden]과 프로시저 [a].[locked]는 WITH ENCRYPTION이라 definition이 NULL이고, 읽을 수 있는 것보다 먼저 온다.
func mssqlDottedCatalog(query string, args []driver.NamedValue) scriptedReply {
	scoped := func(rows ...[]driver.Value) scriptedReply {
		schema, bound := namedArg(args, "schema")
		kept := [][]driver.Value{}
		for _, row := range rows {
			if !bound || row[0] == schema {
				kept = append(kept, row)
			}
		}
		return scriptedRows(kept...)
	}
	switch {
	case strings.Contains(query, "DB_NAME()"):
		return scriptedRows([]driver.Value{"app"})
	case strings.Contains(query, "SELECT DISTINCT s.name"):
		return scriptedRows([]driver.Value{"a"}, []driver.Value{"a.b"})
	case strings.Contains(query, "SELECT s.name, o.name, o.type"):
		return scoped([]driver.Value{"a", "b.c", "U"}, []driver.Value{"a", "hidden", "V"}, []driver.Value{"a", "shown", "V"},
			[]driver.Value{"a.b", "c", "U"})
	case strings.Contains(query, "FROM sys.columns c"):
		return scoped([]driver.Value{"a", "b.c", "x", "int", false, nil, int64(1)}, []driver.Value{"a.b", "c", "y", "int", false, nil, int64(1)})
	case strings.Contains(query, "kc.type = 'PK'"):
		return scoped([]driver.Value{"a", "b.c", "pk_x", "x", int64(1)}, []driver.Value{"a.b", "c", "pk_y", "y", int64(1)})
	case strings.Contains(query, "FROM sys.views o"):
		return scoped([]driver.Value{"a", "hidden", nil}, []driver.Value{"a", "shown", "CREATE VIEW shown AS SELECT 1 AS n"})
	case strings.Contains(query, "FROM sys.triggers t"):
		return scoped([]driver.Value{"a", "b.c", "trg_hidden", nil}, []driver.Value{"a", "b.c", "trg_shown", "CREATE TRIGGER ..."})
	case strings.Contains(query, "o.type, m.definition"):
		return scoped([]driver.Value{"a", "locked", "P ", nil}, []driver.Value{"a", "open", "P ", "CREATE PROCEDURE open_ AS SELECT 1"})
	}
	return scriptedReply{}
}

func TestMSSQLNamesWithDotsAndHiddenDefinitions(t *testing.T) {
	db, _ := newScriptedDB(mssqlDottedCatalog)
	defer closeScriptedDB(t, db)
	newHarvester := func() *harvester {
		return &harvester{db: db, dialect: "sqlserver", schemaFilter: map[string]bool{}}
	}
	doc := newHarvester().extract()
	objects := objectsOf(doc)
	for name, column := range map[string]string{"a/b.c": "x", "a.b/c": "y"} {
		object := objects[name]
		if len(object.Columns) != 1 || object.Columns[0].Name != column || len(object.Constraints) != 1 || object.Constraints[0].Name != "pk_"+column {
			t.Errorf("%s has columns %+v and constraints %+v", name, object.Columns, object.Constraints)
		}
	}
	if objects["a/hidden"].Body != nil || objects["a/shown"].Body == nil {
		t.Errorf("view bodies = %v, %v", objects["a/hidden"].Body, objects["a/shown"].Body)
	}
	if triggers := objects["a/b.c"].Triggers; len(triggers) != 2 || triggers[0].Body != nil || triggers[1].Body == nil {
		t.Errorf("triggers = %+v", triggers)
	}
	if routines := doc.Schemas[0].Routines; len(routines) != 2 || routines[0].Body != nil || routines[1].Body == nil {
		t.Errorf("routines = %+v", routines)
	}
	want := []string{}
	for _, label := range []string{"routine", "trigger", "view"} {
		want = append(want, "a: 1 "+label+" definitions were unavailable (definition is NULL; the module is encrypted or VIEW DEFINITION is missing); their dependencies are unknown")
	}
	if !slices.Equal(doc.Limitations, want) {
		t.Errorf("limitations = %q", doc.Limitations)
	}
	for format, verdict := range collectBothFormats(t, newHarvester) {
		if !verdict.complete || !slices.Equal(verdict.limitations, want) {
			t.Errorf("%s: complete=%v limitations=%q", format, verdict.complete, verdict.limitations)
		}
	}
}
