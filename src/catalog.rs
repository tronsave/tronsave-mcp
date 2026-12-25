//! The tool catalog: `resources/tools.json` compiled into validators, handlers and the
//! ready-to-send `tools/list` result.
use crate::js;
use crate::schema::Schema;
use crate::tools::{Handler, handler};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Access {
    Public,
    /// Any authenticated identity.
    Session,
    /// A wallet-verified identity.
    Signature,
}

impl Access {
    pub fn as_str(self) -> &'static str {
        match self {
            Access::Public => "public",
            Access::Session => "session",
            Access::Signature => "signature-session",
        }
    }
    fn parse(name: &str) -> Self {
        [Access::Public, Access::Session, Access::Signature]
            .into_iter()
            .find(|a| a.as_str() == name)
            .unwrap_or_else(|| panic!("unknown auth mode {name}"))
    }
}

pub struct Tool {
    pub name: String,
    pub title: String,
    pub description: String,
    pub access: Access,
    /// The output carries secret material, so it is never logged.
    pub sensitive_output: bool,
    pub mutating: bool,
    pub input: Schema,
    pub output: Schema,
    pub handler: Handler,
    /// The catalog entry, for generated docs.
    pub source: Value,
}

pub struct Catalog {
    pub tools: Vec<Tool>,
    index: HashMap<String, usize>,
    /// Entries of `tools/list`, and the JSON text of its whole result.
    pub entries: Vec<Value>,
    pub listing: String,
}

/// Removes the `x-` hints that only this server understands.
fn advertised(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => map
            .iter()
            .filter(|(key, _)| !key.starts_with("x-"))
            .map(|(key, value)| (key.clone(), advertised(value)))
            .collect::<Map<_, _>>()
            .into(),
        Value::Array(items) => items.iter().map(advertised).collect(),
        other => other.clone(),
    }
}

fn with_dialect(schema: Value) -> Value {
    let mut out = Map::new();
    out.insert("$schema".into(), json!("http://json-schema.org/draft-07/schema#"));
    if let Value::Object(map) = schema {
        out.extend(map);
    }
    Value::Object(out)
}

/// Makes every output field optional and nullable and accepts unknown ones.
///
/// Clients validate results against the output schema. If TronSave adds, omits or nulls a field, a
/// strict schema would turn a successful write into a reported failure, and an agent might repeat
/// it. A real type change (string to number) still fails.
fn relaxed(schema: &Value) -> Value {
    let Value::Object(map) = schema else { return schema.clone() };
    let description = map.get("description");
    let describe = |mut value: Value| {
        if let (Some(text), Some(map)) = (description, value.as_object_mut()) {
            map.shift_remove("description");
            map.insert("description".into(), text.clone());
        }
        value
    };
    if let Some([inner, null]) = map.get("anyOf").and_then(Value::as_array).map(Vec::as_slice)
        && null["type"] == "null"
    {
        return describe(relaxed(inner));
    }
    let mut out = map.clone();
    out.shift_remove("default");
    if let Some(Value::Object(fields)) = map.get("properties") {
        let fields = fields.iter().map(|(key, field)| {
            let options = json!([relaxed(field), { "type": "null" }]);
            (key.clone(), js::object([("description", field.get("description").cloned()), ("anyOf", Some(options))]))
        });
        out.insert("properties".into(), Value::Object(fields.collect()));
        out.shift_remove("required");
        out.shift_remove("additionalProperties");
        out.insert("additionalProperties".into(), json!({}));
    } else if let Some(items) = map.get("items") {
        out.insert("items".into(), relaxed(items));
    }
    describe(Value::Object(out))
}

impl Catalog {
    /// Panics when the embedded catalog is inconsistent: a build defect, caught by any test.
    pub fn load() -> Self {
        let source: Vec<Value> =
            serde_json::from_str(include_str!("../resources/tools.json")).expect("resources/tools.json is valid JSON");
        let mut listing = vec![];
        let tools: Vec<Tool> = source
            .into_iter()
            .map(|entry| {
                let text = |key: &str| entry[key].as_str().unwrap_or_else(|| panic!("tool without {key}")).to_owned();
                let name = text("name");
                let access = Access::parse(&text("auth"));
                let output = relaxed(&entry["outputSchema"]);
                listing.push(json!({
                    "name": name,
                    "title": entry["title"],
                    "description": entry["description"],
                    "inputSchema": with_dialect(advertised(&entry["inputSchema"])),
                    "annotations": entry["annotations"],
                    "execution": { "taskSupport": "forbidden" },
                    // Machine-readable login requirement, so clients need not parse descriptions.
                    "_meta": { "io.tronsave/auth": access.as_str() },
                    "outputSchema": with_dialect(advertised(&output)),
                }));
                Tool {
                    title: text("title"),
                    description: text("description"),
                    access,
                    sensitive_output: entry["sensitiveOutput"] == true,
                    mutating: entry["annotations"]["readOnlyHint"] != true,
                    input: Schema::from_json(&entry["inputSchema"]),
                    output: Schema::from_json(&output),
                    handler: handler(&name).unwrap_or_else(|| panic!("no handler for {name}")),
                    name,
                    source: entry,
                }
            })
            .collect();
        let index = tools.iter().enumerate().map(|(i, t)| (t.name.clone(), i)).collect();
        Catalog { tools, index, listing: js::stringify(&json!({ "tools": listing })), entries: listing }
    }

    pub fn get(&self, name: &str) -> Option<&Tool> {
        self.index.get(name).map(|i| &self.tools[*i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_schemas_tolerate_missing_and_new_fields() {
        let strict = json!({
            "type": "object", "required": ["a"], "additionalProperties": false,
            "properties": { "a": { "anyOf": [{ "type": "string" }, { "type": "null" }], "description": "A" } }
        });
        let schema = Schema::from_json(&relaxed(&strict));
        for ok in [json!({}), json!({"a": null}), json!({"a": "x", "new": 1})] {
            assert!(schema.is_valid(Some(&ok)), "{ok}");
        }
        assert!(!schema.is_valid(Some(&json!({"a": 1}))));
    }

    #[test]
    fn hints_are_not_advertised() {
        let catalog = Catalog::load();
        assert_eq!(catalog.tools.len(), 53);
        assert!(!catalog.listing.contains("\"x-"));
        assert!(catalog.get("tronsave_login").is_some() && catalog.get("nope").is_none());
    }
}
