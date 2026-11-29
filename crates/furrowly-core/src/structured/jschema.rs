//! Caller-supplied extraction schemas. All inputs are untrusted.
//!
//! Limits: object root, 64 KiB serialized, depth 8, 100 properties, local
//! `$ref` only. Remote retrieval is never compiled in.

use serde_json::{Map, Value, json};
use std::ptr;

pub const MAX_SCHEMA_BYTES: usize = 64 * 1024;
pub const MAX_SCHEMA_DEPTH: usize = 8;
pub const MAX_SCHEMA_PROPERTIES: usize = 100;
pub const MAX_PATTERN_CHARS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldType {
    String,
    Number,
    Integer,
    Boolean,
    Object,
    Array(Box<FieldType>),
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldSpec {
    pub path: Vec<String>,
    pub ty: FieldType,
    pub description: Option<String>,
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SchemaError {
    #[error("schema exceeds 64 KiB")]
    TooLarge,
    #[error("schema nesting exceeds depth 8")]
    TooDeep,
    #[error("schema has more than 100 properties")]
    TooManyProperties,
    #[error("schema root must be a JSON object")]
    RootNotObject,
    #[error("remote or non-local $ref is not allowed: {0}")]
    RemoteRef(String),
    #[error("invalid schema: {0}")]
    Invalid(String),
}

#[derive(Debug)]
pub struct ExtractSchema {
    validator: jsonschema::Validator,
    fields: Vec<FieldSpec>,
    field_validators: Vec<Option<jsonschema::Validator>>,
}

impl ExtractSchema {
    pub fn parse(v: &Value) -> Result<ExtractSchema, SchemaError> {
        if !v.is_object() {
            return Err(SchemaError::RootNotObject);
        }
        // Depth first: it is bounded, unlike serializing an arbitrarily deep Value.
        if max_depth(v, 0) > MAX_SCHEMA_DEPTH {
            return Err(SchemaError::TooDeep);
        }
        let bytes = serde_json::to_vec(v).map_err(|e| SchemaError::Invalid(e.to_string()))?;
        if bytes.len() > MAX_SCHEMA_BYTES {
            return Err(SchemaError::TooLarge);
        }
        if count_properties(v) > MAX_SCHEMA_PROPERTIES {
            return Err(SchemaError::TooManyProperties);
        }
        // Runs before compiling: a remote $ref never reaches a retriever.
        scan_refs_and_patterns(v)?;
        let validator = jsonschema::options()
            .offline()
            .build(v)
            .map_err(|e| SchemaError::Invalid(e.to_string()))?;

        let mut collected = Vec::new();
        collect_fields(v, v, &mut Vec::new(), true, &mut Vec::new(), &mut collected);
        let (fields, schemas): (Vec<_>, Vec<_>) = collected.into_iter().unzip();
        let field_validators = schemas.iter().map(|s| field_validator(v, s)).collect();
        Ok(ExtractSchema {
            validator,
            fields,
            field_validators,
        })
    }

    pub fn fields(&self) -> &[FieldSpec] {
        &self.fields
    }

    pub fn validate(&self, v: &Value) -> Vec<String> {
        self.validator
            .iter_errors(v)
            .map(|e| e.to_string())
            .collect()
    }

    pub fn validate_field(&self, path: &[String], v: &Value) -> bool {
        let Some(i) = self.fields.iter().position(|f| f.path == path) else {
            return false;
        };
        self.field_validators[i]
            .as_ref()
            .is_none_or(|val| val.is_valid(v))
    }
}

fn max_depth(v: &Value, parent: usize) -> usize {
    match v {
        Value::Object(m) => {
            if parent >= MAX_SCHEMA_DEPTH {
                return parent + 1;
            }
            m.values()
                .map(|c| max_depth(c, parent + 1))
                .max()
                .unwrap_or(parent + 1)
        }
        Value::Array(a) => {
            if parent >= MAX_SCHEMA_DEPTH {
                return parent + 1;
            }
            a.iter()
                .map(|c| max_depth(c, parent + 1))
                .max()
                .unwrap_or(parent + 1)
        }
        _ => parent,
    }
}

fn count_properties(v: &Value) -> usize {
    let mut total = 0;
    let mut stack = vec![v];
    while let Some(cur) = stack.pop() {
        match cur {
            Value::Object(m) => {
                if let Some(Value::Object(props)) = m.get("properties") {
                    total += props.len();
                    if total > MAX_SCHEMA_PROPERTIES {
                        return total;
                    }
                }
                stack.extend(m.values());
            }
            Value::Array(a) => stack.extend(a),
            _ => {}
        }
    }
    total
}

/// Walks schema positions only, so a field named `pattern` or `$ref` is not
/// mistaken for the keyword.
fn scan_refs_and_patterns(schema: &Value) -> Result<(), SchemaError> {
    let too_long = |what: &str| {
        SchemaError::Invalid(format!("{what} longer than {MAX_PATTERN_CHARS} characters"))
    };
    let Value::Object(m) = schema else {
        return Ok(());
    };
    if let Some(r) = m.get("$ref") {
        let Some(s) = r.as_str() else {
            return Err(SchemaError::Invalid("$ref must be a string".into()));
        };
        if !s.starts_with('#') {
            return Err(SchemaError::RemoteRef(s.to_owned()));
        }
    }
    if let Some(p) = m.get("pattern") {
        let Some(s) = p.as_str() else {
            return Err(SchemaError::Invalid("pattern must be a string".into()));
        };
        if s.chars().count() > MAX_PATTERN_CHARS {
            return Err(too_long("pattern"));
        }
    }
    for key in [
        "properties",
        "patternProperties",
        "$defs",
        "definitions",
        "dependentSchemas",
        "dependencies",
    ] {
        let Some(Value::Object(map)) = m.get(key) else {
            continue;
        };
        for (name, sub) in map {
            if key == "patternProperties" && name.chars().count() > MAX_PATTERN_CHARS {
                return Err(too_long("patternProperties key"));
            }
            scan_refs_and_patterns(sub)?;
        }
    }
    for key in [
        "items",
        "additionalItems",
        "additionalProperties",
        "not",
        "if",
        "then",
        "else",
        "propertyNames",
        "contains",
        "unevaluatedItems",
        "unevaluatedProperties",
        "contentSchema",
        "allOf",
        "anyOf",
        "oneOf",
        "prefixItems",
    ] {
        match m.get(key) {
            Some(Value::Array(a)) => a.iter().try_for_each(scan_refs_and_patterns)?,
            Some(sub) => scan_refs_and_patterns(sub)?,
            None => {}
        }
    }
    Ok(())
}

/// JSON Pointer for a local ref (`#`, `#/…`). Percent decoding is skipped:
/// such refs fail to compile rather than reach anything remote.
fn pointer<'a>(root: &'a Value, r: &str) -> Option<&'a Value> {
    let frag = r.strip_prefix('#')?;
    if frag.is_empty() {
        return Some(root);
    }
    frag.starts_with('/').then(|| root.pointer(frag)).flatten()
}

