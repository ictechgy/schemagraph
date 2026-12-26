// schemagraph-probe-go — JVM 없는 SQLite·PostgreSQL·MySQL·Oracle·SQL Server 프로브.
//
// JVM 프로브(probe/)는 번들 드라이버로 대부분의 DB를 커버하지만 Oracle만은
// ojdbc가 OTN 라이선스라 jar을 직접 내려받아 --driver로 넘겨야 했고,
// JVM 자체가 없는 환경엔 애초에 프로브가 없었다. go-ora·go-mssqldb는 pure
// Go 드라이버라 이 바이너리 하나면 JVM도 외부 jar도 없이 카탈로그를
// CatalogDocument v1로 뱉을 수 있다.
//
//	engine 쪽 소비는 JVM 프로브와 동일:
//	  schemagraph-probe-go --url oracle://u:p@host:1521/FREEPDB1 -o doc.json
//	  schemagraph-probe-go --url sqlserver://u:p@host:1433/db -o doc.json
//	  schemagraph scan --document doc.json -o graph.json
//
// 수확 의미론은 probe/Extractor.kt의 방언 분기와 1:1 대응시킨다 —
// 둘이 다른 문서를 내면 같은 DB에서 그래프가 갈라진다.
package main

import (
	"database/sql"
	"errors"
	"flag"
	"fmt"
	"os"
	"sort"
	"strings"
	"unicode"

	_ "github.com/microsoft/go-mssqldb"
	_ "github.com/sijms/go-ora/v2"
)

const documentVersion = 1

// ---- document.rs / probe Model.kt와 1:1 대응하는 와이어 타입 ----

type CatalogDocument struct {
	Version      int                 `json:"version"`
	Dialect      string              `json:"dialect"`
	Reader       string              `json:"reader"`
	Schemas      []SchemaDoc         `json:"schemas"`
	Limitations  []string            `json:"limitations"`
	Context      *CollectionContext  `json:"context,omitempty"`
	Dependencies []CatalogDependency `json:"dependencies,omitempty"`
}

type SchemaDoc struct {
	Name     string       `json:"name"`
	Objects  []ObjectDoc  `json:"objects"`
	Routines []RoutineDoc `json:"routines"`
}

type ObjectDoc struct {
	Name        string          `json:"name"`
	Kind        string          `json:"kind"`
	Columns     []ColumnDoc     `json:"columns"`
	Constraints []ConstraintDoc `json:"constraints"`
	Indexes     []IndexDoc      `json:"indexes"`
	Triggers    []TriggerDoc    `json:"triggers"`
	Body        *string         `json:"body,omitempty"`
	Usage       *UsageDoc       `json:"usage,omitempty"`
}

type ColumnDoc struct {
	Name       string  `json:"name"`
	DataType   string  `json:"data_type"`
	Nullable   bool    `json:"nullable"`
	Default    *string `json:"default,omitempty"`
	Ordinal    int     `json:"ordinal"`
	PkPosition int     `json:"pk_position"`
}

type ConstraintDoc struct {
	Name       string         `json:"name"`
	Kind       string         `json:"kind"`
	Columns    []string       `json:"columns"`
	Referenced *ReferencedDoc `json:"referenced,omitempty"`
}

type ReferencedDoc struct {
	Schema  *string  `json:"schema,omitempty"`
	Table   string   `json:"table"`
	Columns []string `json:"columns"`
}

type IndexDoc struct {
	Name               string    `json:"name"`
	Unique             bool      `json:"unique"`
	Columns            []string  `json:"columns"`
	Usage              *UsageDoc `json:"usage,omitempty"`
	DefinitionComplete *bool     `json:"definition_complete,omitempty"`
	HasPredicate       *bool     `json:"has_predicate,omitempty"`
	Predicate          *string   `json:"predicate,omitempty"`
}

type UsageDoc struct {
	Since  *string `json:"since,omitempty"`
	Reads  int64   `json:"reads"`
	Writes int64   `json:"writes"`
	// Scans는 테이블 스캔 횟수(순차+인덱스)다 — 튜플 수인 Reads가 빈 테이블 폴링을 세지 못해서 따로 싣는다.
	Scans   *int64   `json:"scans,omitempty"`
	TotalMs *float64 `json:"total_ms,omitempty"`
	SelfMs  *float64 `json:"self_ms,omitempty"`
}

type TriggerDoc struct {
	Name string  `json:"name"`
	Body *string `json:"body,omitempty"`
}

type RoutineDoc struct {
	Name      string    `json:"name"`
	Kind      string    `json:"kind"`
	Language  *string   `json:"language,omitempty"`
	Body      *string   `json:"body,omitempty"`
	Signature *string   `json:"signature,omitempty"`
	Usage     *UsageDoc `json:"usage,omitempty"`
	// 패키지 멤버면 부모 패키지 이름 — Kotlin RoutineDoc.memberOf와 같은 키.
	MemberOf *string `json:"member_of,omitempty"`
	Source   *string `json:"source,omitempty"`
}

func boolValue(value bool) *bool { return &value }

// oracleNoObjectsLimitation — Oracle 카탈로그가 테이블·뷰를 주지 않았다는 limitation 원문.
// 권한 공백의 신호라 남길 때는 항상 markIncomplete로 미완전 표시와 함께 남긴다. 수집 전체가
// 비었을 때(checkOracleObjects)만 쓴다. 스키마 하나가 빈 것은 정상일 수 있다(oracleSchema).
const oracleNoObjectsLimitation = "the catalog returned no tables or views; check the account's metadata permissions"

