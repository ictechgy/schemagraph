//! 명시한 논리 DB와 수집 범위로 권한 부족·필터 변경을 실제 DROP과 구분한다.

use crate::document::{CatalogDocument, CollectionContext};

/// 논리 이름만 받아 인증정보가 포함된 URL의 저장을 막는다.
pub fn validate_source_id(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-./".contains(&b))
    {
        return Err("source id must be a nonempty logical label using letters, digits, _, -, ., or /; do not supply a connection URL".into());
    }
    Ok(())
}

/// 입력 스냅샷을 실제로 필터링하며 기존에 알려진 불완전 상태를 지우지 않는다.
pub fn annotate(
    doc: &mut CatalogDocument,
    source_id: Option<&str>,
    schemas: &[String],
) -> Result<(), String> {
    if let Some(id) = source_id {
        validate_source_id(id)?;
    }
    let mut filter = schemas.to_vec();
    filter.sort();
    filter.dedup();
    let missing: Vec<_> = filter
        .iter()
        .filter(|name| !doc.schemas.iter().any(|schema| &schema.name == *name))
        .cloned()
        .collect();
    if !filter.is_empty() {
        for name in &missing {
            doc.limitations.push(format!(
                "requested schema '{name}' was not collected; verify existence and metadata permissions"
            ));
        }
        if !missing.is_empty() {
            doc.limitations.sort();
            doc.limitations.dedup();
        }
        doc.schemas.retain(|s| filter.contains(&s.name));
        doc.dependencies
            .retain(|d| filter.contains(&d.source.schema));
    }
    if source_id.is_none() && filter.is_empty() {
        return Ok(());
    }
    // 수집기가 완전하다고 말하지 않은 문서다. 한계 목록이 비었다는 것은 신고할 것이 없었다는 뜻이지
    // 다 읽었다는 증명이 아니다 — 여기서 true로 만들면 출처 라벨 하나로 "없는 테이블"이 확정된다.
    let context = doc.context.get_or_insert_with(|| CollectionContext {
        source_id: String::new(),
        database: None,
        schema_filter: None,
        catalog_complete: false,
        lower_case_table_names: None,
        collation: None,
    });
    if let Some(id) = source_id {
        context.source_id = id.to_owned();
    }
    if !missing.is_empty() {
        context.catalog_complete = false;
    }
    if !filter.is_empty() {
        if let Some(previous) = &context.schema_filter {
            if filter.iter().any(|s| !previous.contains(s)) {
                context.catalog_complete = false;
            }
        }
        context.schema_filter = Some(filter);
    }
    Ok(())
}

/// 비교할 수 없는 이유를 모두 반환한다. 컨텍스트 부재를 같은 DB라고 추정하지 않는다.
pub fn comparison_notes(before: &CatalogDocument, after: &CatalogDocument) -> Vec<String> {
    let mut notes = Vec::new();
    if before.dialect != after.dialect {
        notes.push("snapshot dialects differ".into());
    }
    if before.reader != after.reader {
        notes.push("snapshot producers differ; metadata normalization may differ".into());
    }
    match (&before.context, &after.context) {
        (Some(a), Some(b)) => {
            if a.source_id.is_empty() || b.source_id.is_empty() {
                notes.push(
                    "snapshot logical source identity is missing; scan with --source-id".into(),
                );
            } else if a.source_id != b.source_id {
                notes.push("snapshot logical source identities differ".into());
            }
            if a.database != b.database
                || a.database.as_deref().is_none_or(str::is_empty)
                || b.database.as_deref().is_none_or(str::is_empty)
            {
                notes.push("snapshot database identities differ or one is unavailable".into());
            }
            if a.schema_filter != b.schema_filter {
                notes.push("snapshot schema collection filters differ".into());
            }
            if !a.catalog_complete || !b.catalog_complete {
                notes.push("one or both snapshots report incomplete catalog collection".into());
            }
        }
        _ => notes.push(
            "snapshot collection context is unavailable; capture both documents with --source-id"
                .into(),
        ),
    }
    notes.sort();
    notes.dedup();
    notes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 라벨을 붙이는 일은 관측을 늘리지 않는다. 수집기가 말한 값만 유지한다.
    #[test]
    fn a_source_label_does_not_prove_a_complete_catalog() {
        let document = |context: Option<serde_json::Value>| -> CatalogDocument {
            let mut value = serde_json::json!({
                "version": 1, "dialect": "postgres", "reader": "test",
                "limitations": [], "schemas": [{"name": "s", "objects": [], "routines": []}]
            });
            if let Some(context) = context {
                value["context"] = context;
            }
            serde_json::from_value(value).unwrap()
        };
        let complete = |mut document: CatalogDocument, schemas: &[String]| {
            annotate(&mut document, Some("billing"), schemas).unwrap();
            document.context.unwrap().catalog_complete
        };
        assert!(!complete(document(None), &[]));
        assert!(!complete(document(None), &["s".to_owned()]));
        for declared in [true, false] {
            let context = serde_json::json!({"source_id": "x", "catalog_complete": declared});
            assert_eq!(complete(document(Some(context)), &[]), declared);
        }
    }

    fn document(database: Option<&str>) -> CatalogDocument {
        CatalogDocument {
            version: 1,
            dialect: "postgres".into(),
            reader: "native-sqlx".into(),
            schemas: vec![],
            dependencies: vec![],
            limitations: vec![],
            context: Some(CollectionContext {
                source_id: "production".into(),
                database: database.map(str::to_owned),
                schema_filter: None,
                catalog_complete: true,
                lower_case_table_names: None,
                collation: None,
            }),
        }
    }

    #[test]
    fn same_logical_source_does_not_hide_a_changed_database() {
        let before = document(Some("billing"));
        assert!(!comparison_notes(&before, &document(Some("analytics"))).is_empty());
        assert!(!comparison_notes(&before, &document(None)).is_empty());
        assert!(comparison_notes(&before, &before).is_empty());
    }

    #[test]
    fn requested_but_uncollected_schema_is_not_a_complete_empty_snapshot() {
        let mut doc = document(Some("billing"));
        annotate(&mut doc, None, &["private".into()]).unwrap();
        assert!(!doc.context.as_ref().unwrap().catalog_complete);
        assert_eq!(doc.limitations.len(), 1);
        assert!(doc.limitations[0].contains("private"));
    }
}
