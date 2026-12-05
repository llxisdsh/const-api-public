use std::collections::BTreeSet;
use std::fmt;

use serde_json::{Map, Value};

const MAX_SCHEMA_DEPTH: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SchemaError {
    code: &'static str,
    path: String,
    message: String,
}

impl SchemaError {
    fn new(code: &'static str, path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code,
            path: path.into(),
            message: message.into(),
        }
    }

    pub(crate) const fn code(&self) -> &'static str {
        self.code
    }
}

impl fmt::Display for SchemaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} at {}: {}",
            self.code, self.path, self.message
        )
    }
}

impl std::error::Error for SchemaError {}

pub(crate) fn canonicalize_schema(schema: &Value) -> Result<Value, SchemaError> {
    if schema.is_boolean() {
        return Ok(schema.clone());
    }
    if !schema.is_object() {
        return Err(SchemaError::new(
            "schema_not_object",
            "$",
            "schema root must be an object",
        ));
    }
    canonicalize_value(schema, "$", 0)
}

pub(crate) fn canonicalize_tool_schema(schema: &Value) -> Result<Value, SchemaError> {
    let canonical = canonicalize_schema(schema)?;
    let object_root = match canonical.get("type") {
        None => true,
        Some(Value::String(kind)) => kind == "object",
        Some(Value::Array(kinds)) => {
            kinds.len() == 1 && kinds.first().and_then(Value::as_str) == Some("object")
        }
        _ => false,
    };
    if !object_root {
        return Err(SchemaError::new(
            "tool_schema_not_object",
            "$.type",
            "tool input schema must have an object root",
        ));
    }
    Ok(canonical)
}

fn canonicalize_value(value: &Value, path: &str, depth: usize) -> Result<Value, SchemaError> {
    if depth > MAX_SCHEMA_DEPTH {
        return Err(SchemaError::new(
            "schema_too_deep",
            path,
            "schema nesting exceeds the conversion limit",
        ));
    }
    let Some(object) = value.as_object() else {
        return Ok(value.clone());
    };
    let mut output = Map::new();
    let mut keys = object.keys().collect::<Vec<_>>();
    keys.sort_unstable();
    for key in keys {
        let value = &object[key];
        if is_empty_metadata(key, value) {
            continue;
        }
        let child_path = format!("{path}.{}", escape_path_key(key));
        let normalized = match key.as_str() {
            "required" => canonicalize_required(value, &child_path)?,
            "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas" => {
                let schemas = value.as_object().ok_or_else(|| {
                    SchemaError::new(
                        "properties_not_object",
                        &child_path,
                        "expected a map of schemas",
                    )
                })?;
                let mut children = Map::new();
                let mut names = schemas.keys().collect::<Vec<_>>();
                names.sort_unstable();
                for name in names {
                    let normalized = canonicalize_value(
                        &schemas[name],
                        &format!("{child_path}.{}", escape_path_key(name)),
                        depth + 1,
                    )?;
                    children.insert(name.clone(), normalized);
                }
                Value::Object(children)
            }
            "allOf" | "anyOf" | "oneOf" | "prefixItems" | "items" if value.is_array() => {
                let mut children = Vec::new();
                for (i, child) in value.as_array().into_iter().flatten().enumerate() {
                    children.push(canonicalize_value(
                        child,
                        &format!("{child_path}[{i}]"),
                        depth + 1,
                    )?);
                }
                Value::Array(children)
            }
            "items"
            | "additionalItems"
            | "additionalProperties"
            | "unevaluatedProperties"
            | "unevaluatedItems"
            | "contains"
            | "not"
            | "if"
            | "then"
            | "else"
            | "propertyNames" => canonicalize_value(value, &child_path, depth + 1)?,
            // Annotations, defaults, examples and vendor keywords are instance data.
            _ => value.clone(),
        };
        output.insert(key.clone(), normalized);
    }
    Ok(Value::Object(output))
}

