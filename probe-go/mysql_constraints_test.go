package main

import (
	"database/sql/driver"
	"encoding/json"
	"reflect"
	"strings"
	"testing"
)

// mariadbCollationJoin은 information_schema 이름을 대소문자 무시로 비교하는 MariaDB다. P와 p는 대소문자만 다른
// 테이블이고, 대소문자만 다른 스키마 APP에도 P가 있다. 제약 조인을 쓰면 세 테이블의 PRIMARY 키 컬럼이 P·p의 PRIMARY
// 모두와 짝지어진다. 제약을 테이블마다 조인으로 묻는 질의(인자 둘: 스키마, 테이블), 스키마 단위로 조인하는 질의(인자
// 하나, 맨 앞 열이 제약 테이블), 제약 행과 키 컬럼 행을 따로 묻는 질의(키 컬럼에 APP의 행도 섞여 온다)에 모두 답해,
// 수집 방식과 관계없이 같은 서버를 흉내 낸다.
func mariadbCollationJoin(query string, args []driver.NamedValue) scriptedReply {
	keys := [][3]string{{"app", "P", "a"}, {"app", "p", "b"}, {"APP", "P", "c"}}
	switch {
	case strings.Contains(query, "information_schema.schemata"):
		return scriptedRows([]driver.Value{"app"})
	case strings.Contains(query, "FROM information_schema.tables"):
		return scriptedRows([]driver.Value{"P", "BASE TABLE"}, []driver.Value{"p", "BASE TABLE"})
	case !strings.Contains(query, "LEFT JOIN") && strings.Contains(query, "FROM information_schema.table_constraints"):
		return scriptedRows([]driver.Value{"P", "PRIMARY", "PRIMARY KEY"}, []driver.Value{"p", "PRIMARY", "PRIMARY KEY"})
	case strings.Contains(query, "FROM information_schema.key_column_usage") && !strings.Contains(query, "'PRIMARY'"):
		var rows [][]driver.Value
		for _, key := range keys {
			rows = append(rows, []driver.Value{key[0], key[1], "PRIMARY", key[2], nil, nil, nil})
		}
		return scriptedRows(rows...)
	case strings.Contains(query, "FROM information_schema.table_constraints"):
		var rows [][]driver.Value
		for _, table := range []string{"P", "p"} {
			if len(args) == 2 && args[1].Value != table {
				continue
			}
			for _, key := range keys {
				row := []driver.Value{"PRIMARY", "PRIMARY KEY", key[0], key[1], "PRIMARY", key[2], nil, nil, nil}
				if len(args) == 1 {
					row = append([]driver.Value{table}, row...)
				}
				rows = append(rows, row)
			}
		}
		return scriptedRows(rows...)
	}
	return scriptedReply{}
}

// 제약 조인이 이름을 콜레이션으로 비교해 대소문자만 다른 테이블·스키마의 키 컬럼을 짝지어도, 제약에는 그 테이블
// 자신의 키 컬럼만 남는다(네이티브 reader와 같다). 예전에는 P와 p의 PRIMARY가 a·b·c를 정해지지 않은 순서로 가졌다.
func TestMySQLConstraintsKeepOnlyTheirOwnKeyColumns(t *testing.T) {
	db, _ := newScriptedDB(mariadbCollationJoin)
	defer closeScriptedDB(t, db)
	h := &harvester{db: db, dialect: "mysql", schemaFilter: map[string]bool{"app": true}}
	doc := h.extract()
	if len(doc.Schemas) != 1 {
		t.Fatalf("collected %d schemas, want app only: %q", len(doc.Schemas), doc.Limitations)
	}
	got := map[string][]string{}
	for _, object := range doc.Schemas[0].Objects {
		for _, constraint := range object.Constraints {
			got[object.Name+"."+constraint.Name] = constraint.Columns
		}
	}
	if want := map[string][]string{"P.PRIMARY": {"a"}, "p.PRIMARY": {"b"}}; !reflect.DeepEqual(got, want) {
		t.Fatalf("constraint columns = %v, want %v", got, want)
	}
}

// mariadbSharedConstraintName은 테이블 c에 이름이 같은 UNIQUE와 FK(dup, 두 컬럼)가 있는 MariaDB 11.4다. 키 컬럼 행은
// 키 순서마다 두 제약의 것이 하나씩 섞여 온다. 테이블 plain에는 이름이 같은 UNIQUE와 CHECK(MySQL 8)가 있다.
func mariadbSharedConstraintName(query string, _ []driver.NamedValue) scriptedReply {
	unique := func(table, column string) []driver.Value {
		return []driver.Value{"app", table, "dup", column, nil, nil, nil}
	}
	foreign := func(column, target string) []driver.Value {
		return []driver.Value{"app", "c", "dup", column, "app", "p", target}
	}
	switch {
	case strings.Contains(query, "information_schema.schemata"):
		return scriptedRows([]driver.Value{"app"})
	case strings.Contains(query, "FROM information_schema.tables"):
		return scriptedRows([]driver.Value{"c", "BASE TABLE"}, []driver.Value{"plain", "BASE TABLE"})
	case strings.Contains(query, "FROM information_schema.table_constraints"):
		return scriptedRows([]driver.Value{"c", "dup", "UNIQUE"}, []driver.Value{"c", "dup", "FOREIGN KEY"},
			[]driver.Value{"plain", "dup", "CHECK"}, []driver.Value{"plain", "dup", "UNIQUE"})
	case strings.Contains(query, "FROM information_schema.key_column_usage") && !strings.Contains(query, "'PRIMARY'"):
		return scriptedRows(unique("c", "a"), foreign("a", "x"), unique("c", "b"), foreign("b", "y"), unique("plain", "a"))
	}
	return scriptedReply{}
}

// 이름이 같은 UNIQUE와 FK는 서로 다른 제약이다. 이름으로만 이으면 하나로 합쳐지고 컬럼이 [a a a a b b b b]처럼
// 되풀이돼, FK 컬럼 수가 대상 컬럼 수와 어긋나고 UNIQUE는 사라졌다.
func TestMySQLConstraintsWithSharedNamesStaySeparate(t *testing.T) {
	db, _ := newScriptedDB(mariadbSharedConstraintName)
	defer closeScriptedDB(t, db)
	h := &harvester{db: db, dialect: "mysql", schemaFilter: map[string]bool{"app": true}}
	doc := h.extract()
	got := map[string][]ConstraintDoc{}
	for _, object := range doc.Schemas[0].Objects {
		got[object.Name] = object.Constraints
	}
	app := "app"
	want := map[string][]ConstraintDoc{
		"c": {
			{Name: "dup", Kind: "fk", Columns: []string{"a", "b"},
				Referenced: &ReferencedDoc{Schema: &app, Table: "p", Columns: []string{"x", "y"}}},
			{Name: "dup", Kind: "unique", Columns: []string{"a", "b"}},
		},
		"plain": {{Name: "dup", Kind: "check", Columns: []string{}}, {Name: "dup", Kind: "unique", Columns: []string{"a"}}},
	}
	if !reflect.DeepEqual(got, want) {
		encoded, err := json.Marshal(got)
		if err != nil {
			t.Fatalf("constraints differ and cannot be shown: %v", err)
		}
		t.Fatalf("constraints = %s", encoded)
	}
}