fn resolve<'a>(root: &'a Value, mut v: &'a Value) -> Option<&'a Value> {
    let mut seen: Vec<*const Value> = vec![v];
    for _ in 0..32 {
        let Some(r) = v.get("$ref").and_then(Value::as_str) else {
            return Some(v);
        };
        let next = pointer(root, r)?;
        if seen.iter().any(|p| ptr::eq(*p, next)) {
            return None;
        }
        seen.push(next);
        v = next;
    }
    None
}

/// Collapses an `anyOf`/`oneOf` of one type plus `null` to that one branch.
fn effective<'a>(root: &'a Value, v: &'a Value) -> (Option<&'a Value>, bool) {
    let Some(s) = resolve(root, v) else {
        return (None, false);
    };
    for key in ["anyOf", "oneOf"] {
        let Some(branches) = s.get(key).and_then(Value::as_array) else {
            continue;
        };
        let mut non_null = Vec::new();
        let mut nullable = false;
        for b in branches {
            match resolve(root, b) {
                Some(bs) if bs.get("type").and_then(Value::as_str) == Some("null") => {
                    nullable = true;
                }
                Some(bs) => non_null.push(bs),
                None => return (None, nullable),
            }
        }
        if let [only] = non_null.as_slice() {
            return (Some(*only), nullable);
        }
        return (None, false);
    }
    (Some(s), false)
}

fn field_type(root: &Value, v: &Value) -> FieldType {
    effective(root, v)
        .0
        .map(|s| type_of_schema(root, s))
        .unwrap_or(FieldType::Any)
}

fn type_of_schema(root: &Value, s: &Value) -> FieldType {
    match s.get("type") {
        Some(Value::String(t)) => base_type(root, s, t),
        Some(Value::Array(ts)) => {
            let kinds: Vec<&str> = ts
                .iter()
                .filter_map(Value::as_str)
                .filter(|t| *t != "null")
                .collect();
            match kinds.as_slice() {
                [t] => base_type(root, s, t),
                _ => FieldType::Any,
            }
        }
        Some(_) => FieldType::Any,
        None if s.get("properties").is_some() => FieldType::Object,
        None => FieldType::Any,
    }
}

