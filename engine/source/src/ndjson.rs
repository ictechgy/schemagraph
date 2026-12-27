//! catalog document의 NDJSON(행 단위 JSON) 전송 형식.
//!
//! 단일 JSON 문서와 같은 정보를 담지만 레코드가 한 줄씩이어서, 큰 카탈로그를
//! 순차 전송할 수 있다. 현재 리더는 전체 문서를 메모리에 조립한다. 첫 줄은 반드시
//! `{"type":"document", ...}` 헤더이고, 이후 스키마마다 `schema` 행 하나와
//! 그 스키마의 `object`·`routine` 행들이 오며, 끝에 `limitations` 행이 온다.
//! 스트리밍 프로브는 마지막까지 한계를 모르므로 헤더의 limitations는 비어
//! 있고 트레일러가 진짜 목록을 싣는다 — 리더는 둘을 합집합으로 읽는다.
//!
//! 알 수 없는 레코드 타입은 조용히 건너뛰지 않고 오류로 거부한다 — 소비자가
//! "못 읽은 행이 있었는데 없는 척"하는 그래프를 믿게 만들면 안 되기 때문이다.

use serde_json::Value;

use crate::document::{CatalogDocument, DOCUMENT_VERSION};

/// 문서가 NDJSON 형식인지 판별한다. 첫 비어있지 않은 줄이 `type:"document"`를
/// 가진 JSON 객체이면 NDJSON으로 본다. 단일 JSON 문서는 이 판별을 통과하지
/// 못한다(그 문서엔 `type` 키가 없다).
pub fn is_ndjson_document(text: &str) -> bool {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .and_then(|l| serde_json::from_str::<Value>(l).ok())
        .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_owned))
        .as_deref()
        == Some("document")
}

/// NDJSON 텍스트를 CatalogDocument로 재조립한다. 헤더의 `version`은 단일 JSON
/// 경로와 같은 규칙으로 검사하고, `schema` 없이 온 `object`·`routine`이나
/// 알 수 없는 `type`은 오류다.
pub fn document_from_ndjson(text: &str) -> Result<CatalogDocument, String> {
    document_from_reader(std::io::Cursor::new(text.as_bytes()))
}