// catalogName은 스키마 안의 이름 하나를 가리키는 키다. "schema.name" 문자열로 이으면 이름에 점이 있는
// [a].[b.c]와 [a.b].[c]가 같은 키가 되어 컬럼과 제약이 서로 섞인다.
type catalogName struct{ schema, name string }

// Oracle 카탈로그가 노출하는 시스템 스키마 — probe/Extractor.kt의 목록과 동일.
// PUBLIC은 시노님이 수천 개라 커서를 고갈시킨다 — 항상 억제한다.
// DVF/DVSYS(Database Vault)는 실검증에서 잡음으로 확인돼 추가됐다.
var oracleSystemSchemas = map[string]bool{
	"SYS": true, "SYSTEM": true, "OUTLN": true, "DBSNMP": true, "XDB": true,
	"WMSYS": true, "CTXSYS": true, "ORDSYS": true, "MDSYS": true, "OLAPSYS": true,
	"APPQOSSYS": true, "AUDSYS": true, "GSMADMIN_INTERNAL": true, "LBACSYS": true,
	"REMOTE_SCHEDULER_AGENT": true,
	"DIP":                    true, "ORACLE_OCM": true, "PUBLIC": true, "DVF": true, "DVSYS": true,
}

// SQL Server의 시스템 스키마 — probe/Extractor.kt의 SQLSERVER_SYSTEM_SCHEMAS와 같다. Oracle 목록을 함께 쓰면
// SYSTEM·PUBLIC처럼 SQL Server에서는 평범한 사용자 스키마가 말없이 빠진다.
var sqlserverSystemSchemas = map[string]bool{"SYS": true, "INFORMATION_SCHEMA": true}

type harvester struct {
	db                  catalogSession
	dialect             string
	schemaFilter        map[string]bool
	limitations         []string
	activeSchema        *string
	catalogDependencies bool
	catalogIncomplete   bool
	sourceID            string
	databaseName        *string
	lowerCaseTableNames *int64
	collation           *string
	contextReady        bool
	// failure는 수집을 계속할 수 없는 SQLite 오류다. 있으면 문서를 내지 않고 종료 코드 2로 끝낸다.
	failure error
}

// bestEffort — 수확 실패를 limitation으로 변환한다. Kotlin Extractor의 규칙과
// 같다: 쿼리가 안 먹는 DB는 그 사실을 숨기지 않고 신고해야 한다.
func (h *harvester) bestEffort(label, query string, row func(rows *sql.Rows) error) {
	h.bestEffortArgs(label, query, nil, row)
}

func (h *harvester) bestEffortArgs(label, query string, args []any, row func(rows *sql.Rows) error) {
	if h.failure != nil {
		return
	}
	rows, err := h.db.Query(query, args...)
	if h.unreadableDatabase(label, err) {
		return
	}
	if err != nil {
		h.catalogIncomplete = true
		h.limitations = append(h.limitations,
			fmt.Sprintf("%s source text was not collected (%s); edges may be missing", label, oneLine(err.Error())))
		return
	}
	defer rows.Close()
	for rows.Next() {
		if err := row(rows); err != nil {
			h.catalogIncomplete = true
			h.limitations = append(h.limitations,
				fmt.Sprintf("%s rows could not be read (%s); edges may be missing", label, oneLine(err.Error())))
			return
		}
	}
	if err := rows.Err(); h.unreadableDatabase(label, err) {
		return
	} else if err != nil {
		h.catalogIncomplete = true
		h.limitations = append(h.limitations,
			fmt.Sprintf("%s source text was not collected (%s); edges may be missing", label, oneLine(err.Error())))
	}
}

// markIncomplete — 수집 누락 limitation과 미완전 표시를 함께 남긴다. 한쪽만 남으면
// limitation은 누락을 말하는데 catalog_complete=true인 모순 문서가 되고, review는
// context만 보고 그 문서를 완전한 스냅샷으로 비교한다.
func (h *harvester) markIncomplete(limitation string) {
	h.catalogIncomplete = true
	h.limitations = append(h.limitations, limitation)
}

// checkRequestedSchemas — 요청한 스키마가 방언의 스키마 목록에 없으면 미완전으로 신고한다.
// Kotlin checkRequestedSchemas·엔진 context::annotate와 같은 문구다. 방출한 스키마가 아니라
// 발견한 목록과 비교해, 존재하지만 비어 있는 스키마는 완전한 수집으로 남긴다.
func (h *harvester) checkRequestedSchemas(discovered []string) {
	found := make(map[string]bool, len(discovered))
	for _, schema := range discovered {
		found[schema] = true
	}
	for schema := range h.schemaFilter {
		if !found[schema] {
			h.markIncomplete(fmt.Sprintf("requested schema '%s' was not collected; verify existence and metadata permissions", schema))
		}
	}
}

// oneLine — 오류 문구를 자격 증명 없는 한 줄로 만든다. 접속 정보로 보이는 값은 redactCredentials로 가린다. 공백 문자(줄바꿈 포함)는 한 칸으로 접고, 남은 제어문자는
// `printableText`로 이스케이프한다. DB가 정한 이름(`no such table: main.gone\x1b[31m`)이 오류에
// 그대로 실리면 한계 목록과 터미널에 색 제어나 가짜 문구가 생긴다.
func oneLine(s string) string {
	return printableText(strings.Join(strings.Fields(redactCredentials(s)), " "))
}

