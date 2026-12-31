# schemagraph

릴리스 대상은 **0.10.1**이다. GitHub 바이너리·crates.io `schemagraph-cli`·Maven은 별도 배포 채널이므로 설치 전에 정확한 버전을 확인한다. [설치 안내](INSTALLATION.md)와 [Breaking 변경](RELEASE-NOTES.md)을 참고한다.

SQLite SQL migration의 재현 가능한 전후 카탈로그 준비와 앱 계약 연결은
[격리 migration capture](MIGRATION-CAPTURE.md)를 참고하세요.

<img src="icon.png" alt="schemagraph의 올빼미 마스코트" width="112" height="112" align="right">

이 문서는 한국어 참고 번역입니다. README의 정본은 [영어 원문](README.md)이며,
내용이 다를 때는 영어 원문을 기준으로 합니다.

schemagraph는 데이터베이스 스키마의 의존성 그래프를 만들어 스키마 변경의
영향을 분석합니다. 선언된 외래 키와 함께 뷰·루틴·트리거 본문에서 추출한
`reads`, `writes`, `calls` 의존성을 수집합니다.

**그래프가 산출물이고, 분석은 그 위의 질의입니다.** 한 번 스캔한 뒤에는 DB에
다시 접속하지 않고 의존성 조회, 영향 추적, 순환 탐지, 아키텍처 규칙 검사,
스냅샷 비교를 수행할 수 있습니다. 스크립트와 코딩 에이전트를 위한 결정적
JSON을 출력하며, Mermaid·Graphviz DOT와 오프라인 HTML 탐색기도 지원합니다.
컬럼 계보·진단·경로·보존 정책·변경 검토의 상세 사용법은 영어 정본인
[분석 가이드](ANALYSIS.md), 설치와 CI 예제는 [설치 안내](INSTALLATION.md)를 참고하세요.
[정확도 평가](ACCURACY.md)는 공개 PostgreSQL·SQLite·MySQL·MariaDB 스키마를
독립적으로 검토한 SQL 기대값과 DB가 제공하는 참조 기록에 대조합니다.

## 빠른 시작

Rust와 Cargo로 레지스트리에 공개된 최신 CLI를 설치합니다.

```sh
cargo install schemagraph-cli --locked
schemagraph --version
```

