//! OpenAPI 文档契约测试：版本、路径覆盖、`$ref` 完整性、安全方案与幂等性。

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::Value;

fn build() -> Value {
    fg_server::openapi::build_openapi()
}

/// 递归收集所有 `$ref` 值。
fn collect_refs(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                if key == "$ref" {
                    if let Some(reference) = item.as_str() {
                        out.push(reference.to_string());
                    }
                } else {
                    collect_refs(item, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(item, out);
            }
        }
        _ => {}
    }
}

fn component_names(document: &Value) -> BTreeSet<String> {
    document["components"]["schemas"]
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default()
}

#[test]
fn openapi_version_and_path_count() {
    let document = build();
    assert_eq!(document["openapi"], "3.0.3");
    assert_eq!(document["info"]["title"], "FireGuard API");
    assert_eq!(document["info"]["version"], "3.0.0");
    let paths = document["paths"].as_object().expect("paths 必须是对象");
    assert!(
        paths.len() >= 20,
        "paths 数量应 >= 20，实际 {}",
        paths.len()
    );
}

#[test]
fn all_refs_resolve_to_components_schemas() {
    let document = build();
    let names = component_names(&document);
    assert!(!names.is_empty(), "components.schemas 不能为空");

    let mut refs = Vec::new();
    collect_refs(&document, &mut refs);
    assert!(!refs.is_empty(), "文档中应存在 $ref");

    for reference in refs {
        let name = reference
            .strip_prefix("#/components/schemas/")
            .unwrap_or_else(|| panic!("非法 $ref：{reference}"));
        assert!(
            names.contains(name),
            "$ref 指向不存在的 schema：{reference}"
        );
    }
}

#[test]
fn key_paths_and_security_schemes_exist() {
    let document = build();
    let paths = document["paths"].as_object().expect("paths 必须是对象");
    for path in [
        "/auth/login",
        "/auth/me",
        "/auth/media-ticket",
        "/tasks",
        "/tasks/{task_id}",
        "/tasks/{task_id}/execute",
        "/tasks/{task_id}/stop",
        "/tasks/{task_id}/models",
        "/tasks/{task_id}/detection-config",
        "/tasks/{task_id}/result",
        "/tasks/{task_id}/detection-records",
        "/tasks/{task_id}/detection-events",
        "/tasks/{task_id}/videos",
        "/models",
        "/alerts",
        "/alerts/{alert_id}/ack",
        "/alerts/{alert_id}/investigate",
        "/alerts/{alert_id}/resolve",
        "/rules",
        "/users",
        "/organizations",
        "/workers",
        "/scheduler/assignments",
        "/scheduler/pending",
        "/scheduler/failover",
        "/audit-logs",
        "/audit-logs/verify",
        "/health/ready",
        "/metrics",
    ] {
        assert!(paths.contains_key(path), "缺少关键路径：{path}");
    }

    let schemes = &document["components"]["securitySchemes"];
    assert!(schemes["bearerAuth"].is_object(), "缺少 bearerAuth");
    assert!(schemes["cookieAuth"].is_object(), "缺少 cookieAuth");
    assert_eq!(schemes["cookieAuth"]["in"], "cookie");
    assert_eq!(schemes["cookieAuth"]["name"], "fg_token");
}

#[test]
fn every_operation_has_summary_and_responses() {
    let document = build();
    let paths = document["paths"].as_object().expect("paths 必须是对象");
    for (path, item) in paths {
        let operations = item.as_object().expect("path item 必须是对象");
        assert!(!operations.is_empty(), "{path} 没有方法");
        for (method, operation) in operations {
            assert!(
                operation["summary"].is_string(),
                "{method} {path} 缺少 summary"
            );
            assert!(
                operation["responses"].is_object(),
                "{method} {path} 缺少 responses"
            );
        }
    }
}

#[test]
fn generation_is_deterministic() {
    assert_eq!(build(), build(), "连续两次生成的文档必须完全一致");
}

#[test]
fn committed_document_is_up_to_date() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("docs")
        .join("api")
        .join("openapi.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        panic!(
            "缺少生成物 {}，请运行 cargo run -p fg-server --example gen_openapi",
            path.display()
        );
    };
    let committed: Value = serde_json::from_str(&text).expect("已提交的 openapi.json 必须可解析");
    assert_eq!(
        committed,
        build(),
        "docs/api/openapi.json 与代码不一致，请重新运行 gen_openapi"
    );
}