// printableText — 제어문자(C0·DEL·C1)와 U+2028·U+2029만 엔진 문구와 같은 `\u{..}` 꼴로 바꾼다.
// 나머지 글자는 그대로 둔다.
func printableText(text string) string {
	var out strings.Builder
	for _, r := range text {
		if unicode.IsControl(r) || r == '\u2028' || r == '\u2029' {
			fmt.Fprintf(&out, `\u{%x}`, r)
			continue
		}
		out.WriteRune(r)
	}
	return out.String()
}

func (h *harvester) keepSchema(s string) bool {
	system := oracleSystemSchemas
	if h.dialect == "sqlserver" {
		system = sqlserverSystemSchemas
	}
	return !system[strings.ToUpper(s)] &&
		(len(h.schemaFilter) == 0 || h.schemaFilter[s])
}

func ns(s sql.NullString) *string {
	if !s.Valid {
		return nil
	}
	v := s.String
	return &v
}

func main() {
	var (
		rawURL              = flag.String("url", "", "sqlite:, postgres://, mysql://, oracle://, sqlserver://")
		urlEnv              = flag.String("url-env", "", "environment variable containing the complete database URL")
		schemaArg           = flag.String("schema", "", "comma-separated schema allowlist (default: non-system schemas)")
		output              = flag.String("o", "catalog.json", "output path ('-' for stdout)")
		format              = flag.String("format", "json", "json | ndjson")
		wireVersion         = flag.Int("document-version", 1, "catalog wire version: 1 or 2")
		catalogDependencies = flag.Bool("catalog-dependencies", false, "collect DB dependency catalog facts")
		sourceID            = flag.String("source-id", "", "logical source label for snapshot comparison (never a URL)")
	)
	flag.Parse()
	sourceIDProvided := false
	flag.Visit(func(f *flag.Flag) {
		if f.Name == "source-id" {
			sourceIDProvided = true
		}
	})
	if sourceIDProvided && !validSourceID(*sourceID) {
		fatal("invalid source label", fmt.Errorf("use a logical label, not a connection URL"))
	}
	connectionURL, err := resolveConnectionURL(*rawURL, *urlEnv, os.LookupEnv)
	if err != nil {
		fatal("invalid connection URL input", err)
	}
	if err := validateDocumentVersion(*wireVersion); err != nil {
		fatal("invalid document version", err)
	}
	if *format != "json" && *format != "ndjson" {
		fatal("invalid output format", fmt.Errorf("choose json or ndjson"))
	}
	spec, err := parseConnection(connectionURL)
	if err != nil {
		fatal("invalid connection settings", err)
	}
	// 출력 경로는 연결 전에 정한다. SQLite 원본을 가리키면 DB를 열기 전에 끝낸다.
	var target outputTarget
	if *output != "-" {
		if target, err = prepareFileOutput(spec, *output); err != nil {
			fatal("invalid output path", err)
		}
	}
	db, err := sql.Open(spec.driver, spec.dsn)
	if err != nil {
		fatal("database driver setup failed", err)
	}
	defer db.Close()
	if err := db.Ping(); err != nil {
		fatal("database connection failed", err)
	}
	session, err := pinSession(db)
	if err != nil {
		fatal("database connection failed", err)
	}
	// db.Close보다 먼저 돌아 고정 연결을 풀에 돌려준다(defer는 역순이다).
	defer session.Close()
	h := &harvester{db: session, dialect: spec.dialect, schemaFilter: map[string]bool{}, catalogDependencies: *catalogDependencies, sourceID: *sourceID}
	h.configureReadOnly()
	if *schemaArg == "" && spec.schema != "" {
		h.schemaFilter[spec.schema] = true
	}
	for _, schema := range strings.Split(*schemaArg, ",") {
		if schema = strings.TrimSpace(schema); schema != "" {
			h.schemaFilter[schema] = true
		}
	}
	if *format == "ndjson" {
		if *output == "-" {
			if err := h.streamNDJSON(os.Stdout, *wireVersion); err != nil {
				fatal("document streaming failed", err)
			}
		} else {
			// 트레일러까지 쓴 임시 파일만 교체해, 끊긴 수집이 이전 스냅샷을 자르지 않게 한다.
			file, err := openOutput(target)
			if err != nil {
				fatal("document output failed", err)
			}
			if err := h.streamNDJSON(file, *wireVersion); err != nil {
				fatal("document streaming failed", errors.Join(err, file.discard()))
			}
			if err := file.commit(); err != nil {
				fatal("document output failed", err)
			}
		}
		return
	}
	doc := h.extract()
	if h.failure != nil {
		fatal("catalog collection failed", h.failure)
	}
	doc.Limitations = sortedDistinct(doc.Limitations)
	encoded, err := encodeDocument(doc, *wireVersion, *format)
	if err != nil {
		fatal("document serialization failed", err)
	}
	if *output == "-" {
		if _, err := os.Stdout.Write(encoded); err != nil {
			fatal("document output failed", err)
		}
	} else if err := writeDocument(target, encoded); err != nil {
		fatal("document write failed", err)
	}
}

func fatal(msg string, err error) {
	fmt.Fprintf(os.Stderr, "error: %s: %s\n", msg, oneLine(err.Error()))
	os.Exit(2)
}

func sortedDistinct(in []string) []string {
	seen := map[string]bool{}
	out := make([]string, 0, len(in))
	for _, s := range in {
		if !seen[s] {
			seen[s] = true
			out = append(out, s)
		}
	}
	sort.Strings(out)
	return out
}