Cargo와 GitHub 바이너리는 별도로 게시되며 모든 버전이 모든 채널에 있지는 않습니다.
crates.io에는 0.7.1·0.8.0·0.8.1이 없습니다(SQLite migration helper와 `merge`·`openlineage`는
Cargo 사용자에게 0.10.1에서 처음 제공됐습니다). [설치 안내](INSTALLATION.md)의 같은 버전
바이너리 archive나 source tag를 사용하고, crate 버전을 고정하기 전에
[RELEASE-NOTES.md](RELEASE-NOTES.md#publication-channels)의 채널 표를 확인하세요.

### 소스에서 빌드

Rust와 Cargo가 설치된 환경에서 저장소를 복제하고 CLI를 설치합니다.

```sh
git clone https://github.com/ictechgy/schemagraph.git
cd schemagraph
cargo install --path engine/cli --locked
```

### 샘플 DB 실행

`schemagraph`가 `PATH`에 있고 `sqlite3` CLI가 설치되어 있으면 포함된 fixture로
시작할 수 있습니다. 다음 예제는 새 임시 디렉터리에 샘플 DB를 만듭니다.

```sh
sg_demo_dir="$(mktemp -d)"
sqlite3 "$sg_demo_dir/shop.db" < Fixtures/sqlite/basic.sql

schemagraph scan "sqlite:$sg_demo_dir/shop.db" -o "$sg_demo_dir/shop.graph.json"
schemagraph query main.orders --graph "$sg_demo_dir/shop.graph.json"
schemagraph impact main.customers --graph "$sg_demo_dir/shop.graph.json"
schemagraph graph --graph "$sg_demo_dir/shop.graph.json" --format mermaid
```
`sqlite3` 실행 파일이 없으면 Python 3 표준 라이브러리로 같은 DB를 만든다:

```sh
python3 - "$sg_demo_dir/shop.db" <<'PYTHON'
from pathlib import Path
import sqlite3
import sys
with sqlite3.connect(sys.argv[1]) as database:
    database.executescript(Path('Fixtures/sqlite/basic.sql').read_text())
PYTHON
```


fixture에는 외래 키 체인, 뷰, 트리거, 의존성 순환이 포함되어 있습니다.
`query main.orders`는 `main.customers`에 대한 의존성을 보여주고,
`impact main.customers`는 이를 사용하는 뷰와 트리거까지 추적합니다.

## 지원 데이터베이스

| 데이터베이스 | 네이티브 reader | JDBC 프로브 | Go 프로브 |
| --- | --- | --- | --- |
| SQLite | 지원 | 드라이버 번들 | 지원 |
| PostgreSQL | 지원 | 드라이버 번들 | 지원 |
| MySQL / MariaDB | 지원 | 외부 MySQL 드라이버 | 지원 |
| SQL Server | — | 드라이버 번들 | 지원 |
| Oracle | — | 외부 Oracle 드라이버 | 지원 |
| H2 | — | 드라이버 번들 | — |
| Db2 LUW | — | 외부 IBM JCC 드라이버 | — |
| Informix | — | 외부 Informix 드라이버 | — |
| 기타 JDBC 데이터베이스 | — | 호환 드라이버로 기본 메타데이터 수집 | — |

네이티브 reader는 `sqlite:PATH`, `postgres://…` 또는 `postgresql://…`,
`mysql://…` URL을 받습니다. MariaDB도 `mysql://`를 사용하며, MySQL X Protocol
(`mysqlx://`)은 지원하지 않습니다. JDBC URL은 프로브에 전달하고, CLI는
프로브의 출력을 `scan --document`로 읽습니다.

네이티브 PostgreSQL·MySQL/MariaDB reader는 TLS 1.2·1.3(rustls)을 쓰고, 바이너리에
내장된 Mozilla 루트 인증서를 신뢰합니다. TLS 인자가 없는 URL은 libpq처럼
`sslmode=prefer`(PostgreSQL)·`ssl-mode=PREFERRED`(MySQL/MariaDB)로 접속합니다. 서버가
TLS를 제공하면 암호화하지만 서버 인증서는 검증하지 않으며, 네트워크의 능동 공격자는
암호화하지 않은 연결로 끌어내릴 수 있습니다. 검증된 연결을 요구하려면
`sslmode=verify-full` 또는 `ssl-mode=VERIFY_IDENTITY`를 붙입니다. 관리형 DB 제공자의
CA처럼 사설 CA를 쓰면 `sslrootcert=/path/ca.pem` 또는 `ssl-ca=/path/ca.pem`도 붙입니다.
이 CA는 내장 루트에 더해집니다. `require`·`REQUIRED`는 인증서를 검증하지 않고
암호화만 합니다. `verify-ca`·`VERIFY_CA`는 원래 호스트 이름을 확인하지 않는 모드지만,
지금의 TLS 라이브러리 조합(sqlx 0.8.6, rustls 0.23)에서는 verify-full처럼 인증서가
호스트 이름을 담고 있어야 합니다. require와 verify 모드는 암호화하지 않은 연결로
내려가지 않고 종료 코드 2로 scan을 끝냅니다.
`sslmode=allow`는 TLS를 시도하지 않습니다. PostgreSQL URL은 `PGSSLMODE`,
`PGSSLROOTCERT` 같은 libpq 환경 변수도 기본값으로 씁니다. TLS 1.1 이하나 전방
비밀성이 없는 암호 모음만 지원하는 서버는 기본 모드에서도 핸드셰이크가 실패하므로
`sslmode=disable` 또는 `ssl-mode=DISABLED`로 scan합니다.

Unix 소켓이나 루프백 주소(`127.0.0.0/8`, `::1`, `localhost`)가 아닌 호스트에서
암호화하지 않은 연결로 카탈로그를 읽으면, catalog document와 그래프에
`connection-not-encrypted:` limitation이 남습니다. 이런 호스트에서는
`sslmode=disable`, `sslmode=allow`, `ssl-mode=DISABLED`가 항상 이 limitation을
남깁니다. 기본 모드에서는 reader가 이런 호스트에 먼저 `sslmode=require`·
`ssl-mode=REQUIRED`처럼 접속하고, 서버가 TLS를 거절했을 때만 TLS 없이 다시
접속합니다. 이때 limitation은 서버가 TLS를 받지 않았다고 적습니다. TLS
핸드셰이크가 실패하면 그대로 종료 코드 2로 끝납니다. reader는 서버가 알려 주는
세션 정보가 아니라 자기가 직접 한 TLS 협상 결과로 판정하므로, reader 쪽 TLS만
거절하는 프록시가 이 limitation을 숨길 수 없습니다. 이 limitation은 reader 자신의
연결을 말하며, 커넥션 풀러나 프록시가 DB로 잇는 연결은 다루지 않습니다. 암호화가
반드시 필요하면 verify 모드를 씁니다. 이 limitation은 `catalog_complete`를 바꾸지
않습니다.

JDBC 기본 수집 범위는 드라이버가 제공하는 스키마·테이블·컬럼·키·인덱스·루틴
메타데이터입니다. 본문과 사용 통계의 수집 범위는 DB 방언, 권한, 사용 가능한
카탈로그에 따라 달라집니다. 수집하지 못한 정보는 `limitations`에 보고합니다.

## 명령

`scan`의 기본 출력은 `graph.json`입니다. 그래프를 조회하거나 렌더링하는
명령도 기본적으로 이 파일을 읽습니다. 다른 스냅샷은 `--graph <path>`로
지정합니다.

| 명령 | 용도 |
| --- | --- |
| `scan <url>` | 카탈로그를 수집해 의존성 그래프를 만듭니다. |
| `scan --document <path>` | JSON 또는 NDJSON catalog document에서 그래프를 만듭니다. |
| `import <catalog> --format dbt\|query-log` | 오프라인 dbt compiled SQL이나 관측한 쿼리를 catalog document에 붙입니다([EXTERNAL-SQL.md](EXTERNAL-SQL.md)). |
| `graph --format mermaid\|json\|dot\|html` | 그래프를 렌더링합니다. `--level schema\|object\|column`으로 단위를 선택합니다. |
| `search <pattern>` | 대소문자를 구분하지 않는 이름 부분 일치나 `*`/`?` 글롭으로 정점을 찾습니다. `--detail summary`는 종류와 이웃 수를 더합니다. |
| `query <name> --depth N` | 의존 대상과 의존자를 근거 간선과 함께 조회합니다. |
| `impact <name>` | 변경의 영향을 받을 수 있는 의존자를 추적합니다. |
| `impact <name>… --format language-traversal` | 여러 subject를 한 번에 탐색해 isthmus `language-traversal` 문서로 냅니다(한 방향은 `query --direction`). |
| `impact <name> --format agent`, `review … --format agent` | 코딩 에이전트용 압축 텍스트를 냅니다. 객체마다 한 줄, 최대 20줄이며 생략한 수와 limitation 수를 함께 적습니다. |
| `cycles` | 의존성 순환과 자기루프를 보고합니다. |
| `dead` | 보존 루트·예외를 적용해 도달할 수 없는 뷰·루틴 후보를 보고합니다. |
| `diagnostics` | SQL 분석 상태와 위치가 있는 미해결·미지원 진단을 보고합니다. |
| `explain <name>` | 이웃 간선과 카탈로그·SQL 근거를 보여줍니다. |
| `path <from> <to>` | 탐색 예산 안에서 최단 의존 경로를 찾습니다. |
| `review <before> <after>` | 카탈로그 변경과 의존자 영향·비교 가능 여부를 함께 보고합니다. |
| `lint` | FK 인덱스 prefix와 선언 타입, PK 없는 테이블, 중복 인덱스 후보, 미해결·모호한 참조 사실을 검사합니다. |
| `merge <documents>…` | source ID별로 구분한 DB 카탈로그를 통합합니다. |
| `openlineage --namespace <uri>` | 컬럼 계보를 데이터 카탈로그용 OpenLineage RunEvent(NDJSON)로 내보냅니다. 합친 그래프는 source마다 데이터셋 이름을 따로 붙입니다(`--source-namespace`, `--source-database`). |
| `facts --document <path>` | 카탈로그 선언을 isthmus persistence bridge-facts 문서(`relation-decl`, platform `sql`)로 보냅니다. 각 `symbol.usr`는 그래프 정점 id입니다. |
| `serve` | 미리 읽은 그래프 하나를 조회하는 MCP 도구와 리소스를 제공합니다. |
| `unused` | 통계 창 시작 이후 읽힌 기록이 없는 테이블·인덱스를, 삭제 판단을 흔드는 사실과 함께 보고합니다. |
| `stats` | 수집된 사용 통계와 수집 범위를 보여줍니다. |
| `rules --config <path>` | TOML 규칙으로 의존 간선을 검사합니다. |
| `diff <old> <new>` | 그래프 스냅샷 두 개 또는 JSON/NDJSON catalog document 두 개를 비교합니다. |
| `skill` | 코딩 에이전트를 위한 출력 계약과 사용 안내를 출력합니다. |
| `document-capabilities` | 지원하는 catalog 버전·필수 기능·전송 형식을 보고합니다. |

`cycles`, `dead`, `rules`, `diff`는 `--strict`를 지원합니다. 보고서를 출력하면서
각각 순환·후보·규칙 위반·차이를 발견하면 종료 코드 **1**을 반환합니다.
`query`와 `impact`도 이름을 해석하지 못하면 **1**을 반환합니다.
`--format language-traversal`에서는 문서를 출력한 뒤, 다른 isthmus 생산자가 못 찾은
root에 쓰는 **64**를 반환합니다. 사용법·엔진 오류는 **2**입니다. 전체 옵션은
`schemagraph <command> --help`로 확인합니다.
v0.4.2의 Ctrl+C·MCP 요청 취소 동작은 영어 정본인
[취소 계약](ANALYSIS.md#trace-a-dependency)을 참고하세요.

`scan --inferred`는 선언되지 않은 `*_id` 참조를 이름 규칙으로 추정해 추가합니다.
선언된 외래 키가 우선하며, 모호한 일치는 `limitations`에 보고합니다. 추정
간선은 의존성 증거와 분리되어 의존성 질의나 규칙 검사에 영향을 주지 않습니다.

## 프로브

### JDBC: Kotlin / JVM

Gradle과 JDK 17로 빌드합니다. 다음 예제는 기존 SQLite DB를 스캔합니다.

```sh
gradle -p probe shadowJar
java -jar probe/build/libs/schemagraph-probe-all.jar \
    --url jdbc:sqlite:/path/to/database.db -o catalog.json
schemagraph scan --document catalog.json -o graph.json
```

PostgreSQL·H2·SQLite·SQL Server 드라이버는 번들에 포함됩니다. 다른 드라이버는
`--driver /path/to/driver.jar`로 전달하고, 자동 탐색이 실패하면
`--driver-class`를 지정합니다. MySQL과 Oracle 드라이버는 외부에서 제공합니다.

DB 사용자는 `--user`, 비밀번호는 `SG_DB_PASSWORD` 환경 변수로 전달합니다.
`--schema app,reporting`은 수집 범위를 지정한 스키마로 제한합니다. 기본값은
시스템 스키마를 제외한 전체입니다. SQLite 파일과 PostgreSQL 세션은 읽기 전용으로
열며, 없는 SQLite 파일은 빈 DB를 새로 만들지 않고 오류로 처리합니다.

Db2 LUW·Informix 드라이버 설정과 실DB 검증은 [IBM.md](IBM.md)에,
Maven Central 설치·추가 GitHub Pages 저장소·게시 방법은 [MAVEN.md](MAVEN.md)에
있습니다.

### Go 프로브

Go 프로브는 JVM이나 JDBC jar 없이 SQLite·PostgreSQL·MySQL/MariaDB·Oracle·
SQL Server를 지원합니다. 드라이버는 `CGO_ENABLED=0` 빌드도 지원합니다.
[probe-go/go.mod](probe-go/go.mod)에 맞는 Go 도구 체인으로 빌드합니다.

```sh
(cd probe-go && CGO_ENABLED=0 go build -o schemagraph-probe-go .)
./probe-go/schemagraph-probe-go --url "$SG_DATABASE_URL" -o catalog.json
schemagraph scan --document catalog.json -o graph.json
```

`SG_DATABASE_URL`에 `sqlite:/path/to/database.db`, `postgres://…`, `mysql://…`,
`oracle://…`, `sqlserver://…` 중 하나를 설정합니다. MySQL URL에 DB가 있으면
그 스키마만 수집하며 `--schema`로 범위를 바꿀 수 있습니다. SQLite는 읽기 전용
모드로 엽니다. `--schema`, `--format json|ndjson`, `--document-version 1|2`를
지원합니다.

0.4.3 이상에서는 `--url-env SG_DATABASE_URL`로 export된 환경 변수에서
전체 URL을 읽을 수도 있습니다. 비밀번호가 포함된 URL을 프로세스 인자에
넣지 않기 위한 옵션입니다. `--url`과 함께 쓰거나 지정한 변수가 없거나 비어
있으면 실패합니다.

### 문서 형식

두 프로브는 기본적으로 JSON을 출력하며 `--format ndjson`도 지원합니다.
`scan --document`는 두 형식을 자동으로 구분합니다. NDJSON은 `document` 헤더,
`schema` / `object` / `routine` 레코드, 마지막 `limitations` 레코드로 구성됩니다.

두 프로브는 호환성을 위해 catalog 버전 1을 기본값으로 사용합니다.
`--document-version 2`를 선택하면 v2 생산자 메타데이터와 필수 기능 계약을
사용합니다. 엔진은 두 버전을 같은 그래프 모델로 읽으며, 모르는 필수 기능과
불완전한 v2 NDJSON 전송은 거부합니다. `schemagraph document-capabilities`로
호환 형식을 선택할 수 있습니다. 전송 계약과 이행 규칙은 [CATALOG.md](CATALOG.md)를
참고하세요.

두 프로브는 스키마 단위로 NDJSON을 출력합니다. Rust CLI는 NDJSON을 레코드별로
읽고 그래프 전체를 복제하지 않고 JSON을 씁니다. 정규화된 카탈로그와 그래프는
여전히 메모리에 남으며, Go의 JSON 출력도 전체 카탈로그를 보관합니다. 측정한
메모리 개선, 재현 방법과 남은 한계는 [PERFORMANCE.md](PERFORMANCE.md)에 있습니다.

### 출력 파일

두 프로브는 `-o` 파일을 같은 디렉터리의 임시 파일에 쓰고 동기화한 뒤, 문서
전체를 쓴 경우에만 대상 파일로 rename합니다. NDJSON은 마지막 `limitations`
레코드까지 써야 합니다. 수집이 실패하거나 중단되면 이전 파일이 그대로 남습니다.
다만 프로브를 강제로 종료하면 그 옆에 `.catalog.json.tmp-*` 같은 숨은 임시
파일이 남을 수 있습니다. 대상 디렉터리는 쓰기 가능해야 합니다. 프로브는 연결하기
전에 그 디렉터리에 임시 파일을 만들었다 지우므로, 쓸 수 없는 디렉터리는 수집을
시작하기 전에 실패합니다. 대상 이름이 길면 임시 파일 이름에는 앞부분만 씁니다.
문서를 다 쓰기 전의 임시 파일은 소유자만 읽을 수 있습니다.
기존 파일의 권한은 유지하고, 새 파일은 이전과 같은 기본 권한으로 만들며,
symlink를 지정하면 링크가 가리키는 파일을 갱신합니다.
읽는 SQLite DB나 그 `-wal`·`-shm` 파일을 `-o`로 지정하면 연결하기 전에
거부합니다. stdout에는 `-o -`를 사용합니다. 장치, 파이프, 그 밖의 일반 파일이
아닌 대상과 `/dev` 아래 경로는 이 보호 없이 제자리에 씁니다.

## 결과 읽기

보고서는 그래프에 수집된 의존성을 설명합니다. 애플리케이션 쿼리는 `--sql-dir`로
수집한 경우에만 포함되며, 다른 외부 사용처는 `--retain`으로 선언할 수 있습니다.
`dead` 후보는 **삭제 권고가 아닙니다**. 테이블은 `dead` 후보에 포함되지
않으며, 뷰·물리화된 뷰·함수·프로시저·패키지가 후보가 될 수 있습니다.

- **근거와 한계:** 관측된 수집·파싱 누락은 `limitations`에 실립니다. 미지원
  루틴 언어, 해석하지 못한 참조, 모호한 이름은 보고하되 가짜 대상 정점을 만들지
  않습니다. 모호한 오버로드 호출은 닿을 수 있는 오버로드를 호출자 분석 진단의
  `candidates`에 싣습니다. `dead`는 각 후보를 그 호출자가 부르는 것으로 세고,
  `query`와 `impact`는 여전히 해석된 간선만 따라갑니다. `--level` 투영은 간선 끝처럼
  그 레벨에 정점이 있는 후보만 남깁니다([ANALYSIS.md](ANALYSIS.md) 참고).
- **부분 결과:** `query`, `impact`, `dead`는 결과 제한으로 잘리면 `truncated`를
  보고합니다. 탐색 예산이 있는 질의는 `complete`, 방문·검사 간선 수,
  `truncationReasons`도 보고하므로 `limitations`와 함께 확인해야 합니다.
- **보고서 식별:** `query`와 `impact` JSON에는 `format`(`schemagraph-query`,
  `schemagraph-impact`)과 `version`이 실려 있어 저장된 보고서를 읽기 전에 종류와
  버전을 확인할 수 있습니다.
- **전파 경로:** `query`와 `impact`의 이웃마다 subject에서 온 최단 경로의 직전
  정점이 `via`로 실립니다. `via`를 거슬러 올라가면 그 객체에 닿은 이유를 복원할 수
  있습니다.
- **언어 경계 조인:** `--format language-traversal`은 isthmus `trace`를 위해 여러
  subject를 한 번에 보고합니다. 도달 정점마다 `via`, `depth`, 그 정점에 닿는 모든
  subject의 순번이 실리고, 문서에는 그래프 파일의 SHA-256이 `graphRevision`으로
  실립니다. 영어 정본인
  [ANALYSIS.md](ANALYSIS.md#trace-several-subjects-as-a-language-traversal-document)를 참고하세요.
- **출력의 일관성:** 같은 입력 문서는 같은 그래프를 만듭니다. 실제 DB를 다시
  스캔하면 카탈로그와 사용 통계의 변화에 따라 출력이 달라질 수 있습니다.
- **본문 분석 범위:** 뷰·트리거에서 테이블·컬럼 의존성을 추출합니다. SQL 루틴,
  PL/pgSQL, PL/SQL, T-SQL은 본문 파싱이나 문장 추출을 지원하며 Oracle 패키지
  멤버도 포함합니다. 동적 SQL은 PostgreSQL dollar-quote, Oracle q-quote,
  T-SQL `EXEC(N'…')` / `EXECUTE(N'…')`처럼 전체 명령이 보이는 형태를 지원합니다.
  커서·루프·결과 반환 구문에서도 리터럴 명령과 바인딩 함수 호출을 복구합니다.
  상수 연결식, 의미가 명확한 PostgreSQL `format()` 일부 형식, 직선 구간의
  알려진 텍스트 변수는 보수적으로 평가합니다. 분기·루프·불확실한 대입·지원하지
  않는 형 변환·미지 값에서는 이 정보를 무효화합니다. 문자열 앞부분만 완성된
  명령으로 판정하지 않으며, 중첩 컬럼 스코프의 분석 한계도 보고합니다.

### 사용 통계

PostgreSQL에서는 테이블·인덱스·루틴 통계를 수집합니다. MySQL과 MariaDB에서는
통계 카탈로그를 사용할 수 있을 때 테이블 통계와 미사용 인덱스 관측치를
수집합니다. `stats`는 관측치를 나열하고, `dead`는 후보별로 수집된 통계를
근거에 포함합니다.

`usage`가 없으면 관측치를 수집하지 못했다는 뜻입니다. `usage`가 있고
`reads: 0`이면 관측 기간에 0이 기록되었다는 뜻입니다. `since` 시각과 함께
해석해야 하며, 통계만으로 미사용을 확정할 수는 없습니다.
`track_functions=none`, `performance_schema=OFF`처럼 통계가 비활성화된 경우는
`limitations`에 보고합니다.

PostgreSQL 루틴의 `reads`는 호출 수이며, `total_ms`와 `self_ms` 실행 시간이
선택적으로 포함됩니다. 스냅샷 비교는 사용 통계의 변화를 제외하므로 카운터
증가가 스키마 변경으로 보고되지 않습니다.

## 아키텍처 규칙

`rules`는 기본적으로 `schemagraph.toml`을 읽습니다. 각 `[[rule]]`은 `from`과
`to` 글롭에 일치하는 의존 간선을 금지합니다. `*`는 점을 포함한 임의의 문자열,
`?`는 한 글자에 일치합니다.

```toml
[[rule]]
name = "reporting must not write to core"
from = "reporting.*"
to = "core.*"
kinds = ["writes"]

[[rule]]
name = "views must not call routines"
from = "*.order_totals"
to = "*"
kinds = ["calls"]
```

`kinds`를 생략하면 모든 의존 간선 종류를 검사합니다.
`schemagraph rules --graph graph.json --config schemagraph.toml --strict`로
실행하면 CI 검사에 사용할 수 있습니다. 보고서에는 규칙 이름과 위반 간선이
나오며, `checked: 0`은 검사한 규칙이 없다는 뜻입니다.

`*`는 컬럼 id에도 일치하므로, 금지된 테이블의 컬럼 다섯 개를 읽는 뷰는
`to = "core.*"` 규칙을 테이블 간선에서 한 번, 컬럼 간선마다 한 번씩 위반합니다.
`--level object`는 객체 레벨로 투영한 그래프를 검사해 객체 쌍마다 간선 종류별로
한 번만 보고하고, 보고서에 `level`을 싣습니다. `--level schema`는 스키마 정점을
비교하므로 글롭에 스키마 이름(`from = "reporting"`)을 씁니다. 고른 레벨의 어떤
정점에도 맞지 않는 `from`·`to` 패턴은 조용히 통과하지 않고 `limitations`에 실립니다.
`--level`을 주지 않으면 지금처럼 기록된 간선을 모두 검사합니다.

## 동작 구조

```text
Database ── native reader (Rust / sqlx) ──┐
Database ── JDBC probe (Kotlin) ──────────┼── catalog document ── graph ── queries
Database ── Go probe ────────────────────┘   versioned contract
```

DB 접근은 네이티브 source 어댑터와 프로브가 담당합니다. 프로브는 카탈로그
메타데이터와 SQL 원문을 수집하고, 그래프 구성·본문 파싱·의존성 분석은 Rust에서
수행합니다. 그래프 core에는 외부 의존성이 없으며 DB 없이 파일 fixture로
검증할 수 있습니다.

## 개발

[CI 워크플로](.github/workflows/ci.yml)는 push·pull request·수동 실행에서
Rust 포맷·엔진 빌드와 테스트·6개 크레이트 패키징·두 프로브 빌드·전체 DB
fixture를 검증합니다. 건너뛴 검사가 있으면 CI는 실패합니다. 패키지에 포함된
스킬 문서와 라이선스도 저장소 원본과 일치해야 합니다.

저장소 루트에서 실행합니다.

```sh
cargo fmt --manifest-path engine/Cargo.toml --all -- --check
cargo build --manifest-path engine/Cargo.toml --locked
cargo test --manifest-path engine/Cargo.toml --locked
Scripts/verify-fixtures.sh
```

fixture 스크립트는 SQLite, 로컬 PostgreSQL 도구, Docker, 프로브 도구 체인으로
DB 통합 검증을 수행합니다. 외부 MySQL·Oracle JDBC jar은 `SG_MYSQL_JAR`와
`SG_ORACLE_JAR`로 전달할 수 있습니다. 실행할 수 없는 검사는 건너뜀 경고를
출력하므로, 종료 코드가 0이어도 모든 DB를 검증한 것은 아닐 수 있습니다.
스크립트를 시작하기 전에 CLI를 빌드하고 검증이 끝날 때까지 바이너리를
교체하지 마세요.

[경쟁 조사](COMPETITIVE-ANALYSIS.md) 후속으로 컬럼 스코프·계보, 근거 진단,
변경 검토, 보존 루트, 카탈로그 의존성, SQL 파일 수집, MCP·HTML,
탐색 예산과 선택적 몸체 분석 캐시를 추가했습니다.
실행 시점 값에 의존하는 SQL은 명시적인 한계로 남습니다. 배포와 검증 상태는
[HANDOFF.md](HANDOFF.md)에 기록합니다.

설계와 출력 계약은 [DESIGN.md](DESIGN.md), 구현 상태와 검증 기록은
[HANDOFF.md](HANDOFF.md), 기여 지침은 [AGENTS.md](AGENTS.md)를 참고하세요.
이 유지보수 문서들은 한국어로 작성되어 있습니다.

## 라이선스

[MIT](LICENSE-MIT) 또는 [Apache-2.0](LICENSE-APACHE) 중 하나를 선택해 사용할 수
있습니다. 외부 드라이버에는 각자의 라이선스가 적용됩니다.