fn canonicalize_required(value: &Value, path: &str) -> Result<Value, SchemaError> {
    let items = value.as_array().ok_or_else(|| {
        SchemaError::new(
            "required_not_array",
            path,
            "required must be an array of property names",
        )
    })?;
    let mut names = BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        let name = item.as_str().ok_or_else(|| {
            SchemaError::new(
                "required_name_not_string",
                format!("{path}[{index}]"),
                "required entries must be strings",
            )
        })?;
        names.insert(name.to_string());
    }
    Ok(Value::Array(names.into_iter().map(Value::String).collect()))
}

fn is_empty_metadata(key: &str, value: &Value) -> bool {
    matches!(key, "title" | "description" | "$comment")
        && value.as_str().is_some_and(|text| text.trim().is_empty())
}

fn escape_path_key(key: &str) -> String {
    key.replace('~', "~0").replace('.', "~1")
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use serde_json::{Map, Value, json};

    use super::*;

    #[test]
    fn schema_canonicalization_is_stable_and_preserves_constraints() {
        let mut properties = Map::new();
        properties.insert("zeta".to_string(), json!({"type":"integer","minimum":2}));
        properties.insert(
            "alpha".to_string(),
            json!({"type":"string","minLength":3,"description":""}),
        );
        let schema = Value::Object(Map::from_iter([
            ("required".to_string(), json!(["zeta", "alpha", "alpha"])),
            ("properties".to_string(), Value::Object(properties)),
            ("type".to_string(), json!("object")),
            ("title".to_string(), json!("")),
            ("additionalProperties".to_string(), json!(false)),
        ]));
        let canonical = canonicalize_schema(&schema).unwrap();
        assert_eq!(canonicalize_schema(&canonical).unwrap(), canonical);
        assert_eq!(canonical["required"], json!(["alpha", "zeta"]));
        assert_eq!(canonical["properties"]["zeta"]["minimum"], 2);
        assert_eq!(canonical["properties"]["alpha"]["minLength"], 3);
        assert_eq!(canonical["additionalProperties"], false);
        assert!(canonical.get("title").is_none());
        assert!(
            canonical["properties"]["alpha"]
                .get("description")
                .is_none()
        );
        assert_eq!(canonicalize_schema(&json!(true)).unwrap(), json!(true));

        let serialized = serde_json::to_string(&canonical).unwrap();
        assert!(
            serialized.find("additionalProperties").unwrap()
                < serialized.find("properties").unwrap()
        );
        assert_eq!(canonicalize_tool_schema(&json!({})).unwrap(), json!({}));
    }

    #[test]
    fn schema_keywords_are_scoped_to_schema_nodes() {
        let schema = json!({
            "properties":{"required":{"type":"boolean"}, "title":{"type":"string"}},
            "anyOf":[{"required":["required"]},{"required":["another"]}],
            "$defs":{"properties":{"type":"string"}},
            "default":{"required":false,"title":""}
        });
        assert_eq!(canonicalize_schema(&schema).unwrap(), schema);
        assert_eq!(
            canonicalize_schema(&json!({"required":true}))
                .unwrap_err()
                .code(),
            "required_not_array"
        );

        let non_object = canonicalize_tool_schema(&json!({"type":"string"})).unwrap_err();
        assert_eq!(non_object.code(), "tool_schema_not_object");
        assert_eq!(
            canonicalize_schema(&json!([])).unwrap_err().code(),
            "schema_not_object"
        );
    }

    proptest! {
        #[test]
        fn canonicalization_is_idempotent_for_generated_object_schemas(
            names in prop::collection::vec("[a-z]{1,8}", 0..12),
            minima in prop::collection::vec(0i64..1000, 0..12),
        ) {
            let mut properties = Map::new();
            for (index, name) in names.iter().enumerate() {
                properties.insert(name.clone(), json!({
                    "type":"integer",
                    "minimum": minima.get(index).copied().unwrap_or_default(),
                    "description":""
                }));
            }
            let schema = json!({"type":"object","properties":properties});
            let once = canonicalize_schema(&schema).unwrap();
            let twice = canonicalize_schema(&once).unwrap();
            prop_assert_eq!(once, twice);
        }
    }
}
