package main

import (
	"bytes"
	"database/sql"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// 드라이버가 접속 문자열을 되풀이한 오류 문구가 stderr와 limitations로 나가도 비밀 값은 남지 않는다.
func TestErrorTextHidesCredentials(t *testing.T) {
	for _, test := range []struct{ name, text, want string }{
		{"url", "dial postgres://demo:PLACEHOLDER@db.invalid/app failed", "dial postgres://<redacted>@db.invalid/app failed"},
		{"raw at sign", "dial mysql://demo:PLACE@HOLDER@db.invalid/app", "dial mysql://<redacted>@db.invalid/app"},
		{"slash pair", "scott/PLACEHOLDER@db.invalid:1521/svc refused", "<redacted>@db.invalid:1521/svc refused"},
		{"go mysql dsn", "demo:PLACEHOLDER password = PLACEHOLDER; encrypt=true", "demo:PLACEHOLDER password = <redacted>; encrypt=true"},
		{"suffix keys", "trustStorePassword=PLACEHOLDER;pwd=PLACEHOLDER;client_secret=PLACEHOLDER&access_token=PLACEHOLDER&app=x",
			"trustStorePassword=<redacted>;pwd=<redacted>;client_secret=<redacted>&access_token=<redacted>&app=x"},
		{"quoted value", `Password="PLACE;HOLDER" host=db`, `Password=<redacted> host=db`},
		{"json", `{"password": "PLACEHOLDER", "token":"PLACEHOLDER", "host":"db"}`, `{"password": <redacted>, "token":<redacted>, "host":"db"}`},
		{"plain sqlite", `unrecognized token: "#"`, `unrecognized token: "#"`},
		{"plain postgres", `password authentication failed for user "demo"`, `password authentication failed for user "demo"`},
	} {
		if got := oneLine(test.text); got != test.want {
			t.Errorf("%s: %q, want %q", test.name, got, test.want)
		}
	}
}

func openSQLite(t *testing.T, path string) *sql.DB {
	t.Helper()
	spec, err := parseConnection("sqlite:" + path)
	if err != nil {
		t.Fatal(err)
	}
	db, err := sql.Open(spec.driver, spec.dsn)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := db.Close(); err != nil {
			t.Error(err)
		}
	})
	return db
}

// 읽을 수 없는 SQLite 파일은 빈 문서가 아니라 실패다. 예전에는 limitation만 남은 빈 카탈로그를 종료 코드 0으로 냈다.
func TestUnreadableSQLiteFileFailsTheCollection(t *testing.T) {
	path := filepath.Join(t.TempDir(), "bad.db")
	if err := os.WriteFile(path, bytes.Repeat([]byte("not a database\n"), 200), 0o600); err != nil {
		t.Fatal(err)
	}
	db := openSQLite(t, path)
	h := &harvester{db: db, dialect: "sqlite", schemaFilter: map[string]bool{}}
	h.extract()
	if h.failure == nil || !strings.Contains(h.failure.Error(), "not a database") {
		t.Fatalf("failure = %v", h.failure)
	}
	var stream bytes.Buffer
	err := (&harvester{db: db, dialect: "sqlite", schemaFilter: map[string]bool{}}).streamNDJSON(&stream, 1)
	if err == nil || strings.Contains(stream.String(), `"type":"limitations"`) {
		t.Fatalf("stream error = %v, output = %s", err, stream.String())
	}
}

// 손상된 뷰 하나는 그 객체의 한계다. 나머지 카탈로그는 그대로 나온다.
func TestBrokenSQLiteViewStaysALimitation(t *testing.T) {
	path := filepath.Join(t.TempDir(), "app.db")
	writer, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := writer.Exec(`CREATE TABLE gone(id INTEGER); CREATE TABLE kept(id INTEGER);
		CREATE VIEW broken AS SELECT id FROM gone; DROP TABLE gone;`); err != nil {
		t.Fatal(err)
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	h := &harvester{db: openSQLite(t, path), dialect: "sqlite", schemaFilter: map[string]bool{}}
	doc := h.extract()
	if h.failure != nil || len(doc.Limitations) == 0 || len(objectsOf(doc)["main/kept"].Columns) != 1 {
		t.Fatalf("failure=%v limitations=%q", h.failure, doc.Limitations)
	}
}

// 대상 컬럼을 생략한 복합 FK는 컬럼마다 빈 이름을 싣는다. 엔진이 대상 PK의 키 순서로 푼다.
func TestSQLiteImplicitCompositeForeignKeyLeavesTargetsToTheEngine(t *testing.T) {
	path := filepath.Join(t.TempDir(), "app.db")
	writer, err := sql.Open("sqlite", path)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := writer.Exec(`CREATE TABLE p(a TEXT, b INTEGER, PRIMARY KEY(a, b));
		CREATE TABLE c(x TEXT, y INTEGER, FOREIGN KEY(x, y) REFERENCES p);`); err != nil {
		t.Fatal(err)
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	h := &harvester{db: openSQLite(t, path), dialect: "sqlite", schemaFilter: map[string]bool{}}
	constraint := objectsOf(h.extract())["main/c"].Constraints[0]
	if strings.Join(constraint.Columns, ",") != "x,y" || strings.Join(constraint.Referenced.Columns, ",") != "," {
		t.Fatalf("constraint = %+v -> %+v", constraint, constraint.Referenced)
	}
}

// 쓰는 동안의 임시 파일은 소유자만 읽는다. 최종 권한은 교체할 때 기존 파일이나 umask를 따른다.
func TestStagingFileIsPrivateUntilCommit(t *testing.T) {
	directory := t.TempDir()
	control := filepath.Join(directory, "control")
	if err := os.WriteFile(control, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	shared := filepath.Join(directory, "shared.json")
	if err := os.WriteFile(shared, []byte("old"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(shared, 0o664); err != nil {
		t.Fatal(err)
	}
	for path, want := range map[string]fs.FileMode{
		filepath.Join(directory, "new.json"): fileMode(t, control), shared: 0o664,
	} {
		target, err := prepareOutput(path)
		if err != nil {
			t.Fatal(err)
		}
		output, err := openOutput(target)
		if err != nil {
			t.Fatal(err)
		}
		if mode := fileMode(t, output.temporary).Perm(); mode != 0o600 {
			t.Errorf("staging file for %s is %v while it is written", path, mode)
		}
		if err := output.commit(); err != nil {
			t.Fatal(err)
		}
		if mode := fileMode(t, path); mode != want {
			t.Errorf("%s ended with %v, want %v", path, mode, want)
		}
	}
	entries, err := os.ReadDir(directory)
	if err != nil || len(entries) != 3 {
		t.Fatalf("leftover files: %v, %v", entries, err)
	}
}

func TestResolvedNameIgnoresTrailingSeparators(t *testing.T) {
	directory := t.TempDir()
	want, err := resolvedName(filepath.Join(directory, "out"))
	if err != nil {
		t.Fatal(err)
	}
	got, err := resolvedName(filepath.Join(directory, "out") + "//")
	if err != nil || got != want {
		t.Fatalf("resolvedName = %q, %v, want %q", got, err, want)
	}
}