/// 한 레코드씩 타입으로 옮겨 전체 원문·Value 트리를 동시에 보관하지 않는다.
/// 그래프의 교차 참조를 위해 반환 문서 자체는 여전히 전체 카탈로그를 가진다.
pub fn document_from_reader(mut reader: impl std::io::BufRead) -> Result<CatalogDocument, String> {
    use crate::document::{unknown_field_paths, SchemaDoc};
    use std::collections::BTreeSet;

    let mut doc: Option<CatalogDocument> = None;
    let mut unknown = BTreeSet::new();
    let mut extra_notes = BTreeSet::new();
    let mut declared = BTreeSet::new();
    let mut trailer_seen = false;
    let mut version = 0;
    let mut number = 0;
    let mut line = String::new();
    loop {
        line.clear();
        number += 1;
        let read = reader.read_line(&mut line).map_err(|error| {
            format!("cannot read NDJSON line {number}: {error}; check the input stream")
        })?;
        if read == 0 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let mut record: Value = serde_json::from_str(&line)
            .map_err(|error| format!("invalid NDJSON at line {number}: {error}"))?;
        let kind = record
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("NDJSON line {number} has no record type"))?
            .to_owned();
        if doc.is_none() && kind != "document" {
            return Err("NDJSON must start with a document header".into());
        }
        if version == 2 && trailer_seen {
            return Err("catalog v2 NDJSON must end with exactly one limitations trailer".into());
        }
        match kind.as_str() {
            "document" => {
                if doc.is_some() {
                    return Err("NDJSON has more than one document header".into());
                }
                version = crate::codec::wire_version(&record)?;
                if record.get("schemas").is_some() || record.get("dependencies").is_some() {
                    return Err(
                        "NDJSON header cannot embed schemas or dependencies; emit data records"
                            .into(),
                    );
                }
                if let Some(features) = record.get("required_features").and_then(Value::as_array) {
                    declared.extend(features.iter().filter_map(Value::as_str).map(str::to_owned));
                }
                let fields = record
                    .as_object_mut()
                    .ok_or("NDJSON header must be an object")?;
                fields.remove("type");
                if version == 1 {
                    fields
                        .entry("reader")
                        .or_insert_with(|| Value::String("unknown".into()));
                }
                fields
                    .entry("limitations")
                    .or_insert_with(|| serde_json::json!([]));
                fields.insert("schemas".into(), serde_json::json!([]));
                unknown.extend(unknown_field_paths(&record));
                // 헤더의 필수 기능 이름·버전부터 검사하되 최종 한계 집계는 미룬다.
                doc = Some(crate::codec::decode_document(record)?);
            }
            "schema" => {
                let name = record
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or("NDJSON schema requires a name")?
                    .to_owned();
                let catalog = doc.as_mut().ok_or("NDJSON document header is missing")?;
                catalog.schemas.push(SchemaDoc {
                    name,
                    objects: Vec::new(),
                    routines: Vec::new(),
                });
                record_unknown_keys(&record, &["type", "name"], &mut extra_notes);
            }
            "object" | "routine" => {
                let catalog = doc.as_mut().ok_or("NDJSON document header is missing")?;
                let schema = catalog
                    .schemas
                    .last_mut()
                    .ok_or("NDJSON object/routine appeared before its schema")?;
                if let Some(owner) = record.get("schema") {
                    if owner.as_str() != Some(schema.name.as_str()) {
                        return Err(
                            "NDJSON record schema does not match the preceding schema record"
                                .into(),
                        );
                    }
                }
                record_unknown_keys(&record, &["type", "schema", "data"], &mut extra_notes);
                let data = record
                    .get_mut("data")
                    .ok_or("NDJSON object/routine requires data")?
                    .take();
                if version == 1
                    && kind == "routine"
                    && data.get("kind").and_then(Value::as_str) == Some("query")
                {
                    return Err("external query records require catalog v2".into());
                }
                let collection = if kind == "object" {
                    "objects"
                } else {
                    "routines"
                };
                // 레코드의 소유권을 옮겨 공통 미지 필드 탐색기를 쓰며 몸체 문자열은 복제하지 않는다.
                let mut schema_fields = serde_json::Map::new();
                schema_fields.insert(collection.into(), Value::Array(vec![data]));
                let mut wrapper = serde_json::json!({"version":1});
                wrapper["schemas"] = Value::Array(vec![Value::Object(schema_fields)]);
                unknown.extend(unknown_field_paths(&wrapper));
                let data = wrapper["schemas"][0][collection][0].take();
                if kind == "object" {
                    schema
                        .objects
                        .push(serde_json::from_value(data).map_err(|error| {
                            format!("invalid object at NDJSON line {number}: {error}")
                        })?);
                } else {
                    schema
                        .routines
                        .push(serde_json::from_value(data).map_err(|error| {
                            format!("invalid routine at NDJSON line {number}: {error}")
                        })?);
                }
            }
            "limitations" => {
                record_unknown_keys(&record, &["type", "data", "context"], &mut extra_notes);
                let data = record
                    .get_mut("data")
                    .ok_or("NDJSON limitations trailer requires data")?
                    .take();
                let items: Vec<String> = serde_json::from_value(data)
                    .map_err(|error| format!("invalid NDJSON limitations: {error}"))?;
                let catalog = doc.as_mut().ok_or("NDJSON document header is missing")?;
                catalog.limitations.extend(items);
                if let Some(context) = record.get_mut("context") {
                    let mut wrapper = serde_json::json!({"version":1,"context":context.take()});
                    unknown.extend(unknown_field_paths(&wrapper));
                    let context: crate::document::CollectionContext =
                        serde_json::from_value(wrapper["context"].take())
                            .map_err(|e| format!("invalid NDJSON collection context: {e}"))?;
                    crate::codec::validate_context(&context)?;
                    if let Some(header) = &catalog.context {
                        if header.source_id != context.source_id
                            || header.database != context.database
                            || header.schema_filter != context.schema_filter
                        {
                            return Err("NDJSON collection context identity or filters changed in the trailer".into());
                        }
                    }
                    catalog.context = Some(context);
                }
                trailer_seen = true;
            }
            "dependency" => {
                record_unknown_keys(&record, &["type", "data"], &mut extra_notes);
                let data = record
                    .get_mut("data")
                    .ok_or("NDJSON dependency requires data")?
                    .take();
                let mut wrapper = serde_json::json!({"version":1,"dependencies":[data]});
                unknown.extend(unknown_field_paths(&wrapper));
                let dependency = serde_json::from_value(wrapper["dependencies"][0].take())
                    .map_err(|e| format!("invalid dependency at NDJSON line {number}: {e}"))?;
                doc.as_mut()
                    .ok_or("NDJSON document header is missing")?
                    .dependencies
                    .push(dependency);
            }
            _ => {
                return Err(format!(
                    "unsupported NDJSON record type '{kind}'; upgrade the reader"
                ))
            }
        }
    }
    let mut catalog = doc.ok_or("NDJSON document header is missing")?;
    if !trailer_seen {
        if let Some(context) = &mut catalog.context {
            context.catalog_complete = false;
            catalog.limitations.push(
                "legacy NDJSON has no final trailer; catalog completeness is unverified".into(),
            );
        }
    }
    if version == 2 {
        if !trailer_seen {
            return Err("catalog v2 NDJSON is incomplete: limitations trailer is missing".into());
        }
        for feature in crate::codec::document_features(&catalog) {
            if !declared.contains(feature) {
                return Err(format!(
                    "catalog v2 uses '{feature}' without declaring it in required_features"
                ));
            }
        }
    }
    catalog.limitations.extend(extra_notes);
    Ok(crate::codec::finish_document(catalog, unknown))
}

