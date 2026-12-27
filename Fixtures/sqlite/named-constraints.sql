-- schemagraph 검증 fixture: 이름 있는 PK·FK, 같은 대상 FK, 다중 컬럼 FK, 인용·대소문자,
-- WITHOUT ROWID, DDL 안의 주석. Scripts/verify-fixtures.sh가 세 수집기(네이티브·Go·JDBC)의
-- 참조 관계가 같은지 본다. 제약 이름은 수집기마다 규칙이 다르다 — JDBC는 DDL에 선언한
-- 이름을, 네이티브·Go는 {table}_pk·{table}_fk_{id}를 쓴다. 이름이 없으면 셋이 같다.
-- probe의 SQLiteConstraintsTest도 이 파일로 드라이버 메타데이터와 같은 PK를 내는지 본다.

CREATE TABLE accounts (
    id INTEGER,
    region TEXT NOT NULL,
    CONSTRAINT pk_accounts PRIMARY KEY (id)
);

CREATE TABLE "Regions" (
    "Code" TEXT,
    "Zone" TEXT,
    CONSTRAINT "pk_Regions" PRIMARY KEY ("Code", "Zone")
) WITHOUT ROWID;

CREATE TABLE invoices (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL,
    approver_id INTEGER,
    region_code TEXT,
    region_zone TEXT,
    -- 같은 대상(accounts)으로 가는 이름 있는 참조 두 개
    CONSTRAINT fk_invoices_account FOREIGN KEY (account_id) REFERENCES accounts(id),
    CONSTRAINT fk_invoices_approver FOREIGN KEY (approver_id) REFERENCES accounts(id),
    /* 다중 컬럼, 인용·대소문자 혼합 */
    CONSTRAINT "fk_invoices_Region"
        FOREIGN KEY (region_code, region_zone) REFERENCES "Regions"("Code", "Zone")
);

-- 같은 대상으로 가는 이름 없는 참조 두 개는 서로 다른 제약이다.
CREATE TABLE invoice_lines (
    invoice_id INTEGER NOT NULL REFERENCES invoices(id),
    line_no INTEGER NOT NULL,
    reviewer_id INTEGER REFERENCES accounts(id),
    second_reviewer_id INTEGER REFERENCES accounts(id),
    PRIMARY KEY (invoice_id, line_no)
);

-- 같은 부모를 가리키는 복합 FK 둘. 대상 컬럼을 생략한 쪽은 부모의 키 순서(a, z)로 풀려야 한다.
CREATE TABLE "pairs" (z INTEGER, a INTEGER, PRIMARY KEY (a, z));
CREATE TABLE pair_uses (
    x INTEGER, y INTEGER, u INTEGER, v INTEGER, s INTEGER, t INTEGER, q INTEGER, w INTEGER,
    FOREIGN KEY (x, y) REFERENCES "pairs",
    FOREIGN KEY (u, v) REFERENCES "pairs",
    FOREIGN KEY (s, t) REFERENCES "pairs"(z, a),
    FOREIGN KEY (q, w) REFERENCES "pairs"(a, z)
);

-- 선언한 이름이 이름 없는 FK의 자동 이름과 같다. 두 FK의 이름이 겹치면 한쪽의 변경이 비교에서 사라진다.
CREATE TABLE reserved_uses (
    x INTEGER, y INTEGER, u INTEGER, v INTEGER,
    CONSTRAINT reserved_uses_fk_0 FOREIGN KEY (x, y) REFERENCES "Regions"("Code", "Zone"),
    FOREIGN KEY (u, v) REFERENCES "pairs"
);

-- 같은 컬럼의 FK 둘. 이름은 자식 컬럼이 아니라 대상까지 같은 선언의 것이다.
CREATE TABLE shared_uses (
    x INTEGER,
    FOREIGN KEY (x) REFERENCES accounts(id),
    CONSTRAINT shared_uses_invoice FOREIGN KEY (x) REFERENCES invoices(id)
);

-- 기본값 문자열과 인용한 제약 이름 속의 선언 문구는 FK가 아니다. 진짜 선언의 이름이 그대로 남아야 이름 변경이 드러난다.
CREATE TABLE quoted_uses (
    x INTEGER,
    hint TEXT DEFAULT 'FOREIGN KEY (x) REFERENCES accounts(id)',
    CONSTRAINT "ghost FOREIGN KEY (x) REFERENCES accounts(id)" CHECK (x > 0),
    CONSTRAINT quoted_uses_account FOREIGN KEY (x) REFERENCES accounts(id)
);
