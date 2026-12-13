//! `GET /api/v1/schema`: the registry's settings as a JSON Schema keyed by scope (`web/README.md`).
//! Defaults are this server's effective global values, because the page cannot see `config.toml`.

use std::collections::BTreeSet;

use lighter_core::cascade::Scope;
use lighter_core::session::Engine;
use lighter_plugin_sdk::{ParamDef, ParamKind, ParamValue};
use serde_json::{Map, Value, json};

use crate::settings::OUTPUT_KEY;

pub(crate) fn document(engine: &Engine) -> Value {
    let registry = engine.registry();
    let doc = engine.schema();
    let mut scopes = Map::new();

    let all: Map<String, Value> = doc
        .common
        .iter()
        .filter(|d| d.key != OUTPUT_KEY)
        .map(|d| (d.key.to_owned(), param(engine, Scope::All, d)))
        .collect();
    scopes.insert(
        "all".into(),
        json!({ "x-lighter-scope": "all", "title": "All files", "type": "object", "properties": all }),
    );

    for group in registry.groups() {
        let scope = Scope::Group(group.index);
        let extensions: BTreeSet<&str> =
            doc.codecs.iter().filter(|c| c.group == group.id).flat_map(|c| c.extensions.iter().copied()).collect();
        let props: Map<String, Value> = group
            .schema
            .iter()
            .filter(|d| d.key != OUTPUT_KEY)
            .map(|d| (d.key.to_owned(), param(engine, scope, d)))
            .collect();
        scopes.insert(
            group.id.to_owned(),
            json!({
                "x-lighter-scope": "group",
                "x-lighter-index": group.index,
                "title": group.display_name,
                "x-lighter-tint": group.tint,
                "x-lighter-extensions": extensions,
                "type": "object",
                "properties": props,
            }),
        );
    }

    for codec in &doc.codecs {
        let Some(info) = registry.codec_by_id(codec.id) else { continue };
        let scope = Scope::Codec(info.index);
        let props: Map<String, Value> = codec
            .params
            .iter()
            .filter(|d| d.key != OUTPUT_KEY)
            .map(|d| (d.key.to_owned(), param(engine, scope, d)))
            .collect();
        scopes.insert(
            codec.id.to_owned(),
            json!({
                "x-lighter-scope": "codec",
                "x-lighter-group": codec.group,
                "title": codec.display_name,
                "x-lighter-extensions": codec.extensions,
                "type": "object",
                "properties": props,
            }),
        );
    }

    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Lighter settings",
        "type": "object",
        "properties": scopes,
    })
}

fn param(engine: &Engine, scope: Scope, def: &ParamDef) -> Value {
    let value = engine.global_lookup(scope, def.key).map_or_else(|| def.default_value(), |l| l.value);
    let mut node = match def.kind {
        ParamKind::Enum { options, .. } => {
            let slugs = def.option_slugs();
            let default = match value {
                ParamValue::Enum(i) => slugs.get(i as usize).cloned(),
                _ => None,
            };
            json!({ "type": "string", "enum": slugs, "x-lighter-labels": options, "default": default })
        }
        ParamKind::Number { min, max, step, unit, .. } => {
            let integer = step >= 1.0 && step.fract() == 0.0 && min.fract() == 0.0;
            let mut n = json!({
                "type": if integer { "integer" } else { "number" },
                "minimum": number(min),
                "maximum": number(max),
                "default": match value { ParamValue::Number(v) => number(v), _ => Value::Null },
            });
            if step > 0.0 {
                n["multipleOf"] = number(step);
            }
            if !unit.is_empty() {
                n["x-lighter-unit"] = json!(unit);
            }
            n
        }
        ParamKind::ByteSize { .. } => {
            let default = match value {
                ParamValue::ByteSize(b) => json!(b),
                ParamValue::Number(_) if def.key == "max_size" => json!(def.display(value)),
                _ => Value::Null,
            };
            let mut n =
                json!({ "type": ["integer", "null"], "minimum": 1, "x-lighter-kind": "byte_size", "default": default });
            if def.key == "max_size" {
                n["type"] = json!(["integer", "null", "string"]);
                n["pattern"] = json!("^([1-9][0-9]?|100)%$");
            }
            n
        }
        ParamKind::Bool { .. } => {
            json!({ "type": "boolean", "default": matches!(value, ParamValue::Bool(true)) })
        }
    };
    node["title"] = json!(def.label);
    if !def.help.is_empty() {
        node["description"] = json!(def.help);
    }
    node
}

/// Whole numbers as JSON integers (`90`, not `90.0`).
fn number(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 9.0e15 { json!(v as i64) } else { json!(v) }
}
