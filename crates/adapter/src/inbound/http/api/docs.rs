//! The docs page: the spec rendered on the server as plain HTML, no script and no third-party
//! assets (poe-queue ADR 0004). Everything on it comes from the generated spec.

use askama::Template;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use super::cache::{self, Cache};
use super::error::Kind;
use super::openapi::spec;

#[derive(Template)]
#[template(path = "pages/api_docs.html")]
struct Docs {
    title: String,
    version: String,
    intro: Vec<String>,
    tags: Vec<TagView>,
    problems: Vec<ProblemView>,
    schemas: Vec<SchemaView>,
}

struct TagView {
    name: String,
    description: String,
    ops: Vec<OpView>,
}

struct OpView {
    method: String,
    path: String,
    anchor: String,
    summary: String,
    description: Vec<String>,
    params: Vec<ParamView>,
    body: Option<String>,
    responses: Vec<ResponseView>,
    curl: String,
}

struct ParamView {
    name: String,
    location: String,
    ty: String,
    required: bool,
    description: String,
}

struct ResponseView {
    status: String,
    schema: Option<String>,
    description: String,
}

struct ProblemView {
    name: &'static str,
    status: u16,
    title: &'static str,
}

struct SchemaView {
    name: String,
    description: String,
    variants: String,
    values: String,
    fields: Vec<FieldView>,
}

struct FieldView {
    name: String,
    ty: String,
    required: bool,
    description: String,
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn ref_name(value: &Value) -> Option<String> {
    value
        .get("$ref")?
        .as_str()?
        .rsplit('/')
        .next()
        .map(str::to_string)
}

/// A schema in a few words: `integer`, `[Listing]`, `string | null`, `a | b`.
fn type_of(schema: &Value) -> String {
    if let Some(name) = ref_name(schema) {
        return name;
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(options) = schema.get(key).and_then(Value::as_array) {
            return options.iter().map(type_of).collect::<Vec<_>>().join(" | ");
        }
    }
    let base = match schema.get("type") {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(ts)) => ts
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" | "),
        _ => String::new(),
    };
    if base.starts_with("array") {
        let item = schema.get("items").map_or_else(String::new, type_of);
        return format!("[{item}]");
    }
    base
}

fn paragraphs(value: &Value) -> Vec<String> {
    text(value, "description")
        .split("\n\n")
        .map(|p| p.replace('\n', " "))
        .filter(|p| !p.is_empty())
        .collect()
}

/// One copyable `curl` per operation, keyed by its id.
fn curl(operation_id: &str) -> &'static str {
    match operation_id {
        "register_search" => concat!(
            "curl -X POST \"$BASE/api/v1/searches\" -H 'content-type: application/json' \\\n",
            "  -d '{\"link\": \"https://www.pathofexile.com/trade2/search/poe2/Standard/abc123\"}'"
        ),
        "get_search" => concat!(
            "curl \"$BASE/api/v1/searches/",
            "0123456789abcdef0123456789abcdef",
            "?unit=divine\""
        ),
        "get_listings" => concat!(
            "curl \"$BASE/api/v1/searches/",
            "0123456789abcdef0123456789abcdef",
            "/listings\""
        ),
        "get_history" => concat!(
            "curl \"$BASE/api/v1/searches/",
            "0123456789abcdef0123456789abcdef",
            "/history?from=1767225600&to=1767484800&resolution=1h&unit=base\""
        ),
        "get_latest" => concat!(
            "curl \"$BASE/api/v1/latest?ids=",
            "0123456789abcdef0123456789abcdef",
            "&spark=24\""
        ),
        "list_leagues" => "curl \"$BASE/api/v1/leagues?realm=poe2\"",
        "browse_league" => {
            "curl \"$BASE/api/v1/leagues/poe2/Standard/searches?sort=recent&limit=20\""
        }
        _ => "",
    }
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn entries<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = (&'a String, &'a Value)> {
    value
        .get(key)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
}

/// The shared response a `$ref` names, or the response itself.
fn resolved<'a>(spec: &'a Value, response: &'a Value) -> &'a Value {
    response
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix('#'))
        .and_then(|pointer| spec.pointer(pointer))
        .unwrap_or(response)
}

fn operations(spec: &Value, tag: &str) -> Vec<OpView> {
    let mut ops = Vec::new();
    for (path, item) in entries(spec, "paths") {
        for method in ["get", "post"] {
            let Some(op) = item.get(method) else { continue };
            if !array(op, "tags").iter().any(|t| t.as_str() == Some(tag)) {
                continue;
            }
            let id = text(op, "operationId");
            ops.push(OpView {
                method: method.to_uppercase(),
                path: path.clone(),
                anchor: format!("op-{id}"),
                summary: text(op, "summary"),
                description: paragraphs(op),
                params: array(op, "parameters")
                    .iter()
                    .map(|p| ParamView {
                        name: text(p, "name"),
                        location: text(p, "in"),
                        ty: p.get("schema").map_or_default(type_of),
                        required: p.get("required").and_then(Value::as_bool).unwrap_or(false),
                        description: text(p, "description"),
                    })
                    .collect(),
                body: op
                    .pointer("/requestBody/content/application~1json/schema")
                    .and_then(ref_name),
                responses: entries(op, "responses")
                    .map(|(status, r)| (status, resolved(spec, r)))
                    .map(|(status, r)| ResponseView {
                        status: status.clone(),
                        schema: r
                            .get("content")
                            .and_then(Value::as_object)
                            .and_then(|c| c.values().next())
                            .and_then(|c| c.get("schema"))
                            .and_then(ref_name),
                        description: text(r, "description"),
                    })
                    .collect(),
                curl: curl(&id).to_string(),
            });
        }
    }
    ops
}

fn schemas(spec: &Value) -> Vec<SchemaView> {
    let components = spec.pointer("/components").unwrap_or(&Value::Null);
    entries(components, "schemas")
        .map(|(name, schema)| {
            let required: Vec<&str> = array(schema, "required")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            SchemaView {
                name: name.clone(),
                description: text(schema, "description"),
                variants: array(schema, "oneOf")
                    .iter()
                    .map(type_of)
                    .collect::<Vec<_>>()
                    .join(" or "),
                values: array(schema, "enum")
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" | "),
                fields: entries(schema, "properties")
                    .map(|(field, s)| FieldView {
                        name: field.clone(),
                        ty: type_of(s),
                        required: required.contains(&field.as_str()),
                        description: text(s, "description"),
                    })
                    .collect(),
            }
        })
        .collect()
}

pub async fn page(headers: HeaderMap) -> Response {
    let Ok(spec) = serde_json::to_value(spec()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let tags = array(&spec, "tags")
        .iter()
        .map(|t| TagView {
            name: text(t, "name"),
            description: text(t, "description"),
            ops: operations(&spec, &text(t, "name")),
        })
        .collect();
    let docs = Docs {
        title: spec
            .pointer("/info/title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        version: spec
            .pointer("/info/version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        intro: paragraphs(&spec["info"]),
        tags,
        problems: Kind::ALL
            .iter()
            .map(|k| ProblemView {
                name: k.name(),
                status: k.status().as_u16(),
                title: k.title(),
            })
            .collect(),
        schemas: schemas(&spec),
    };
    match docs.render() {
        Ok(html) => cache::document(&headers, html, "text/html; charset=utf-8", Cache::Medium),
        Err(error) => {
            tracing::error!(%error, "template render failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