func (h *harvester) extract() CatalogDocument {
	h.prepareCollectionContext()
	doc := h.extractCatalog()
	if h.catalogDependencies {
		for _, schema := range doc.Schemas {
			doc.Dependencies = append(doc.Dependencies, h.readCatalogDependencies(schema.Name)...)
		}
	}
	doc.Context = h.collectionContext(true)
	doc.Limitations = sortedDistinct(h.limitations)
	return doc
}

func (h *harvester) extractCatalog() CatalogDocument {
	switch h.dialect {
	case "postgres":
		return h.extractPostgres()
	case "mysql":
		return h.extractMySQL()
	case "sqlite":
		return h.extractSQLite()
	}
	if h.dialect == "sqlserver" {
		return h.extractMSSQL()
	}
	return h.extractOracle()
}

// collectObjects — ALL_TABLES/ALL_VIEWS/ALL_MVIEWS/ALL_SYNONYMS에서 객체를
// 수확한다. Kotlin은 JDBC getTables를 쓰지만 ojdbc가 같은 소스를 읽는다.
// TEMPORARY='Y'는 GLOBAL TEMPORARY라 Kotlin 경로에서 걸러지던 것과 맞춘다.
func (h *harvester) collectObjects() map[string][]ObjectDoc {
	type raw struct{ schema, name, kind string }
	var rows []raw
	query := `SELECT OWNER, TABLE_NAME, 'table' FROM ALL_TABLES WHERE TEMPORARY = 'N'
		 UNION ALL SELECT OWNER, VIEW_NAME, 'view' FROM ALL_VIEWS
		 UNION ALL SELECT OWNER, MVIEW_NAME, 'materialized-view' FROM ALL_MVIEWS
		 UNION ALL SELECT OWNER, SYNONYM_NAME, 'synonym' FROM ALL_SYNONYMS`
	var args []any
	if h.activeSchema != nil {
		query = `SELECT OWNER, TABLE_NAME, 'table' FROM ALL_TABLES WHERE TEMPORARY = 'N' AND OWNER = :schema
		 UNION ALL SELECT OWNER, VIEW_NAME, 'view' FROM ALL_VIEWS WHERE OWNER = :schema
		 UNION ALL SELECT OWNER, MVIEW_NAME, 'materialized-view' FROM ALL_MVIEWS WHERE OWNER = :schema
		 UNION ALL SELECT OWNER, SYNONYM_NAME, 'synonym' FROM ALL_SYNONYMS WHERE OWNER = :schema`
		args = []any{sql.Named("schema", *h.activeSchema)}
	}
	h.bestEffortArgs("objects", query, args,
		func(rs *sql.Rows) error {
			var r raw
			if err := rs.Scan(&r.schema, &r.name, &r.kind); err != nil {
				return err
			}
			if h.keepSchema(r.schema) {
				rows = append(rows, r)
			}
			return nil
		})

	columns := h.collectColumns()
	pkPos, pks := h.collectPrimaryKeys()
	fks := h.collectForeignKeys()
	indexes := h.collectIndexes()

	out := map[string][]ObjectDoc{}
	for _, r := range rows {
		key := catalogName{r.schema, r.name}
		cols := columns[key]
		for i := range cols {
			cols[i].PkPosition = pkPos[key][cols[i].Name]
		}
		cons := append(append([]ConstraintDoc{}, pks[key]...), fks[key]...)
		sort.Slice(cons, func(i, j int) bool { return cons[i].Name < cons[j].Name })
		idx := oracleObjectIndexes(r.kind, indexes[key])
		if cols == nil {
			cols = []ColumnDoc{}
		}
		out[r.schema] = append(out[r.schema], ObjectDoc{
			Name: r.name, Kind: r.kind, Columns: cols,
			Constraints: cons, Indexes: idx, Triggers: []TriggerDoc{},
		})
	}
	for s := range out {
		sort.Slice(out[s], func(i, j int) bool { return out[s][i].Name < out[s][j].Name })
	}
	return out
}

// Oracle 객체의 인덱스 목록은 없을 때도 JSON 배열이어야 한다.
func oracleObjectIndexes(kind string, indexes []IndexDoc) []IndexDoc {
	if kind != "table" && kind != "materialized-view" {
		return []IndexDoc{}
	}
	if indexes == nil {
		return []IndexDoc{}
	}
	return indexes
}