fn record_unknown_keys(
    record: &Value,
    known: &[&str],
    notes: &mut std::collections::BTreeSet<String>,
) {
    if let Some(map) = record.as_object() {
        for key in map.keys().filter(|key| !known.contains(&key.as_str())) {
            notes.insert(format!("ignored NDJSON record field: {key}"));
        }
    }
}

/// CatalogDocument를 NDJSON 텍스트로 직렬화한다. 프로브가 출력하는 형식과
/// 같은 레이아웃이라 왕복(round-trip)이 성립해야 한다.
///
/// v1로 쓰되, v1이 담지 못하는 외부 query 레코드가 있으면 v2로 쓴다. 읽어 들인 문서를 다시 쓰는
/// 호출자가 버전을 고르지 않아도 어떤 문서에서든 멈추지 않게 한다.
pub fn document_to_ndjson(doc: &CatalogDocument) -> String {
    let needs_v2 = crate::codec::document_features(doc).contains("external-queries-v1");
    if needs_v2 && doc.reader.is_empty() {
        // v2는 빈 생산자 이름을 허용하지 않는다. 이름이 없었다는 사실을 그대로 적는다.
        let named = CatalogDocument {
            reader: "unknown".into(),
            ..doc.clone()
        };
        return render(&named, 2);
    }
    render(doc, if needs_v2 { 2 } else { DOCUMENT_VERSION })
}

fn render(doc: &CatalogDocument, version: u32) -> String {
    // 호출자가 문서의 기능에 맞는 지원 버전과 비지 않은 v2 생산자를 골랐고, 모든 필드는 JSON이 된다.
    document_to_ndjson_version(doc, version).expect("the chosen catalog version is supported")
}

/// 협상 메타데이터만 바꾸고 레코드의 의미는 동일하게 유지하는 v1/v2 출력이다.
pub fn document_to_ndjson_version(doc: &CatalogDocument, version: u32) -> Result<String, String> {
    if version == 1 && crate::codec::document_features(doc).contains("external-queries-v1") {
        return Err("external query records require document version 2".into());
    }
    let metadata = CatalogDocument {
        context: doc.context.clone(),
        dependencies: Vec::new(),
        version: DOCUMENT_VERSION,
        dialect: doc.dialect.clone(),
        reader: doc.reader.clone(),
        schemas: Vec::new(),
        limitations: Vec::new(),
    };
    let mut header = crate::codec::document_to_value(&metadata, version)?;
    // 위 함수는 CatalogDocument 구조체를 JSON 객체로 직렬화한다.
    header
        .as_object_mut()
        .expect("catalog header is an object")
        .remove("schemas");
    header["type"] = serde_json::json!("document");
    header["limitations"] = serde_json::json!([]);
    if version == 2 {
        header["required_features"] = serde_json::json!(crate::codec::document_features(doc));
    }
    let mut output = String::new();
    append_record(&mut output, header)?;
    for schema in &doc.schemas {
        append_record(
            &mut output,
            serde_json::json!({"type":"schema", "name":schema.name}),
        )?;
        for object in &schema.objects {
            append_record(
                &mut output,
                serde_json::json!({"type":"object", "schema":schema.name, "data":object}),
            )?;
        }
        for routine in &schema.routines {
            append_record(
                &mut output,
                serde_json::json!({"type":"routine", "schema":schema.name, "data":routine}),
            )?;
        }
    }
    for dependency in &doc.dependencies {
        append_record(
            &mut output,
            serde_json::json!({"type":"dependency","data":dependency}),
        )?;
    }
    append_record(
        &mut output,
        serde_json::json!({"type":"limitations", "data":doc.limitations}),
    )?;
    Ok(output)
}

