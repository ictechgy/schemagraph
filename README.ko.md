# schemagraph

<img src="icon.png" alt="schemagraph 올빼미" width="72" height="72" align="right">

테이블이나 컬럼을 바꾸기 전에 schemagraph로 어떤 뷰·루틴·트리거가 영향을 받을지 확인하세요. [English](README.md)

## 30초 빠른 시작

Cargo와 `sqlite3`가 있으면 빈 디렉터리에서 실행해 보세요. 빌드 시간을 아끼려면 [바이너리](INSTALLATION.md#choose-an-artifact)를 설치하고 첫 줄을 건너뛰세요.

```sh
cargo install --git https://github.com/ictechgy/schemagraph --tag v0.11.0 --locked schemagraph-cli
sqlite3 shop.db 'CREATE TABLE orders(id INTEGER); CREATE VIEW sales AS SELECT id FROM orders;'
schemagraph scan sqlite:shop.db
schemagraph impact main.orders --format agent
```

```text
[IMPACT] main.orders | reached:1 | depth:1
```

첫 줄은 `orders`에 직접 의존하는 객체가 하나라는 뜻입니다. 다음 줄의 `d1 view main.sales`에서 그 뷰의 이름을 확인할 수 있습니다.

| 도구 | 이럴 때 쓰세요 | 확인하기 어려운 것 |
| --- | --- | --- |
| `grep` | SQL 문자열을 포함해 파일에서 `orders` 찾기 | 간접 의존성과 DB에만 있는 정의 |
| SQL LSP | 편집기에서 정의나 참조 위치로 이동하기 | 서버·SQL 방언·연결한 카탈로그에 따라 지원 범위가 달라짐 |
| schemagraph | 저장한 카탈로그에서 외래 키와 SQL 참조 따라가기 | 실행할 때 결정되는 SQL과 수집하지 않은 앱 쿼리 |

**앱 코드까지 추적하려면 [isthmus](https://github.com/ictechgy/isthmus)에서 시작하세요.** schemagraph는 SQL·DB 카탈로그·루틴 분석 엔진입니다. isthmus는 schemagraph가 [내보낸 선언](ANALYSIS.md#export-declarations-to-isthmus)을 앱 코드의 쿼리와 연결합니다.

## 스냅샷 살펴보기

`scan`은 현재 디렉터리에 `graph.json`을 저장합니다. 위 예제에 이어 DB에 다시 접속하지 않고 아래 명령을 실행할 수 있습니다. 다른 스냅샷을 보려면 `--graph <path>`를 붙이세요.

```sh
schemagraph query main.sales
schemagraph impact main.orders --format json
schemagraph graph --format html > shop.html
```

- **의존 경로 찾기.** `query`는 양방향으로, `impact`는 변경의 영향을 받는 쪽으로 탐색합니다. JSON에서 `via`를 거슬러 올라가면 시작 객체까지의 최단 경로를 볼 수 있습니다.
- **에이전트용 요약 읽기.** `impact`의 에이전트 형식은 한 번에 객체 하나를 기준으로 분석합니다. `review <before> <after> --format agent`는 카탈로그 변경을 요약합니다. 둘 다 요약 줄 아래에 최대 20개 항목을 한 줄씩 보여 줍니다. 생략한 항목이나 분석 누락이 있으면 개수도 표시합니다. 자세한 내용은 JSON으로 확인하세요.
- **분석 범위 확인하기.** 수집·분석 과정에서 놓친 정보는 `limitations`에서, 결과 수 제한으로 목록이 잘렸는지는 `truncated`에서 확인하세요. 탐색량을 제한했다면 `complete`와 `truncationReasons`도 확인하세요. 실행 중 조합한 이름은 참조 대상을 찾지 못할 수 있습니다.

더 큰 예제를 보려면 새로 복제한 저장소에서 `sqlite3 shop.db < Fixtures/sqlite/basic.sql`로 [SQLite 예제](Fixtures/sqlite/basic.sql)를 불러오세요. 다시 스캔한 뒤 `schemagraph impact main.customers`를 실행하세요.

<details>
<summary>설치 방법과 버전별 배포 이력</summary>

이 문서는 **0.11.0** 기준입니다. 에이전트 형식을 쓰기 전에 `schemagraph --version`으로 버전을 확인하세요. GitHub 바이너리, [Cargo 패키지](INSTALLATION.md), [Maven 패키지](MAVEN.md)는 따로 배포합니다. 복제한 저장소에서 설치하려면 `cargo install --path engine/cli --locked`를 실행하세요.

호환성에 영향을 주는 변경은 [릴리스 노트](RELEASE-NOTES.md)에, crates.io에 없는 버전(0.7.1, 0.8.0, 0.8.1)은 [채널별 배포 이력](RELEASE-NOTES.md#publication-channels)에 정리돼 있습니다. [요청 취소](ANALYSIS.md#trace-a-dependency)는 v0.4.2, Go 프로브의 `--url-env`는 0.4.3, [검토용 GitHub Action](REVIEW-ACTION.md)은 v0.5.0부터 지원합니다.

</details>

## 지원 데이터베이스

| 데이터베이스 | 직접 연결 | JDBC 프로브 | Go 프로브 |
| --- | --- | --- | --- |
| SQLite | 지원 | 드라이버 포함 | 지원 |
| PostgreSQL | 지원 | 드라이버 포함 | 지원 |
| MySQL / MariaDB | 지원 | 외부 MySQL 드라이버 | 지원 |
| SQL Server | — | 드라이버 포함 | 지원 |
| Oracle | — | 외부 Oracle 드라이버 | 지원 |
| H2 | — | 드라이버 포함 | — |
| Db2 LUW | — | 외부 IBM JCC 드라이버 | — |
| Informix | — | 외부 Informix 드라이버 | — |
| 기타 JDBC 데이터베이스 | — | 호환 드라이버로 기본 메타데이터 수집 | — |

SQLite(`sqlite:PATH`), PostgreSQL(`postgres://…` 또는 `postgresql://…`), MySQL·MariaDB(`mysql://…`)는 직접 스캔할 수 있습니다. MySQL X Protocol(`mysqlx://`)은 지원하지 않습니다. 그 외 DB는 [프로브](#프로브)를 사용하세요. DB 방언과 드라이버별 검증 범위는 [지원 목록](SUPPORT-MATRIX.md)에서 확인할 수 있습니다.

**원격 DB 연결 시 주의하세요.** 기본 설정에서는 인증서를 검증하지 않으며 평문으로 연결할 수도 있습니다. 서버 인증서와 호스트 이름을 검증하려면 PostgreSQL은 `sslmode=verify-full`, MySQL·MariaDB는 `ssl-mode=VERIFY_IDENTITY`를 지정하세요.

<details>
<summary>직접 연결할 때의 TLS 모드와 경고</summary>

직접 연결할 때는 TLS 1.2 또는 1.3과 내장 Mozilla 루트 인증서를 사용합니다. 사설 CA는 `sslrootcert=/path/ca.pem` 또는 `ssl-ca=/path/ca.pem`으로 추가하세요. PostgreSQL은 `PGSSLMODE`와 `PGSSLROOTCERT`도 읽습니다.

| PostgreSQL | MySQL/MariaDB | 동작 |
| --- | --- | --- |
| `prefer` | `PREFERRED` | 기본값입니다. 원격 서버가 TLS를 거절하면 평문으로 다시 연결합니다. TLS 핸드셰이크가 실패하면 코드 2로 종료합니다. |
| `require` | `REQUIRED` | 암호화는 필수이며 인증서 검증은 생략합니다. |
| `verify-ca` | `VERIFY_CA` | CA를 검증합니다. sqlx 0.8.6과 rustls 0.23 조합에서는 인증서의 호스트 이름도 일치해야 합니다. |
| `verify-full` | `VERIFY_IDENTITY` | 신뢰할 수 있고 호스트 이름이 일치하는 인증서가 필요합니다. |
| `disable` 또는 `allow` | `DISABLED` | TLS를 사용하지 않습니다. |

암호화나 검증이 필수인 모드에서 연결에 실패하면 코드 2로 종료합니다. Unix 소켓과 루프백(`127.0.0.0/8`, `::1`, `localhost`) 외의 평문 연결은 카탈로그와 그래프에 `connection-not-encrypted:`로 기록됩니다. 이 경고는 직접 연결한 구간의 TLS 협상 결과만 반영합니다. 프록시 이후 구간은 확인하지 않으며 `catalog_complete` 값은 그대로 유지합니다.

</details>

## 명령

`scan`은 외래 키와 SQL 정의에서 추출한 `reads`, `writes`, `calls`를 한 그래프에 담습니다. [스냅샷을 비교](ANALYSIS.md#review-a-schema-change)할 때는 두 카탈로그의 출처 ID와 수집 범위를 같게 지정하세요. 변경 전후 DB를 준비하는 방법은 [SQLite 마이그레이션 안내](MIGRATION-CAPTURE.md)를 참고하세요.

```sh
schemagraph scan sqlite:before.db --source-id app --emit-document before.json -o before.graph.json
schemagraph scan sqlite:after.db --source-id app --emit-document after.json -o after.graph.json
schemagraph review before.json after.json --format agent
```

<details>
<summary>전체 명령과 종료 코드</summary>

| 명령 | 용도 |
| --- | --- |
| `scan <url>` | 카탈로그를 수집해 의존성 그래프를 만듭니다. |
| `scan --document <path>` | JSON 또는 NDJSON 카탈로그 문서에서 그래프를 만듭니다. |
| `import <catalog> --format dbt\|query-log` | dbt로 컴파일한 SQL이나 기록된 쿼리를 카탈로그 문서에 붙입니다([EXTERNAL-SQL.md](EXTERNAL-SQL.md)). |
| `graph --format mermaid\|json\|dot\|html` | 그래프를 렌더링합니다. `--level schema\|object\|column`으로 단위를 선택합니다. |
| `search <pattern>` | 대소문자를 구분하지 않는 이름 부분 일치나 `*`/`?` 글롭으로 정점을 찾습니다. `--detail summary`를 붙이면 종류와 인접 객체 수도 보여 줍니다. |
| `query <name> --depth N` | 해당 객체가 참조하는 대상과 이 객체를 참조하는 대상을 근거와 함께 보여 줍니다. |
| `impact <name>` | 변경의 영향을 받을 수 있는 객체를 추적합니다. |
| `impact <name>… --format language-traversal` | 여러 객체에서 시작해 isthmus용 탐색 결과를 내보냅니다. 단방향 조회는 `query --direction`을 사용하세요. |
| `impact <name> --format agent`, `review … --format agent` | 코딩 에이전트용으로 의존 객체나 카탈로그 변경을 최대 20개까지 요약합니다. |
| `cycles` | 의존성 순환과 자기루프를 보고합니다. |
| `dead` | 보존 루트·예외를 적용해 도달할 수 없는 뷰·루틴 후보를 보고합니다. |
| `diagnostics` | SQL 분석 상태와 해석하지 못한 구문의 위치를 보여 줍니다. |
| `explain <name>` | 직접 연결된 의존성과 그 근거가 된 카탈로그·SQL을 보여 줍니다. |
| `path <from> <to>` | 탐색 예산 안에서 최단 의존 경로를 찾습니다. |
| `review <before> <after>` | 카탈로그 변경과 영향받는 객체, 비교 가능한 범위를 보여 줍니다. |
| `lint` | 외래 키 인덱스의 선두 컬럼과 선언 타입, 기본 키 누락, 중복 인덱스 후보, 미해결·모호한 참조를 검사합니다. |
| `merge <documents>…` | 출처 ID로 구분한 DB 카탈로그를 통합합니다. |
| `openlineage --namespace <uri>` | 컬럼 계보를 데이터 카탈로그용 OpenLineage RunEvent(NDJSON)로 내보냅니다. 통합 그래프에서는 출처마다 데이터셋 이름을 따로 붙입니다(`--source-namespace`, `--source-database`). |
| `facts --document <path>` | isthmus용 SQL `relation-decl`을 내보냅니다. 그래프에 대응하는 객체가 있으면 `symbol.usr`에 정점 ID를 담습니다. |
| `serve` | 미리 읽은 그래프 하나를 조회하는 MCP 도구와 리소스를 제공합니다. |
| `unused` | 관측 기간에 읽힌 기록이 없는 테이블·인덱스와 해석할 때 주의할 점을 보여 줍니다. |
| `stats` | 수집된 사용 통계와 수집 범위를 보여 줍니다. |
| `rules --config <path>` | TOML 규칙으로 의존 간선을 검사합니다. |
| `diff <old> <new>` | 그래프 스냅샷 두 개 또는 JSON/NDJSON 카탈로그 문서 두 개를 비교합니다. |
| `skill` | 코딩 에이전트를 위한 출력 계약과 사용 안내를 출력합니다. |
| `document-capabilities` | 지원하는 카탈로그 버전·필수 기능·전송 형식을 보고합니다. |

명령별 옵션은 `schemagraph <command> --help`로 확인하세요. `cycles`, `dead`, `rules`, `diff`에 `--strict`를 붙이면 순환·후보·규칙 위반·차이가 있을 때 보고서를 출력한 뒤 **1**을 반환합니다. `query`와 `impact`에서 이름을 찾지 못하면 **1**을, [`--format language-traversal`](ANALYSIS.md#trace-several-subjects-as-a-language-traversal-document)에서는 **64**를 반환합니다. 사용법이나 엔진 오류의 종료 코드는 **2**입니다.

`scan --inferred`는 외래 키가 선언되지 않은 `*_id` 참조를 이름으로 추정합니다. 선언된 외래 키가 우선합니다. 추정한 참조는 의존성 조회와 규칙 검사에서 제외합니다.

</details>

## 결과 읽기

- **앱에서 실행하는 SQL.** `--sql-dir`로 파일을 추가하거나 [dbt SQL과 쿼리 로그를 가져오세요](EXTERNAL-SQL.md). `--retain`으로 [앱의 진입점](ANALYSIS.md#declare-application-entry-points)을 지정할 수도 있습니다. DB만 스캔하면 외부 호출을 놓칠 수 있습니다.
- **미사용 후보.** `dead`는 보존 대상으로 지정한 객체에서 도달할 수 없는 뷰·물리화된 뷰·함수·프로시저·패키지를 찾습니다. 테이블은 제외합니다. 삭제를 검토하기 전에 외부 사용처를 확인하세요. 호출 대상이 모호하면 `dead`는 `candidates`의 각 대상을 호출한 것으로 간주하고, `query`와 `impact`는 대상이 확실한 경로만 따라갑니다.
- **사용 통계.** `usage`가 없으면 통계를 수집하지 못한 것입니다. `reads: 0`은 `since` 이후 관측한 읽기 횟수가 0이라는 뜻입니다. 통계 수집 여부와 관측 기간을 함께 확인하세요. PostgreSQL 루틴은 `reads`에 호출 횟수를 기록합니다. 스냅샷 비교에서는 통계 변화를 제외합니다.

컬럼 계보와 진단, 탐색 범위는 [분석 가이드](ANALYSIS.md)에, 실제 카탈로그와 대조한 SQL 사례는 [정확도 평가](ACCURACY.md)에 정리돼 있습니다.

## 아키텍처 규칙

`reporting`에서 `core`로 쓰는 작업을 금지하려면 아래 규칙을 `schemagraph.toml`로 저장하고 `schemagraph rules --config schemagraph.toml --strict`를 실행하세요.

```toml
[[rule]]
name = "reporting must not write to core"
from = "reporting.*"
to = "core.*"
kinds = ["writes"]
```

`*`는 점을 포함한 문자열과 일치하므로 컬럼까지 검사할 수 있습니다. `?`는 한 글자와 일치합니다. 객체 쌍마다 의존성 종류별로 한 번만 세려면 `--level object`를 사용하세요. `--level schema`에서는 패턴에 스키마 이름을 씁니다. `kinds`를 생략하면 모든 종류를 검사합니다. `checked: 0`은 실행한 규칙이 없다는 뜻입니다.

## 프로브

프로브는 메타데이터와 SQL 원문을 수집합니다. Rust 엔진은 SQL을 분석하고 그래프를 만들어 질의에 답합니다. JDBC로 수집할 수 있는 테이블·컬럼·키·인덱스·루틴은 드라이버에 따라 달라집니다. 본문과 사용 통계는 DB와 접근 권한에 따라 수집 범위가 달라집니다.

<details>
<summary>JDK 17과 Gradle로 JDBC 프로브 실행하기</summary>

```sh
gradle -p probe shadowJar
java -jar probe/build/libs/schemagraph-probe-all.jar \
    --url jdbc:sqlite:/path/to/database.db -o catalog.json
schemagraph scan --document catalog.json -o graph.json
```

외부 드라이버는 `--driver /path/to/driver.jar`로 지정하세요. 필요하면 `--driver-class`를 추가하세요. 사용자 이름은 `--user`로, 비밀번호는 `SG_DB_PASSWORD` 환경 변수로 전달합니다. `--schema app,reporting`으로 수집 범위를 제한할 수 있습니다. IBM 드라이버 설정은 [Db2 LUW·Informix 안내](IBM.md)를 참고하세요.

</details>

<details>
<summary>JVM 없이 Go 프로브 실행하기</summary>

[호환되는 Go 도구 체인](probe-go/go.mod)을 설치하고 `SG_DATABASE_URL`을 환경 변수로 설정하세요. 환경 변수에서 URL을 읽으면 명령줄 인자에 인증 정보가 노출되지 않습니다.

```sh
(cd probe-go && CGO_ENABLED=0 go build -o schemagraph-probe-go .)
./probe-go/schemagraph-probe-go --url-env SG_DATABASE_URL -o catalog.json
schemagraph scan --document catalog.json -o graph.json
```

`sqlite:`, `postgres://`, `mysql://`, `oracle://`, `sqlserver://` URL을 지원합니다. MySQL URL에 DB 이름이 있으면 해당 스키마만 수집합니다. `--schema`로 범위를 바꿀 수 있습니다.

</details>

<details>
<summary>카탈로그 형식과 출력 파일 보호</summary>

두 프로브 모두 기본값은 JSON과 카탈로그 버전 1입니다. 스키마 단위로 전송하려면 `--format ndjson`을, 생성 도구 정보와 필수 기능을 명시하려면 `--document-version 2`를 사용하세요. `scan --document`는 형식을 자동으로 판별하고 알 수 없는 필수 기능이나 불완전한 v2 스트림을 거부합니다. 정규화한 카탈로그와 그래프는 메모리에 남습니다. [카탈로그 명세](CATALOG.md)와 [메모리 측정 결과](PERFORMANCE.md)를 참고하세요.

두 프로브는 일반 파일을 쓸 때 대상 디렉터리에 임시 파일을 만들어 기록과 동기화를 마친 뒤 기존 파일을 교체합니다. 중간에 종료하면 기존 파일 옆에 임시 파일이 남을 수 있습니다. 원본 SQLite 파일과 그 `-wal`, `-shm` 파일은 출력 경로로 지정할 수 없습니다. 표준 출력은 `-o -`를 사용하세요. 파이프·장치·`/dev` 경로에는 이 보호가 적용되지 않습니다.

</details>

## 개발

```sh
cargo fmt --manifest-path engine/Cargo.toml --all -- --check
cargo build --manifest-path engine/Cargo.toml --locked
cargo test --manifest-path engine/Cargo.toml --locked
Scripts/verify-fixtures.sh
```

[CI 워크플로](.github/workflows/ci.yml)는 크레이트 패키징과 두 프로브, DB별 예제도 검증합니다. 로컬에서 DB 검사를 실행하려면 SQLite, PostgreSQL 도구, Docker, 프로브 빌드 도구가 필요합니다. 스크립트가 성공해도 건너뛴 검사에 대한 경고가 있는지 확인하세요.

[기여 안내](CONTRIBUTING.md)와 [에이전트 지침](AGENTS.md)을 먼저 읽어 보세요. 배경은 [설계](DESIGN.md), [구현 기록](HANDOFF.md), [경쟁 도구 분석](COMPETITIVE-ANALYSIS.md)을 참고하세요. 번역과 차이가 있으면 영어 원문을 기준으로 합니다.

## 라이선스

[MIT](LICENSE-MIT)와 [Apache-2.0](LICENSE-APACHE) 중 선택할 수 있습니다. 외부 드라이버에는 각 드라이버의 라이선스가 적용됩니다.