func (h *harvester) collectColumns() map[catalogName][]ColumnDoc {
	// DATA_DEFAULT는 LONG이라 본문과 분리해 두 단계로 수확한다 — LONG을 못
	// 읽는 드라이버에서도 컬럼 목록은 살아남는다.
	out := map[catalogName][]ColumnDoc{}
	query, args := h.oracleScopedQuery(`SELECT OWNER, TABLE_NAME, COLUMN_NAME, DATA_TYPE, NULLABLE, COLUMN_ID
		 FROM ALL_TAB_COLUMNS ORDER BY OWNER, TABLE_NAME, COLUMN_ID`, "OWNER = :schema")
	h.bestEffortArgs("columns", query, args,
		func(rs *sql.Rows) error {
			var schema, table, name, dtype, nullable string
			var ord int
			if err := rs.Scan(&schema, &table, &name, &dtype, &nullable, &ord); err != nil {
				return err
			}
			if !h.keepSchema(schema) {
				return nil
			}
			key := catalogName{schema, table}
			out[key] = append(out[key], ColumnDoc{
				Name: name, DataType: dtype,
				Nullable: nullable == "Y", Ordinal: ord,
			})
			return nil
		})
	type columnName struct {
		table  catalogName
		column string
	}
	defaults := map[columnName]*string{}
	query, args = h.oracleScopedQuery(`SELECT OWNER, TABLE_NAME, COLUMN_NAME, DATA_DEFAULT FROM ALL_TAB_COLUMNS`, "OWNER = :schema")
	h.bestEffortArgs("column defaults", query, args,
		func(rs *sql.Rows) error {
			var schema, table, name string
			var def sql.NullString
			if err := rs.Scan(&schema, &table, &name, &def); err != nil {
				return err
			}
			if !h.keepSchema(schema) {
				return nil
			}
			defaults[columnName{catalogName{schema, table}, name}] = ns(def)
			return nil
		})
	for key, cols := range out {
		for i := range cols {
			out[key][i].Default = defaults[columnName{key, cols[i].Name}]
		}
	}
	return out
}

func (h *harvester) collectPrimaryKeys() (map[catalogName]map[string]int, map[catalogName][]ConstraintDoc) {
	pos := map[catalogName]map[string]int{}
	byTable := map[catalogName]map[string]map[int]string{}
	query, args := h.oracleScopedQuery(`SELECT c.OWNER, c.TABLE_NAME, c.CONSTRAINT_NAME, cc.COLUMN_NAME, cc.POSITION
		 FROM ALL_CONSTRAINTS c
		 JOIN ALL_CONS_COLUMNS cc ON cc.OWNER = c.OWNER
		   AND cc.CONSTRAINT_NAME = c.CONSTRAINT_NAME AND cc.TABLE_NAME = c.TABLE_NAME
		 WHERE c.CONSTRAINT_TYPE = 'P'
		 ORDER BY c.OWNER, c.TABLE_NAME, c.CONSTRAINT_NAME, cc.POSITION`, "c.OWNER = :schema")
	h.bestEffortArgs("primary keys", query, args,
		func(rs *sql.Rows) error {
			var schema, table, cname, col string
			var p int
			if err := rs.Scan(&schema, &table, &cname, &col, &p); err != nil {
				return err
			}
			if !h.keepSchema(schema) {
				return nil
			}
			key := catalogName{schema, table}
			if byTable[key] == nil {
				byTable[key] = map[string]map[int]string{}
			}
			if byTable[key][cname] == nil {
				byTable[key][cname] = map[int]string{}
			}
			byTable[key][cname][p] = col
			return nil
		})
	cons := map[catalogName][]ConstraintDoc{}
	for key, byName := range byTable {
		if pos[key] == nil {
			pos[key] = map[string]int{}
		}
		for name, byPos := range byName {
			poss := make([]int, 0, len(byPos))
			for p := range byPos {
				poss = append(poss, p)
			}
			sort.Ints(poss)
			cols := make([]string, 0, len(poss))
			for i, p := range poss {
				cols = append(cols, byPos[p])
				pos[key][byPos[p]] = i + 1
			}
			cons[key] = append(cons[key], ConstraintDoc{Name: name, Kind: "pk", Columns: cols})
		}
	}
	return pos, cons
}

// collectForeignKeys — ALL_CONSTRAINTS(R) + ALL_CONS_COLUMNS. 참조 컬럼은
// R_CONSTRAINT_NAME의 컬럼을 POSITION으로 맞춘다 — JDBC getImportedKeys의
// KEY_SEQ 대응이다. 이름 없는 FK는 Oracle에서 불가능(제약은 항상 이름이 있다).
func (h *harvester) collectForeignKeys() map[catalogName][]ConstraintDoc {
	type row struct {
		schema, table, name, col string
		pos                      int
		rSchema, rTable, rCol    sql.NullString
	}
	type constraintName struct {
		table catalogName
		name  string
	}
	byName := map[constraintName]map[int]row{}
	order := map[catalogName][]constraintName{}
	query, args := h.oracleScopedQuery(`SELECT c.OWNER, c.TABLE_NAME, c.CONSTRAINT_NAME, cc.COLUMN_NAME, cc.POSITION,
		        rc.OWNER, rc.TABLE_NAME, rcc.COLUMN_NAME
		 FROM ALL_CONSTRAINTS c
		 JOIN ALL_CONS_COLUMNS cc ON cc.OWNER = c.OWNER
		   AND cc.CONSTRAINT_NAME = c.CONSTRAINT_NAME AND cc.TABLE_NAME = c.TABLE_NAME
		 JOIN ALL_CONSTRAINTS rc ON rc.OWNER = c.R_OWNER
		   AND rc.CONSTRAINT_NAME = c.R_CONSTRAINT_NAME
		 LEFT JOIN ALL_CONS_COLUMNS rcc ON rcc.OWNER = rc.OWNER
		   AND rcc.CONSTRAINT_NAME = rc.CONSTRAINT_NAME
		   AND rcc.TABLE_NAME = rc.TABLE_NAME AND rcc.POSITION = cc.POSITION
		 WHERE c.CONSTRAINT_TYPE = 'R'
		 ORDER BY c.OWNER, c.TABLE_NAME, c.CONSTRAINT_NAME, cc.POSITION`, "c.OWNER = :schema")
	h.bestEffortArgs("foreign keys", query, args,
		func(rs *sql.Rows) error {
			var r row
			if err := rs.Scan(&r.schema, &r.table, &r.name, &r.col, &r.pos,
				&r.rSchema, &r.rTable, &r.rCol); err != nil {
				return err
			}
			if !h.keepSchema(r.schema) {
				return nil
			}
			key := catalogName{r.schema, r.table}
			fkey := constraintName{key, r.name}
			if byName[fkey] == nil {
				byName[fkey] = map[int]row{}
				order[key] = append(order[key], fkey)
			}
			byName[fkey][r.pos] = r
			return nil
		})
	out := map[catalogName][]ConstraintDoc{}
	for key, fkeys := range order {
		for _, fkey := range fkeys {
			rows := byName[fkey]
			poss := make([]int, 0, len(rows))
			for p := range rows {
				poss = append(poss, p)
			}
			sort.Ints(poss)
			var cols, rcols []string
			var rSchema, rTable string
			for _, p := range poss {
				r := rows[p]
				cols = append(cols, r.col)
				rSchema = r.rSchema.String
				rTable = r.rTable.String
				rcols = append(rcols, r.rCol.String)
			}
			var schemaPtr *string
			if rSchema != "" {
				schemaPtr = &rSchema
			}
			out[key] = append(out[key], ConstraintDoc{
				Name: fkey.name, Kind: "fk", Columns: cols,
				Referenced: &ReferencedDoc{Schema: schemaPtr, Table: rTable, Columns: rcols},
			})
		}
	}
	return out
}