fn base_type(root: &Value, s: &Value, t: &str) -> FieldType {
    match t {
        "string" => FieldType::String,
        "number" => FieldType::Number,
        "integer" => FieldType::Integer,
        "boolean" => FieldType::Boolean,
        "object" => FieldType::Object,
        "array" => FieldType::Array(Box::new(
            s.get("items")
                .map(|i| field_type(root, i))
                .unwrap_or(FieldType::Any),
        )),
        _ => FieldType::Any,
    }
}

fn collect_fields(
    root: &Value,
    schema: &Value,
    prefix: &mut Vec<String>,
    required_ctx: bool,
    stack: &mut Vec<*const Value>,
    out: &mut Vec<(FieldSpec, Value)>,
) {
    let (Some(obj), _) = effective(root, schema) else {
        return;
    };
    let Some(props) = obj.get("properties").and_then(Value::as_object) else {
        return;
    };
    let required: Vec<&str> = obj
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for (name, prop) in props {
        if out.len() >= MAX_SCHEMA_PROPERTIES {
            return;
        }
        let (eff, nullable) = effective(root, prop);
        let is_required = required_ctx && !nullable && required.contains(&name.as_str());
        prefix.push(name.clone());
        out.push((
            FieldSpec {
                path: prefix.clone(),
                ty: eff
                    .map(|s| type_of_schema(root, s))
                    .unwrap_or(FieldType::Any),
                description: eff
                    .and_then(|s| s.get("description"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                required: is_required,
            },
            prop.clone(),
        ));
        let nested = eff.and_then(|s| match s.get("items") {
            Some(items) => effective(root, items).0,
            None => Some(s),
        });
        if let Some(ns) = nested
            && is_object_schema(ns)
            && !stack.iter().any(|p| ptr::eq(*p, ns))
        {
            stack.push(ns);
            collect_fields(root, ns, prefix, is_required, stack, out);
            stack.pop();
        }
        prefix.pop();
    }
}

fn is_object_schema(s: &Value) -> bool {
    s.get("properties").is_some_and(Value::is_object)
}

/// The field schema wrapped with the document's `$defs` so local refs still
/// resolve. `None` is accept-any (e.g. refs into `#/properties/…`).
fn field_validator(root: &Value, schema: &Value) -> Option<jsonschema::Validator> {
    let mut doc = Map::new();
    if let Some(s) = root.get("$schema") {
        doc.insert("$schema".into(), s.clone());
    }
    let mut defs = match root.get("$defs") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    defs.insert("__furrowly_field".into(), schema.clone());
    doc.insert("$defs".into(), Value::Object(defs));
    if let Some(d) = root.get("definitions") {
        doc.insert("definitions".into(), d.clone());
    }
    doc.insert("$ref".into(), json!("#/$defs/__furrowly_field"));
    jsonschema::options()
        .offline()
        .build(&Value::Object(doc))
        .ok()
}

pub fn coerce(ty: &FieldType, v: &Value) -> Option<Value> {
    match ty {
        FieldType::Any => Some(v.clone()),
        FieldType::String => match v {
            Value::String(_) => Some(v.clone()),
            Value::Number(_) | Value::Bool(_) => Some(json!(v.to_string())),
            Value::Object(m) => m
                .get("name")
                .or_else(|| m.get("@value"))
                .and_then(|x| match x {
                    Value::String(s) => Some(json!(s)),
                    Value::Number(_) | Value::Bool(_) => Some(json!(x.to_string())),
                    _ => None,
                }),
            _ => None,
        },
        FieldType::Number => match v {
            Value::Number(_) => Some(v.clone()),
            Value::String(s) => parse_number(s).map(|f| json!(f)),
            _ => None,
        },
        FieldType::Integer => match v {
            Value::Number(n) => n.as_i64().map(|i| json!(i)).or_else(|| {
                n.as_f64()
                    .filter(|f| {
                        f.is_finite() && f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_992.0
                    })
                    .map(|f| json!(f as i64))
            }),
            _ => None,
        },
        FieldType::Boolean => match v {
            Value::Bool(b) => Some(json!(b)),
            Value::Number(n) => match n.as_i64() {
                Some(1) => Some(json!(true)),
                Some(0) => Some(json!(false)),
                _ => None,
            },
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" => Some(json!(true)),
                "false" | "no" | "0" => Some(json!(false)),
                _ => None,
            },
            _ => None,
        },
        FieldType::Object => v.is_object().then(|| v.clone()),
        FieldType::Array(inner) => match v {
            Value::Array(items) => Some(Value::Array(
                items.iter().filter_map(|x| coerce(inner, x)).collect(),
            )),
            _ => coerce(inner, v).map(|x| json!([x])),
        },
    }
}

/// `"$1,299.00"` and `"1.299,00 €"` both parse. A trailing separator followed
/// by 1–2 digits is the decimal point; other separators are thousands.
fn parse_number(s: &str) -> Option<f64> {
    let digits: String = s
        .chars()
        .filter(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '+' | '-'))
        .collect();
    let (dot, comma) = (digits.rfind('.'), digits.rfind(','));
    let comma_decimal = comma.is_some_and(|c| {
        let after = &digits[c + 1..];
        dot.is_none_or(|d| c > d)
            && (1..=2).contains(&after.len())
            && after.bytes().all(|b| b.is_ascii_digit())
    });
    let decimal_at = if comma_decimal { comma } else { dot };
    let mut num = String::with_capacity(digits.len());
    for (i, c) in digits.char_indices() {
        match c {
            '.' | ',' => {
                if Some(i) == decimal_at {
                    num.push('.');
                }
            }
            _ => num.push(c),
        }
    }
    num.parse::<f64>().ok().filter(|f| f.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pydantic_schema_with_defs_and_optional() {
        let schema = json!({
            "$defs": {
                "Author": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "description": "author name"}
                    },
                    "required": ["name"]
                }
            },
            "type": "object",
            "properties": {
                "author": {"anyOf": [{"$ref": "#/$defs/Author"}, {"type": "null"}]},
                "title": {"type": "string"}
            },
            "required": ["title"]
        });
        let parsed = ExtractSchema::parse(&schema).expect("valid schema");
        let fields = parsed.fields();
        let name = fields
            .iter()
            .find(|f| f.path == ["author", "name"])
            .expect("nested field behind $ref");
        assert_eq!(name.ty, FieldType::String);
        assert!(!name.required);
        assert_eq!(name.description.as_deref(), Some("author name"));
        let author = fields
            .iter()
            .find(|f| f.path == ["author"])
            .expect("author field");
        assert_eq!(author.ty, FieldType::Object);
        assert!(!author.required);
        let title = fields
            .iter()
            .find(|f| f.path == ["title"])
            .expect("title field");
        assert!(title.required);
    }

    #[test]
    fn remote_ref_rejected() {
        let err = ExtractSchema::parse(&json!({"$ref": "https://evil.example/s.json"}))
            .expect_err("must not compile a remote ref");
        assert!(matches!(err, SchemaError::RemoteRef(_)), "{err:?}");
        // Nested remote refs are rejected too.
        let err = ExtractSchema::parse(&json!({
            "type": "object",
            "properties": {"x": {"$ref": "http://evil.example/s.json#/x"}}
        }))
        .expect_err("nested remote ref");
        assert!(matches!(err, SchemaError::RemoteRef(_)), "{err:?}");
        let err = ExtractSchema::parse(&json!({
            "$defs": {"x": {"$ref": "https://evil.example/s.json"}},
            "type": "object"
        }))
        .expect_err("remote ref in $defs");
        assert!(matches!(err, SchemaError::RemoteRef(_)), "{err:?}");
    }

    #[test]
    fn limits() {
        let big = json!({
            "type": "object",
            "properties": {"x": {"type": "string", "description": "x".repeat(65 * 1024)}}
        });
        assert_eq!(
            ExtractSchema::parse(&big).unwrap_err(),
            SchemaError::TooLarge
        );

        fn nest(n: usize) -> Value {
            let mut v = json!(true);
            for _ in 0..n {
                v = json!({"a": v});
            }
            v
        }
        assert!(ExtractSchema::parse(&nest(8)).is_ok());
        assert_eq!(
            ExtractSchema::parse(&nest(9)).unwrap_err(),
            SchemaError::TooDeep
        );

        let mut props = serde_json::Map::new();
        for i in 0..101 {
            props.insert(format!("p{i}"), json!({"type": "string"}));
        }
        assert_eq!(
            ExtractSchema::parse(&json!({"type": "object", "properties": props})).unwrap_err(),
            SchemaError::TooManyProperties
        );

        assert_eq!(
            ExtractSchema::parse(&json!([{"type": "object"}])).unwrap_err(),
            SchemaError::RootNotObject
        );
    }

    #[test]
    fn coerce_prices() {
        assert_eq!(
            coerce(&FieldType::Number, &json!("$1,299.00")),
            Some(json!(1299.0))
        );
        assert_eq!(
            coerce(&FieldType::Number, &json!("1.299,00 €")),
            Some(json!(1299.0))
        );
        assert_eq!(
            coerce(&FieldType::Number, &json!("1 299,00")),
            Some(json!(1299.0))
        );
        assert_eq!(coerce(&FieldType::Number, &json!("free")), None);
        assert_eq!(coerce(&FieldType::String, &json!(12)), Some(json!("12")));
        assert_eq!(
            coerce(&FieldType::String, &json!({"name": "Acme"})),
            Some(json!("Acme"))
        );
        assert_eq!(
            coerce(&FieldType::Boolean, &json!("yes")),
            Some(json!(true))
        );
        assert_eq!(
            coerce(
                &FieldType::Array(Box::new(FieldType::Number)),
                &json!(["$1.00", "x", 2])
            ),
            Some(json!([1.0, 2]))
        );
        assert_eq!(
            coerce(
                &FieldType::Array(Box::new(FieldType::String)),
                &json!("one")
            ),
            Some(json!(["one"]))
        );
    }

    #[test]
    fn coerce_integer_refuses_fraction() {
        assert_eq!(coerce(&FieldType::Integer, &json!(12)), Some(json!(12)));
        assert_eq!(coerce(&FieldType::Integer, &json!(12.0)), Some(json!(12)));
        assert_eq!(coerce(&FieldType::Integer, &json!(12.5)), None);
    }

    #[test]
    fn coerce_never_panics_on_any_string() {
        let strings = [
            "",
            " ",
            "$",
            "1.2.3",
            "1,2,3",
            "-",
            "—",
            "1e999",
            "NaN",
            "inf",
            "∞",
            "12,345",
            "1.299,00",
            "\u{0}\u{1}",
            "💸 1,2",
            ",,,,....",
        ];
        let types = [
            FieldType::String,
            FieldType::Number,
            FieldType::Integer,
            FieldType::Boolean,
            FieldType::Object,
            FieldType::Array(Box::new(FieldType::Number)),
            FieldType::Any,
        ];
        for s in strings {
            for ty in &types {
                let _ = coerce(ty, &json!(s));
            }
        }
    }

    #[test]
    fn validate_reports_missing_required() {
        let schema = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "age": {"type": "integer", "minimum": 0}
            },
            "required": ["name"]
        });
        let parsed = ExtractSchema::parse(&schema).unwrap();
        let errors = parsed.validate(&json!({}));
        assert!(errors.iter().any(|e| e.contains("name")), "{errors:?}");
        assert!(parsed.validate(&json!({"name": "a"})).is_empty());
        assert!(!parsed.validate_field(&["age".to_string()], &json!(-1)));
        assert!(parsed.validate_field(&["age".to_string()], &json!(3)));
        assert!(parsed.validate_field(&["name".to_string()], &json!("x")));
    }

    #[test]
    fn ref_cycle_terminates() {
        let schema = json!({
            "type": "object",
            "properties": {"child": {"$ref": "#"}}
        });
        if let Ok(parsed) = ExtractSchema::parse(&schema) {
            let fields = parsed.fields();
            assert!(fields.iter().any(|f| f.path == ["child"]));
            assert!(fields.len() <= MAX_SCHEMA_PROPERTIES);
        }

        let cycle = json!({
            "$defs": {"a": {"$ref": "#/$defs/b"}, "b": {"$ref": "#/$defs/a"}},
            "$ref": "#/$defs/a"
        });
        if let Ok(parsed) = ExtractSchema::parse(&cycle) {
            assert!(parsed.fields().is_empty());
        }
    }

    #[test]
    fn long_pattern_rejected() {
        let schema = json!({
            "type": "object",
            "properties": {"x": {"type": "string", "pattern": "a".repeat(MAX_PATTERN_CHARS + 1)}}
        });
        assert!(matches!(
            ExtractSchema::parse(&schema),
            Err(SchemaError::Invalid(_))
        ));
        let ok = json!({
            "type": "object",
            "properties": {"x": {"type": "string", "pattern": "^[a-z]+$"}}
        });
        assert!(ExtractSchema::parse(&ok).is_ok());
        // A field named `pattern` is not the keyword.
        let named = json!({"type": "object", "properties": {"pattern": {"type": "string"}}});
        assert!(ExtractSchema::parse(&named).is_ok());
    }
}