fn append_record(output: &mut String, record: Value) -> Result<(), String> {
    output.push_str(&serde_json::to_string(&record).map_err(|error| error.to_string())?);
    output.push('\n');
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{ColumnDoc, ObjectDoc, SchemaDoc};

    #[test]
    fn external_queries_are_written_as_v2_instead_of_panicking() {
        for reader in ["cli", ""] {
            let mut doc = sample_doc();
            doc.reader = reader.into();
            doc.schemas[0].routines.push(crate::document::RoutineDoc {
                name: "query_61".into(),
                kind: "query".into(),
                language: Some("sql".into()),
                body: Some("SELECT 1".into()),
                signature: None,
                usage: None,
                member_of: None,
                source: Some("a.sql".into()),
            });
            let text = document_to_ndjson(&doc);
            let read = document_from_reader(text.as_bytes()).unwrap();
            assert_eq!(read.schemas, doc.schemas);
        }
    }

    fn sample_doc() -> CatalogDocument {
        CatalogDocument {
            context: None,
            dependencies: Vec::new(),
            version: DOCUMENT_VERSION,
            dialect: "sqlite".into(),
            reader: "probe-jdbc".into(),
            schemas: vec![SchemaDoc {
                name: "main".into(),
                objects: vec![ObjectDoc {
                    name: "t".into(),
                    kind: "table".into(),
                    columns: vec![ColumnDoc {
                        name: "id".into(),
                        data_type: "INTEGER".into(),
                        nullable: false,
                        default: None,
                        ordinal: 1,
                        pk_position: 1,
                    }],
                    constraints: vec![],
                    indexes: vec![],
                    triggers: vec![],
                    body: None,
                    usage: None,
                }],
                routines: vec![],
            }],
            limitations: vec!["x 한계".into()],
        }
    }

    #[test]
    fn ndjson_round_trip() {
        let doc = sample_doc();
        let text = document_to_ndjson(&doc);
        assert!(is_ndjson_document(&text));
        let back = document_from_ndjson(&text).unwrap();
        assert_eq!(back, doc);
    }

    #[test]
    fn single_json_is_not_ndjson() {
        let json = serde_json::to_string(&sample_doc()).unwrap();
        assert!(!is_ndjson_document(&json));
    }

    #[test]
    fn ndjson_rejects_unknown_record_type() {
        let text = concat!(
            "{\"type\":\"document\",\"version\":1,\"dialect\":\"sqlite\",\"reader\":\"x\",\"limitations\":[]}\n",
            "{\"type\":\"schema\",\"name\":\"main\"}\n",
            "{\"type\":\"wat\",\"data\":{}}\n",
        );
        let err = document_from_ndjson(text).unwrap_err();
        assert!(err.contains("wat"), "{err}");
    }

    #[test]
    fn ndjson_rejects_object_before_schema() {
        let text = concat!(
            "{\"type\":\"document\",\"version\":1,\"dialect\":\"sqlite\",\"reader\":\"x\",\"limitations\":[]}\n",
            "{\"type\":\"object\",\"schema\":\"main\",\"data\":{\"name\":\"t\",\"kind\":\"table\",\"columns\":[],\"constraints\":[],\"indexes\":[],\"triggers\":[]}}\n",
        );
        assert!(document_from_ndjson(text).is_err());
    }

    #[test]
    fn ndjson_rejects_wrong_version() {
        let text = "{\"type\":\"document\",\"version\":99,\"dialect\":\"sqlite\",\"reader\":\"x\",\"limitations\":[]}\n";
        assert!(document_from_ndjson(text).is_err());
    }

    #[test]
    fn ndjson_contexts_follow_the_same_rules_as_json() {
        let read = |header: &str, trailer: &str| {
            document_from_ndjson(&format!(
                concat!(
                    "{{\"type\":\"document\",\"version\":1,\"dialect\":\"mysql\",\"reader\":\"x\",",
                    "\"limitations\":[]{}}}\n",
                    "{{\"type\":\"schema\",\"name\":\"main\"}}\n",
                    "{{\"type\":\"limitations\",\"data\":[]{}}}\n",
                ),
                header, trailer
            ))
        };
        for (value, accepted) in [(0, true), (1, true), (2, true), (3, false), (255, false)] {
            let context = format!(
                ",\"context\":{{\"source_id\":\"x\",\"catalog_complete\":true,\"lower_case_table_names\":{value}}}"
            );
            assert_eq!(read(&context, "").is_ok(), accepted, "header {value}");
            let trailer = read("", &context);
            assert_eq!(trailer.is_ok(), accepted, "trailer {value}: {trailer:?}");
        }
        let error = read(",\"required_features\":[\"usage-v1\"]", "").unwrap_err();
        assert!(error.contains("required_features"), "{error}");
    }

    #[test]
    fn ndjson_trailer_limitations() {
        // 스트리밍 정본 — 헤더는 비어 있고 트레일러가 진짜 목록을 싣는다.
        // 헤더·트레일러는 합집합으로 정렬·중복 제거된다.
        let text = concat!(
            "{\"type\":\"document\",\"version\":1,\"dialect\":\"sqlite\",\"reader\":\"x\",\"limitations\":[\"b\",\"a\"]}\n",
            "{\"type\":\"schema\",\"name\":\"main\"}\n",
            "{\"type\":\"limitations\",\"data\":[\"b\",\"c\"]}\n",
        );
        let doc = document_from_ndjson(text).unwrap();
        assert_eq!(
            doc.limitations,
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
    }
}