func (h *harvester) collectIndexes() map[catalogName][]IndexDoc {
	type idx struct {
		unique bool
		cols   map[int]string
	}
	byTable := map[catalogName]map[string]*idx{}
	query, args := h.oracleScopedQuery(`SELECT i.OWNER, i.TABLE_NAME, i.INDEX_NAME, i.UNIQUENESS,
		        ic.COLUMN_NAME, ic.COLUMN_POSITION
		 FROM ALL_INDEXES i
		 JOIN ALL_IND_COLUMNS ic ON ic.INDEX_OWNER = i.OWNER
		   AND ic.INDEX_NAME = i.INDEX_NAME
		 ORDER BY i.OWNER, i.TABLE_NAME, i.INDEX_NAME, ic.COLUMN_POSITION`, "i.OWNER = :schema")
	h.bestEffortArgs("indexes", query, args,
		func(rs *sql.Rows) error {
			var schema, table, name, uniq, col string
			var pos int
			if err := rs.Scan(&schema, &table, &name, &uniq, &col, &pos); err != nil {
				return err
			}
			if !h.keepSchema(schema) {
				return nil
			}
			key := catalogName{schema, table}
			if byTable[key] == nil {
				byTable[key] = map[string]*idx{}
			}
			g := byTable[key][name]
			if g == nil {
				g = &idx{unique: uniq == "UNIQUE", cols: map[int]string{}}
				byTable[key][name] = g
			}
			g.cols[pos] = col
			return nil
		})
	out := map[catalogName][]IndexDoc{}
	for key, byName := range byTable {
		for name, g := range byName {
			poss := make([]int, 0, len(g.cols))
			for p := range g.cols {
				poss = append(poss, p)
			}
			sort.Ints(poss)
			cols := make([]string, 0, len(poss))
			for _, p := range poss {
				cols = append(cols, g.cols[p])
			}
			out[key] = append(out[key], IndexDoc{Name: name, Unique: g.unique, Columns: cols})
		}
		sort.Slice(out[key], func(i, j int) bool { return out[key][i].Name < out[key][j].Name })
	}
	return out
}

func (h *harvester) collectViews() map[catalogName]string {
	out := map[catalogName]string{}
	query, args := h.oracleScopedQuery("SELECT OWNER, VIEW_NAME, TEXT FROM ALL_VIEWS", "OWNER = :schema")
	h.bestEffortArgs("views", query, args,
		func(rs *sql.Rows) error {
			var schema, name string
			var text sql.NullString
			if err := rs.Scan(&schema, &name, &text); err != nil {
				return err
			}
			if !h.keepSchema(schema) {
				return nil
			}
			if text.Valid {
				out[catalogName{schema, name}] = text.String
			}
			return nil
		})
	query, args = h.oracleScopedQuery("SELECT OWNER, MVIEW_NAME, QUERY FROM ALL_MVIEWS", "OWNER = :schema")
	h.bestEffortArgs("materialized views", query, args,
		func(rs *sql.Rows) error {
			var schema, name string
			var text sql.NullString
			if err := rs.Scan(&schema, &name, &text); err != nil {
				return err
			}
			if !h.keepSchema(schema) {
				return nil
			}
			if text.Valid {
				out[catalogName{schema, name}] = text.String
			}
			return nil
		})
	return out
}

// collectTriggers — 트리거를 대상 테이블의 소유자와 이름으로 모은다. 트리거 소유자(OWNER)는 테이블 소유자와 다를 수
// 있어, OWNER로 묶으면 A가 B.ORDERS에 건 트리거가 A.ORDERS에 붙거나 말없이 사라진다. 문서에는 트리거 소유자를 실을
// 자리가 없고 본문의 한정하지 않은 이름은 트리거 소유자 스키마에서 풀리므로, 소유자가 다르면 본문 없이 대상만 남긴다.
// 스키마·DB 트리거는 TABLE_NAME이 NULL이고 붙일 테이블이 없다. 두 경우 모두 본문의 의존성이 빠지므로 스키마마다
// 세어 미완전으로 표시한다. 다른 스키마의 테이블에 건 트리거는 그 스키마를 수집할 때 테이블에 붙는다.
func (h *harvester) collectTriggers() map[catalogName][]TriggerDoc {
	out := map[catalogName][]TriggerDoc{}
	foreign, untargeted := map[string]int{}, map[string]int{}
	query, args := h.oracleScopedQuery("SELECT OWNER, TABLE_OWNER, TABLE_NAME, TRIGGER_NAME, TRIGGER_BODY FROM ALL_TRIGGERS",
		"(TABLE_OWNER = :schema OR (OWNER = :schema AND TABLE_NAME IS NULL))")
	h.bestEffortArgs("triggers", query, args,
		func(rs *sql.Rows) error {
			var owner, name string
			var tableOwner, table, body sql.NullString
			if err := rs.Scan(&owner, &tableOwner, &table, &name, &body); err != nil {
				return err
			}
			if !tableOwner.Valid || !table.Valid {
				if h.keepSchema(owner) {
					untargeted[owner]++
				}
				return nil
			}
			if !h.keepSchema(tableOwner.String) {
				return nil
			}
			trigger := TriggerDoc{Name: name, Body: ns(body)}
			if owner != tableOwner.String {
				foreign[tableOwner.String]++
				trigger.Body = nil
			}
			key := catalogName{tableOwner.String, table.String}
			out[key] = append(out[key], trigger)
			return nil
		})
	for schema, count := range foreign {
		h.markIncomplete(fmt.Sprintf(
			"%s: %d triggers are owned by another schema; their bodies are omitted because unqualified names resolve in the trigger owner's schema", schema, count))
	}
	for schema, count := range untargeted {
		h.markIncomplete(fmt.Sprintf(
			"%s: %d schema or database triggers have no table and were not collected", schema, count))
	}
	for k := range out {
		sort.Slice(out[k], func(i, j int) bool { return out[k][i].Name < out[k][j].Name })
	}
	return out
}

// collectRoutines — ALL_OBJECTS가 kind를, ALL_SOURCE가 LINE순 몸체를 준다.
// PACKAGE는 스펙과 BODY를 따로 보관해 멤버 몸체를 멤버 헤더로 나눠 귀속한다 —
// Kotlin Extractor와 같은 attributePackageMembers 규칙이다(경계를 못 찾거나 짝이
// 모호한 멤버는 body 없이 limitation으로 센다).
func (h *harvester) collectRoutines() map[string][]RoutineDoc {
	type key struct{ schema, name, typ string }
	bodies := map[key]*strings.Builder{}
	query, args := h.oracleScopedQuery(`SELECT o.OWNER, o.OBJECT_NAME, o.OBJECT_TYPE, s.LINE, s.TEXT
		 FROM ALL_OBJECTS o
		 JOIN ALL_SOURCE s ON s.OWNER = o.OWNER
		   AND s.NAME = o.OBJECT_NAME AND s.TYPE = o.OBJECT_TYPE
		 WHERE o.OBJECT_TYPE IN ('PROCEDURE','FUNCTION','PACKAGE','PACKAGE BODY')
		 ORDER BY o.OWNER, o.OBJECT_NAME, s.LINE`, "o.OWNER = :schema")
	h.bestEffortArgs("routines", query, args,
		func(rs *sql.Rows) error {
			var schema, name, typ, text string
			var line int
			if err := rs.Scan(&schema, &name, &typ, &line, &text); err != nil {
				return err
			}
			if !h.keepSchema(schema) {
				return nil
			}
			k := key{schema, name, typ}
			if bodies[k] == nil {
				bodies[k] = &strings.Builder{}
			}
			bodies[k].WriteString(text)
			return nil
		})

	params := map[catalogName]string{}
	query, args = h.oracleScopedQuery(`SELECT OWNER, OBJECT_NAME, DATA_TYPE FROM ALL_ARGUMENTS
		 WHERE POSITION > 0 AND PACKAGE_NAME IS NULL
		 ORDER BY OWNER, OBJECT_NAME, SEQUENCE`, "OWNER = :schema")
	h.bestEffortArgs("routine parameters", query, args,
		func(rs *sql.Rows) error {
			var schema, name, dtype string
			if err := rs.Scan(&schema, &name, &dtype); err != nil {
				return err
			}
			if !h.keepSchema(schema) {
				return nil
			}
			k := catalogName{schema, name}
			if cur := params[k]; cur != "" {
				params[k] = cur + ", " + strings.ToLower(dtype)
			} else {
				params[k] = strings.ToLower(dtype)
			}
			return nil
		})

	// 패키지 멤버 — ALL_PROCEDURES가 SUBPROGRAM_ID(선언 순)로 멤버를 준다.
	// OVERLOAD는 같은 이름의 오버로드 구분자(NULL이면 비오버로드).
	type member struct {
		name     string
		overload string
	}
	pkgMembers := map[catalogName][]member{}
	query, args = h.oracleScopedQuery(`SELECT OWNER, OBJECT_NAME, PROCEDURE_NAME, OVERLOAD
		 FROM ALL_PROCEDURES WHERE PROCEDURE_NAME IS NOT NULL
		 ORDER BY OWNER, OBJECT_NAME, SUBPROGRAM_ID`, "OWNER = :schema")
	h.bestEffortArgs("package members", query, args,
		func(rs *sql.Rows) error {
			var schema, pkg, mname string
			var ov sql.NullString
			if err := rs.Scan(&schema, &pkg, &mname, &ov); err != nil {
				return err
			}
			if !h.keepSchema(schema) {
				return nil
			}
			k := catalogName{schema, pkg}
			pkgMembers[k] = append(pkgMembers[k], member{mname, ov.String})
			return nil
		})

	// 멤버 시그니처와 kind — PACKAGE_NAME이 있는 인자 행. POSITION=0은
	// 반환값이라 함수의 표시다.
	type memberName struct {
		pkg            catalogName
		name, overload string
	}
	memberParams := map[memberName]string{}
	memberFunctions := map[memberName]bool{}
	query, args = h.oracleScopedQuery(`SELECT OWNER, PACKAGE_NAME, OBJECT_NAME, DATA_TYPE, POSITION, OVERLOAD
		 FROM ALL_ARGUMENTS WHERE PACKAGE_NAME IS NOT NULL
		 ORDER BY OWNER, PACKAGE_NAME, OBJECT_NAME, OVERLOAD, SEQUENCE`, "OWNER = :schema")
	h.bestEffortArgs("package member arguments", query, args,
		func(rs *sql.Rows) error {
			var schema, pkg, mname, dtype string
			var pos int
			var ov sql.NullString
			if err := rs.Scan(&schema, &pkg, &mname, &dtype, &pos, &ov); err != nil {
				return err
			}
			if !h.keepSchema(schema) {
				return nil
			}
			k := memberName{catalogName{schema, pkg}, mname, ov.String}
			if pos == 0 {
				memberFunctions[k] = true
			} else if cur := memberParams[k]; cur != "" {
				memberParams[k] = cur + ", " + strings.ToLower(dtype)
			} else {
				memberParams[k] = strings.ToLower(dtype)
			}
			return nil
		})

	specBodies := map[catalogName]string{}
	implBodies := map[catalogName]string{}
	out := map[string][]RoutineDoc{}
	plsql := "plsql"
	for k, b := range bodies {
		p := catalogName{k.schema, k.name}
		switch k.typ {
		case "PACKAGE":
			specBodies[p] = b.String()
		case "PACKAGE BODY":
			implBodies[p] = b.String()
		default:
			if !h.keepSchema(k.schema) {
				continue
			}
			body := b.String()
			var sig *string
			if s := params[p]; s != "" {
				sig = &s
			}
			kind := "procedure"
			if k.typ == "FUNCTION" {
				kind = "function"
			}
			out[k.schema] = append(out[k.schema], RoutineDoc{
				Name: k.name, Kind: kind, Language: &plsql, Body: &body, Signature: sig,
			})
		}
	}
	pkgSet := map[catalogName]bool{}
	for p := range specBodies {
		pkgSet[p] = true
	}
	for p := range implBodies {
		pkgSet[p] = true
	}
	pkgs := make([]catalogName, 0, len(pkgSet))
	for p := range pkgSet {
		pkgs = append(pkgs, p)
	}
	sort.Slice(pkgs, func(i, j int) bool {
		if pkgs[i].schema != pkgs[j].schema {
			return pkgs[i].schema < pkgs[j].schema
		}
		return pkgs[i].name < pkgs[j].name
	})
	for _, p := range pkgs {
		schema := p.schema
		if !h.keepSchema(schema) {
			continue
		}
		spec, hasSpec := specBodies[p]
		impl, hasImpl := implBodies[p]
		var memberDocs []RoutineDoc
		if hasImpl && len(pkgMembers[p]) > 0 {
			keys := make([]memberName, len(pkgMembers[p]))
			catalog := make([]packageMember, len(pkgMembers[p]))
			for i, m := range pkgMembers[p] {
				keys[i] = memberName{p, m.name, m.overload}
				catalog[i] = packageMember{name: m.name, function: memberFunctions[keys[i]], signature: memberParams[keys[i]]}
			}
			// 정의 수·오버로드 형이 카탈로그와 맞지 않는 멤버는 추측하지 않고 limitation으로 남긴다.
			attributed := attributePackageMembers(impl, catalog)
			for i, m := range pkgMembers[p] {
				mk := keys[i]
				kind := "procedure"
				if memberFunctions[mk] {
					kind = "function"
				}
				var body *string
				if attributed[i].found {
					slice := attributed[i].body
					body = &slice
				} else {
					label := p.schema + "." + p.name + "." + m.name
					if m.overload != "" {
						label += "#" + m.overload
					}
					h.limitations = append(h.limitations, label+": "+attributed[i].reason)
				}
				var sig *string
				if s := memberParams[mk]; s != "" {
					sig = &s
				}
				pname := p.name
				memberDocs = append(memberDocs, RoutineDoc{
					Name: m.name, Kind: kind, Language: &plsql,
					Body: body, Signature: sig, MemberOf: &pname,
				})
			}
		}
		// 멤버를 냈으면 패키지 몸체는 스펙이 대표다 — 실행 문장은 멤버
		// 몸체에 있다. 못 냈으면 옛 동작(BODY 통째 귀속)을 유지한다.
		var body string
		if len(memberDocs) > 0 {
			if hasSpec {
				body = spec
			} else {
				body = impl
			}
		} else if hasImpl {
			body = impl
		} else {
			body = spec
		}
		pname := p.name
		out[schema] = append(out[schema], RoutineDoc{
			Name: pname, Kind: "package", Language: &plsql, Body: &body,
		})
		out[schema] = append(out[schema], memberDocs...)
	}
	return out
}
