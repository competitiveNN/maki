//! Each tool has one `ParamSchema` that drives both the JSON Schema sent to the
//! LLM and the validator that checks its response. One source of truth keeps
//! them from drifting. A few keys (`alias`, `value_alias`, `accept_single`,
//! `hint`) deliberately widen the validator past the advertised schema, so a
//! model that sends the right thing in the wrong shape avoids a round trip.
//!
//! Validation errors are our own types with a single `Display` impl so the
//! model never sees a raw serde message we did not write.

use std::collections::hash_map::Entry;

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Display, Formatter, Write};
use std::sync::{Arc, LazyLock, Mutex};

use jsonrepair::{Options as RepairOpts, loads as repair_loads};
use serde_json::{Value, json};
use tracing::{debug, warn};

pub(crate) const PARAM_PREVIEW_MAX: usize = 120;

const PREVIEW_SUFFIX: &str = "...";
const JSON_ENCODED_ARRAY_HINT: &str = "Pass a JSON array, not a JSON-encoded string.";
const JSON_ENCODED_OBJECT_HINT: &str = "Pass a JSON object, not a JSON-encoded string.";
const ARRAY_MISSING_ITEMS: &str = "array schema missing items";
/// Beyond this many, a missing-parameter error says how many were left out.
const UNKNOWN_KEYS_MAX: usize = 3;

/// Keyed by the schema's JSON text, not `Value` equality, which ignores key
/// order, so a hit always hands the model the property order the plugin wrote.
/// Owned schemas only, so a reload drops the previous tree instead of leaking
/// it; the map itself is the last owner. Bounded: past [`SCHEMAS_MAX`], clear
/// and rebuild on demand -- callers hold owned `Arc`s, so nothing borrows the
/// map's residency.
static SCHEMAS: LazyLock<Mutex<HashMap<String, Arc<ParamSchema>>>> =
    LazyLock::new(Mutex::default);
const SCHEMAS_MAX: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    Null,
    Bool,
    Integer,
    Number,
    String,
    Array,
    Object,
}

impl ParamKind {
    pub(crate) fn of(v: &Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Bool,
            Value::Number(n) if n.is_i64() || n.is_u64() => Self::Integer,
            Value::Number(_) => Self::Number,
            Value::String(_) => Self::String,
            Value::Array(_) => Self::Array,
            Value::Object(_) => Self::Object,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool => "boolean",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::String => "string",
            Self::Array => "array",
            Self::Object => "object",
        }
    }
}

impl Display for ParamKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One declared property: its name, schema, required flag, aliases, and
/// hint for a missing required property.
#[derive(Clone, Debug)]
pub struct Property {
    pub name: String,
    pub schema: Arc<ParamSchema>,
    pub required: bool,
    pub aliases: Vec<String>,
    pub hint: String,
}

#[derive(Debug)]
pub enum ParamSchema {
    Primitive {
        kind: ParamKind,
        description: String,
    },
    Enum {
        variants: Vec<String>,
        /// Synonym to variant. The model never sees these, so a schema can
        /// take what models say without inviting it.
        aliases: Vec<(String, String)>,
        /// Guidance for the model when the value is not a variant.
        hint: String,
        description: String,
    },
    Array {
        items: Arc<ParamSchema>,
        /// Accept the item itself where the array should be, including at the
        /// parent level when this property is the one that is missing.
        accept_single: bool,
        description: String,
    },
    Object {
        properties: Vec<Property>,
        /// Keep keys the schema does not declare (`additionalProperties:
        /// true`) instead of dropping them. A schema that spells out
        /// properties but forgets the flag stays strict, so nothing that
        /// loads today changes behavior.
        extra: bool,
        description: String,
    },
    /// `{"type": "object"}` with no `properties`: any object, keys kept as
    /// they come. Unlike `Any`, the model sees the type and a stringified
    /// object still gets decoded.
    OpenObject {
        description: String,
    },
    Any {
        description: String,
    },
}

pub fn to_json_schema(s: &ParamSchema) -> Value {
    match s {
        ParamSchema::Primitive { kind, description } => {
            let mut v = json!({ "type": kind.to_string() });
            if !description.is_empty() {
                v["description"] = json!(description);
            }
            v
        }
        ParamSchema::Enum {
            variants,
            description,
            ..
        } => {
            let mut v = json!({ "type": "string", "enum": variants });
            if !description.is_empty() {
                v["description"] = json!(description);
            }
            v
        }
        ParamSchema::Array {
            items, description, ..
        } => {
            let mut v = json!({
                "type": "array",
                "items": to_json_schema(items),
            });
            if !description.is_empty() {
                v["description"] = json!(description);
            }
            v
        }
        ParamSchema::Object {
            properties,
            extra,
            description,
        } => {
            let props: serde_json::Map<String, Value> = properties
                .iter()
                .map(|p| (p.name.clone(), to_json_schema(&p.schema)))
                .collect();
            let required: Vec<&str> = properties
                .iter()
                .filter(|p| p.required)
                .map(|p| p.name.as_str())
                .collect();
            let mut v = json!({
                "type": "object",
                "properties": props,
                "additionalProperties": *extra,
            });
            if !required.is_empty() {
                v["required"] = json!(required);
            }
            if !description.is_empty() {
                v["description"] = json!(description);
            }
            v
        }
        ParamSchema::OpenObject { description } => {
            let mut v = json!({ "type": "object", "additionalProperties": true });
            if !description.is_empty() {
                v["description"] = json!(description);
            }
            v
        }
        ParamSchema::Any { description } => {
            if description.is_empty() {
                json!({})
            } else {
                json!({ "description": description })
            }
        }
    }
}

/// Returns the cached schema for `v`, building and caching it on a miss.
/// The cache holds `Arc` handles, so a reloaded schema replaces the old
/// tree instead of leaking it. A broken schema is not cached and fails on
/// every load.
pub fn try_from_json(v: &Value) -> Result<Arc<ParamSchema>, String> {
    let mut cache = SCHEMAS.lock().unwrap();
    if cache.len() >= SCHEMAS_MAX {
        cache.clear();
    }
    match cache.entry(v.to_string()) {
        Entry::Occupied(cached) => Ok(Arc::clone(cached.get())),
        Entry::Vacant(slot) => {
            let schema = build_schema(v)?;
            Ok(Arc::clone(slot.insert(schema)))
        }
    }
}

fn hint_of(schema: &Value) -> String {
    schema
        .get("hint")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_default()
}

fn build_schema(v: &Value) -> Result<Arc<ParamSchema>, String> {
    let description: String = v
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_default();

    let type_str = v.get("type").and_then(|t| t.as_str());

    let schema = match type_str {
        Some("string") if v.get("enum").is_some() => {
            let variants: Vec<String> = v["enum"]
                .as_array()
                .ok_or("enum must be an array")?
                .iter()
                .map(|e| -> Result<String, String> {
                    let s = e.as_str().ok_or("enum variant must be a string")?;
                    Ok(s.to_owned())
                })
                .collect::<Result<Vec<_>, _>>()?;
            let aliases: Vec<(String, String)> = match v.get("value_alias") {
                None => Vec::new(),
                Some(value_alias) => {
                    let map = value_alias
                        .as_object()
                        .ok_or("value_alias must be an object")?;
                    map.iter()
                        .map(
                            |(alias, target)| -> Result<(String, String), String> {
                                let target = target
                                    .as_str()
                                    .ok_or("value_alias target must be a string")?;
                                if !variants.iter().any(|v| v == target) {
                                    return Err(format!(
                                        "value_alias target '{target}' is not an enum variant"
                                    ));
                                }
                                Ok((alias.clone(), target.to_owned()))
                            },
                        )
                        .collect::<Result<Vec<_>, _>>()?
                }
            };
            ParamSchema::Enum {
                variants,
                aliases,
                hint: hint_of(v),
                description,
            }
        }
        Some("string") => ParamSchema::Primitive {
            kind: ParamKind::String,
            description,
        },
        Some("integer") => ParamSchema::Primitive {
            kind: ParamKind::Integer,
            description,
        },
        Some("number") => ParamSchema::Primitive {
            kind: ParamKind::Number,
            description,
        },
        Some("boolean") => ParamSchema::Primitive {
            kind: ParamKind::Bool,
            description,
        },
        Some("array") => {
            let items_val = v.get("items").ok_or(ARRAY_MISSING_ITEMS)?;
            let items: Arc<ParamSchema> = build_schema(items_val)?;
            let accept_single = v
                .get("accept_single")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            ParamSchema::Array {
                items,
                accept_single,
                description,
            }
        }
        Some("object") if v.get("properties").is_none() => ParamSchema::OpenObject { description },
        Some("object") => parse_object_schema(v, description)?,
        // A schema that spells out `properties` but forgets `type` is an object
        // and nothing else. Reading it as "any value" used to throw the whole
        // parameter list away, so the tool quietly arrived with no arguments.
        // This is still only a guess though, and the plugins that forget `type`
        // at the root are the same ones that write a sloppy nested schema, so a
        // failure here would newly refuse a plugin that used to load and take
        // all of its tools, commands and hooks with it. We keep the old "any
        // value" answer in that case, which is never worse than before.
        None if v.get("properties").is_some_and(Value::is_object) => {
            parse_object_schema(v, description.clone()).unwrap_or_else(|error| {
                warn!(
                    error,
                    "tool schema lists properties but one of them is malformed"
                );
                ParamSchema::Any { description }
            })
        }
        _ => ParamSchema::Any { description },
    };

    Ok(Arc::new(schema))
}

fn parse_object_schema(v: &Value, description: String) -> Result<ParamSchema, String> {
    let props_map = v
        .get("properties")
        .and_then(|p| p.as_object())
        .ok_or("object schema missing properties")?;
    let required: Vec<&str> = v
        .get("required")
        .and_then(|r| r.as_array())
        .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    let mut properties: Vec<Property> = Vec::with_capacity(props_map.len());
    for (name, sub) in props_map {
        let inline_required = sub
            .get("required")
            .and_then(|r| r.as_bool())
            .unwrap_or(false);
        let schema = build_schema(sub)?;
        let is_required = inline_required || required.contains(&name.as_str());
        let aliases: Vec<String> = match sub.get("alias") {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        };
        properties.push(Property {
            name: name.clone(),
            schema,
            required: is_required,
            aliases,
            hint: hint_of(sub),
        });
    }
    let extra = v
        .get("additionalProperties")
        .and_then(|a| a.as_bool())
        .unwrap_or(false);
    Ok(ParamSchema::Object {
        properties,
        extra,
        description,
    })
}

#[derive(Debug, Clone)]
enum PathSeg {
    Field(String),
    Index(usize),
}

#[derive(Debug, Default, Clone)]
pub struct JsonPath(Vec<PathSeg>);

impl JsonPath {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn with_field<R>(&mut self, name: &str, f: impl FnOnce(&mut Self) -> R) -> R {
        self.0.push(PathSeg::Field(name.to_owned()));
        let out = f(self);
        self.0.pop();
        out
    }

    fn with_index<R>(&mut self, i: usize, f: impl FnOnce(&mut Self) -> R) -> R {
        self.0.push(PathSeg::Index(i));
        let out = f(self);
        self.0.pop();
        out
    }
}

impl Display for JsonPath {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for seg in &self.0 {
            match seg {
                PathSeg::Field(name) => {
                    if !first {
                        f.write_char('.')?;
                    }
                    f.write_str(name)?;
                }
                PathSeg::Index(i) => write!(f, "[{i}]")?,
            }
            first = false;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct ToolInputError {
    pub path: JsonPath,
    pub kind: ToolInputErrorKind,
    unknown: Vec<String>,
    hint: Box<str>,
}

#[derive(Debug)]
pub enum ToolInputErrorKind {
    Missing {
        expected: Box<str>,
        /// The properties of the object the parameter belongs to, so one
        /// error tells the model everything that object requires.
        siblings: Box<[Property]>,
    },
    TypeMismatch {
        expected: ParamKind,
        got: ParamKind,
        preview: Option<String>,
    },
    NotInEnum {
        expected: Box<[Box<str>]>,
        got: Box<str>,
        suggested_variant: Option<Box<str>>,
    },
    InternalBug {
        detail: String,
    },
}

impl ToolInputError {
    fn at(path: &JsonPath, kind: ToolInputErrorKind) -> Self {
        Self {
            path: path.clone(),
            kind,
            unknown: Vec::new(),
            hint: Box::default(),
        }
    }

    pub(crate) fn missing(path: &JsonPath, expected: &str, siblings: &[Property]) -> Self {
        Self::at(
            path,
            ToolInputErrorKind::Missing {
                expected: expected.into(),
                siblings: siblings.into(),
            },
        )
    }
}

impl Display for ToolInputError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.path.is_empty() {
            f.write_str("invalid tool input: ")?;
        } else {
            write!(f, "invalid parameter '{}': ", self.path)?;
        }
        match &self.kind {
            ToolInputErrorKind::Missing { expected, siblings } => {
                write!(f, "required, expected {expected}")?;
                let mut required = siblings
                    .iter()
                    .filter(|p| p.required)
                    .map(|p| &p.name);
                if let (Some(first), Some(second)) = (required.next(), required.next()) {
                    write!(f, ". Required: {first}, {second}")?;
                    required.try_for_each(|name| write!(f, ", {name}"))?;
                    f.write_str(".")?;
                }
                Ok(())
            }
            ToolInputErrorKind::TypeMismatch {
                expected,
                got,
                preview,
            } => {
                write!(f, "expected {expected}, got {got}")?;
                if let Some(p) = preview {
                    let encoded = match expected {
                        ParamKind::Array => Some(JSON_ENCODED_ARRAY_HINT),
                        ParamKind::Object => Some(JSON_ENCODED_OBJECT_HINT),
                        _ => None,
                    };
                    if let Some(encoded) = encoded {
                        write!(f, ". {encoded}")?;
                    }
                    write!(f, " Preview: {p}")?;
                }
                Ok(())
            }
            ToolInputErrorKind::NotInEnum {
                expected,
                got,
                suggested_variant,
            } => {
                f.write_str("expected one of [")?;
                for (i, v) in expected.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    f.write_str(v)?;
                }
                write!(f, "], got {got}")?;
                if let Some(variant) = suggested_variant {
                    write!(f, ". Use {} alone.", preview(variant))?;
                }
                Ok(())
            }
            ToolInputErrorKind::InternalBug { detail } => {
                write!(f, "internal validator bug: {detail}")
            }
        }?;
        if !self.unknown.is_empty() {
            f.write_str(" Unknown keys: ")?;
            for (i, key) in self.unknown.iter().take(UNKNOWN_KEYS_MAX).enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                f.write_str(&preview(key))?;
            }
            let rest = self.unknown.len().saturating_sub(UNKNOWN_KEYS_MAX);
            if rest > 0 {
                write!(f, " and {rest} more")?;
            }
        }
        if !self.hint.is_empty() {
            write!(f, " {}", self.hint)?;
        }
        Ok(())
    }
}

pub(crate) fn preview(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(PARAM_PREVIEW_MAX) + 4);
    out.push('"');
    let mut written = 0usize;
    for ch in s.chars() {
        let escaped = match ch {
            '\n' => Some("\\n"),
            '\t' => Some("\\t"),
            '\r' => Some("\\r"),
            '\\' => Some("\\\\"),
            '"' => Some("\\\""),
            _ => None,
        };
        let chunk_len = escaped.map_or(ch.len_utf8(), str::len);
        if written + chunk_len > PARAM_PREVIEW_MAX {
            out.push_str(PREVIEW_SUFFIX);
            break;
        }
        match escaped {
            Some(s) => out.push_str(s),
            None => out.push(ch),
        }
        written += chunk_len;
    }
    out.push('"');
    out
}

pub fn validate(schema: &ParamSchema, input: Value) -> Result<Value, ToolInputError> {
    walk(schema, input, &mut JsonPath::default())
}

fn walk(schema: &ParamSchema, value: Value, path: &mut JsonPath) -> Result<Value, ToolInputError> {
    match schema {
        ParamSchema::Any { .. } => Ok(value),
        ParamSchema::Primitive { kind, .. } => validate_primitive(*kind, value, path),
        ParamSchema::Enum {
            variants,
            aliases,
            hint,
            ..
        } => validate_enum(variants, aliases, hint, value, path),
        ParamSchema::Array { items, .. } => validate_array(items, value, path),
        ParamSchema::Object {
            properties, extra, ..
        } => validate_object(properties, *extra, value, path),
        ParamSchema::OpenObject { .. } => coerce_container(value, ParamKind::Object, path),
    }
}

fn validate_primitive(
    expected: ParamKind,
    value: Value,
    path: &mut JsonPath,
) -> Result<Value, ToolInputError> {
    let got = ParamKind::of(&value);
    if got == expected || (expected == ParamKind::Number && got == ParamKind::Integer) {
        return Ok(value);
    }
    if let Some(coerced) = coerce_primitive(&value, expected) {
        log_coercion(path, got, expected, &value, &coerced);
        return Ok(coerced);
    }
    if got == ParamKind::Number
        && expected == ParamKind::Integer
        && let Some(i) = value.as_f64().and_then(f64_as_i64)
    {
        let coerced = Value::from(i);
        log_coercion(path, got, expected, &value, &coerced);
        return Ok(coerced);
    }
    Err(ToolInputError::at(
        path,
        ToolInputErrorKind::TypeMismatch {
            expected,
            got,
            preview: None,
        },
    ))
}

fn validate_enum(
    variants: &[String],
    aliases: &[(String, String)],
    hint: &str,
    value: Value,
    path: &mut JsonPath,
) -> Result<Value, ToolInputError> {
    match &value {
        Value::String(s) if variants.iter().any(|v| v == s) => Ok(value),
        Value::String(s) => {
            if let Some((alias, canonical)) = aliases.iter().find(|(alias, _)| alias == s) {
                warn!(path = %path, alias = %alias, canonical = %canonical, "resolved enum alias");
                return Ok(Value::String(canonical.to_owned()));
            }
            let mut err = ToolInputError::at(
                path,
                ToolInputErrorKind::NotInEnum {
                    expected: variants.iter().map(|v| v.as_str().into()).collect(),
                    got: preview(s).into(),
                    suggested_variant: variants
                        .iter()
                        .find(|variant| {
                            s.strip_prefix(variant.as_str())
                                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
                        })
                        .map(|v| v.as_str().into()),
                },
            );
            err.hint = hint.into();
            Err(err)
        }
        other => Err(ToolInputError::at(
            path,
            ToolInputErrorKind::TypeMismatch {
                expected: ParamKind::String,
                got: ParamKind::of(other),
                preview: None,
            },
        )),
    }
}

fn validate_array(
    item_schema: &ParamSchema,
    value: Value,
    path: &mut JsonPath,
) -> Result<Value, ToolInputError> {
    let Value::Array(arr) = coerce_container(value, ParamKind::Array, path)? else {
        unreachable!("coerce_container(_, Array) returns an Array")
    };
    arr.into_iter()
        .enumerate()
        .map(|(i, item)| path.with_index(i, |p| walk(item_schema, item, p)))
        .collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
}

fn schema_type_name(schema: &ParamSchema) -> &'static str {
    match schema {
        ParamSchema::Primitive { kind, .. } => kind.as_str(),
        ParamSchema::Enum { .. } => "string (enum)",
        ParamSchema::Array { .. } => "array",
        ParamSchema::Object { .. } | ParamSchema::OpenObject { .. } => "object",
        ParamSchema::Any { .. } => "any",
    }
}

fn validate_object(
    properties: &[Property],
    extra: bool,
    value: Value,
    path: &mut JsonPath,
) -> Result<Value, ToolInputError> {
    let Value::Object(mut map) = coerce_container(value, ParamKind::Object, path)? else {
        unreachable!("coerce_container(_, Object) returns an Object")
    };
    for prop in properties {
        if map.contains_key(&prop.name) {
            for alias in &prop.aliases {
                if map.remove(alias).is_some() {
                    warn!(path = %path, alias = %alias, canonical = %prop.name, "dropped alias (canonical present)");
                }
            }
            continue;
        }
        for alias in &prop.aliases {
            if let Some(v) = map.remove(alias) {
                warn!(path = %path, alias = %alias, canonical = %prop.name, "resolved alias to canonical key");
                map.insert(prop.name.clone(), v);
                break;
            }
        }
    }
    let mut out = serde_json::Map::new();
    for prop in properties {
        match map.remove(&prop.name) {
            Some(v) if v.is_null() && !prop.required => {}
            Some(v) => {
                let validated = path.with_field(&prop.name, |p| walk(&prop.schema, v, p))?;
                out.insert(prop.name.clone(), validated);
            }
            None if prop.required => {
                if let Some(single) = single_item_array(&prop.schema, &map) {
                    map.clear();
                    let validated = path.with_field(&prop.name, |p| walk(&prop.schema, single, p))?;
                    out.insert(prop.name.clone(), validated);
                    continue;
                }
                let expected = schema_type_name(&prop.schema);
                let mut err =
                    path.with_field(&prop.name, |p| ToolInputError::missing(p, expected, properties));
                err.unknown = unknown_keys(&map, properties);
                err.hint = prop.hint.clone().into();
                return Err(err);
            }
            None => {}
        }
    }
    if extra {
        // `additionalProperties: true`: the declared keys are still validated,
        // but the rest pass through instead of being dropped -- a schema
        // that accepts a flat shape next to its nested one cannot lose the
        // flat keys before its own handler runs.
        out.extend(map);
    } else {
        for (extra_key, _) in map {
            warn!(path = %path, key = %extra_key, "dropped unknown tool parameter");
        }
    }
    Ok(Value::Object(out))
}

/// Keys at this object that the schema does not know, named when a required
/// parameter is missing so the model can see what it sent instead.
fn unknown_keys(
    fields: &serde_json::Map<String, Value>,
    properties: &[Property],
) -> Vec<String> {
    fields
        .keys()
        .filter(|key| {
            !properties.iter().any(|p| {
                p.name.as_str() == key.as_str()
                    || p.aliases.iter().any(|alias| alias.as_str() == key.as_str())
            })
        })
        .cloned()
        .collect()
}

/// One item where the schema asks for an array of them, when the item's
/// required fields already sit at the parent level. Opted into per property,
/// so a call that forgot the array around one item still runs.
fn single_item_array(
    schema: &ParamSchema,
    fields: &serde_json::Map<String, Value>,
) -> Option<Value> {
    let ParamSchema::Array {
        items,
        accept_single: true,
        ..
    } = schema
    else {
        return None;
    };
    let ParamSchema::Object { properties, .. } = items.as_ref() else {
        return None;
    };
    let known = |key: &str| {
        properties
            .iter()
            .any(|p| p.name.as_str() == key || p.aliases.iter().any(|a| a.as_str() == key))
    };
    let present = |name: &str, aliases: &[String]| {
        fields.contains_key(name) || aliases.iter().any(|a| fields.contains_key(a))
    };
    let complete = properties
        .iter()
        .filter(|p| p.required)
        .all(|p| present(&p.name, &p.aliases));
    (complete && !fields.is_empty() && fields.keys().all(|key| known(key)))
        .then(|| Value::Array(vec![Value::Object(fields.clone())]))
}

/// Models sometimes stringify arrays and objects, so we try parsing the
/// string as JSON before giving up.
fn coerce_container(
    value: Value,
    expected: ParamKind,
    path: &mut JsonPath,
) -> Result<Value, ToolInputError> {
    if ParamKind::of(&value) == expected {
        return Ok(value);
    }
    if let Value::String(s) = &value
        && let Some(parsed) = coerce_str_to(s, expected)
    {
        log_coercion(path, ParamKind::String, expected, &value, &parsed);
        return Ok(parsed);
    }
    if expected == ParamKind::Array {
        let single = match &value {
            v if ParamKind::of(v) == ParamKind::Object => Some(value.clone()),
            Value::String(s) => coerce_str_to(s, ParamKind::Object),
            _ => None,
        };
        if let Some(obj) = single {
            let wrapped = Value::Array(vec![obj]);
            log_coercion(
                path,
                ParamKind::of(&value),
                ParamKind::Array,
                &value,
                &wrapped,
            );
            return Ok(wrapped);
        }
    }
    let got = ParamKind::of(&value);
    let preview = if let Value::String(s) = &value {
        Some(preview(s))
    } else {
        None
    };
    Err(ToolInputError::at(
        path,
        ToolInputErrorKind::TypeMismatch {
            expected,
            got,
            preview,
        },
    ))
}

fn f64_as_i64(f: f64) -> Option<i64> {
    (f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64).then_some(f as i64)
}

fn coerce_primitive(v: &Value, expected: ParamKind) -> Option<Value> {
    let s = v.as_str()?.trim();
    match expected {
        ParamKind::Integer => s
            .parse::<i64>()
            .ok()
            .or_else(|| f64_as_i64(s.parse::<f64>().ok()?))
            .map(Value::from),
        ParamKind::Number => s.parse::<f64>().ok().map(Value::from),
        ParamKind::Bool => parse_bool_like(s).map(Value::Bool),
        _ => None,
    }
}

/// Models stringify booleans, and some capitalize the word, so accept either
/// spelling in any case instead of bouncing the call back.
fn parse_bool_like(s: &str) -> Option<bool> {
    if s.eq_ignore_ascii_case("true") {
        Some(true)
    } else if s.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

fn coerce_str_to(s: &str, expected: ParamKind) -> Option<Value> {
    let trimmed = s.trim();
    if !matches!(trimmed.as_bytes().first(), Some(b'[' | b'{')) {
        return None;
    }

    if let Ok(parsed) = serde_json::from_str::<Value>(s)
        && ParamKind::of(&parsed) == expected
    {
        return Some(parsed);
    }

    let repaired = repair_loads(s, &RepairOpts::default()).ok()?;
    if ParamKind::of(&repaired) == expected {
        debug!(input = %preview(s), "repaired malformed JSON");
        Some(repaired)
    } else {
        None
    }
}

fn log_coercion(
    path: &JsonPath,
    from: ParamKind,
    to: ParamKind,
    original: &Value,
    coerced: &Value,
) {
    warn!(
        path = %path,
        from = %from,
        to = %to,
        original = %preview(&original.to_string()),
        coerced = %preview(&coerced.to_string()),
        "coerced tool param type"
    );
}

/// Sanitize a tool input schema to comply with OpenAI function-calling requirements.
///
/// OpenAI requires the top-level `parameters` of every function to be an object
/// schema with `properties` and `required` as an array. MCP servers and plugins
/// can return schemas that break these rules, so this function repairs them
/// before they are sent to a provider.
///
/// A root without `type` is always made an object. The root describes the named
/// arguments of a function, so nothing else fits, and strict providers (MiniMax,
/// Kimi) reject a function whose `parameters` is `{}`. Nested schemas keep their
/// own shape, where an empty `{}` still means "any value".
pub fn sanitize_tool_input_schema(mut schema: Value) -> Value {
    let original = schema.clone();
    if let Value::Object(map) = &mut schema {
        map.entry("type").or_insert_with(|| json!("object"));
    } else {
        schema = json!({ "type": "object" });
    }
    sanitize_property_schema(&mut schema);
    if schema != original {
        tracing::debug!(
            from = %original,
            to = %schema,
            "sanitized tool input schema"
        );
    }
    schema
}

fn sanitize_object_schema(map: &mut serde_json::Map<String, Value>) {
    if !map.contains_key("type") {
        map.insert("type".to_string(), json!("object"));
    }
    if !map.contains_key("properties") {
        // A schema with no properties is an open object, not a closed empty
        // one: without `additionalProperties` a schema-following generator
        // can only ever emit `{}` for it.
        map.insert(
            "properties".to_string(),
            Value::Object(serde_json::Map::new()),
        );
        map.entry("additionalProperties")
            .or_insert_with(|| json!(true));
    }
    sanitize_required(map);

    if let Some(props) = map.get_mut("properties").and_then(|p| p.as_object_mut()) {
        for (_, prop_schema) in props {
            sanitize_property_schema(prop_schema);
        }
    }
}

fn sanitize_property_schema(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            let type_str = map.get("type").and_then(|v| v.as_str());

            if type_str == Some("object") || (type_str.is_none() && map.contains_key("properties"))
            {
                sanitize_object_schema(map);
            } else if type_str == Some("array") || map.contains_key("prefixItems") {
                if map.get("type").is_none_or(Value::is_string) {
                    map.insert("type".to_string(), json!("array"));
                }
                sanitize_array_schema(map);
            }
            // Anything else (primitives, enums, type unions, anyOf/$ref, ...)
            // is left untouched: OpenAI is called with strict:false, so
            // unusual schemas pass and guessing only corrupts them.
        }
        Value::Array(arr) => {
            for item in arr {
                sanitize_property_schema(item);
            }
        }
        _ => {}
    }
}

fn sanitize_array_schema(map: &mut serde_json::Map<String, Value>) {
    // OpenAI provider does not support tuple items (prefixItems).
    // Only the first element is kept; multi-element tuples are a non-goal
    // for the current tool schema boundary.
    if let Some(prefix) = map.remove("prefixItems") {
        let items = match prefix {
            Value::Array(mut arr) if !arr.is_empty() => {
                let mut first = arr.remove(0);
                sanitize_property_schema(&mut first);
                first
            }
            _ => Value::Object(serde_json::Map::new()),
        };
        map.insert("items".to_string(), items);
    }

    if let Some(items) = map.get_mut("items") {
        if items.is_array() {
            let old = std::mem::take(items);
            let mut arr = match old {
                Value::Array(arr) => arr,
                _ => Vec::new(),
            };
            let new_items = if arr.is_empty() {
                Value::Object(serde_json::Map::new())
            } else {
                let mut first = arr.remove(0);
                sanitize_property_schema(&mut first);
                first
            };
            *items = new_items;
        } else {
            sanitize_property_schema(items);
        }
    } else {
        map.insert("items".to_string(), Value::Object(serde_json::Map::new()));
    }
}

fn sanitize_required(map: &mut serde_json::Map<String, Value>) {
    let prop_keys: HashSet<String> = map
        .get("properties")
        .and_then(|p| p.as_object())
        .map(|p| p.keys().cloned().collect())
        .unwrap_or_default();

    match map.get_mut("required") {
        Some(req_val) if req_val.is_object() => {
            map["required"] = Value::Array(Vec::new());
        }
        Some(Value::Array(arr)) => {
            arr.retain(|v| v.as_str().is_some_and(|s| prop_keys.contains(s)));
        }
        Some(_) => {
            map["required"] = Value::Array(Vec::new());
        }
        None => {}
    }
}

#[cfg(test)]
pub(crate) const BOUNDED_ERR_MAX: usize = 400;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use test_case::test_case;

    use super::*;

    const MSG_MISSING: &str = "required, expected";
    const MSG_REQUIRED_PREFIX: &str = ". Required: ";
    const MSG_REQUIRED_LIST: &str = "end, range, start.";
    const MSG_EXPECTED_ARRAY: &str = "expected array";
    const MSG_JSON_ENCODED_HINT: &str = "Pass a JSON array";
    const MSG_ENUM_ERROR: &str =
        "invalid tool input: expected one of [research, general], got \"human\"";
    const MSG_ENUM_ARGUMENTS_HINT: &str = ". Use \"research\" alone.";

    const ANY_DESCRIPTION: &str = "Any value";
    const ANY_PROP: &str = "value";
    const PATH_PROP: &str = "path";
    const TYPELESS_KEEPS_PROPERTIES: &str =
        "a schema that lists properties must keep them, whatever its type says";
    const ROOT_IS_NEVER_EMPTY: &str =
        "strict providers reject a function whose parameters is not an object schema";
    const TYPELESS_ROOT_NEVER_FAILS: &str =
        "guessing an object root must not fail the parse and take the whole plugin down";
    const EXPLICIT_OBJECT_STILL_FAILS: &str =
        "a schema that declares type object must still be rejected when it is malformed";

    fn prim(kind: ParamKind) -> ParamSchema {
        ParamSchema::Primitive {
            kind,
            description: String::new(),
        }
    }

    fn prop(name: &str, schema: ParamSchema, required: bool) -> Property {
        Property {
            name: name.to_owned(),
            schema: Arc::new(schema),
            required,
            aliases: Vec::new(),
            hint: String::new(),
        }
    }

    fn prop_aliased(
        name: &str,
        schema: ParamSchema,
        required: bool,
        aliases: Vec<String>,
    ) -> Property {
        Property {
            name: name.to_owned(),
            schema: Arc::new(schema),
            required,
            aliases,
            hint: String::new(),
        }
    }

    fn edit_entry() -> ParamSchema {
        ParamSchema::Object {
            properties: vec![
                prop("old_string", prim(ParamKind::String), true),
                prop("new_string", prim(ParamKind::String), true),
                prop("replace_all", prim(ParamKind::Bool), false),
            ],
            extra: false,
            description: String::new(),
        }
    }

    fn edits_array() -> ParamSchema {
        ParamSchema::Array {
            items: Arc::new(edit_entry()),
            accept_single: false,
            description: String::new(),
        }
    }

    fn multiedit_like() -> ParamSchema {
        ParamSchema::Object {
            properties: vec![
                prop("path", prim(ParamKind::String), true),
                prop("edits", edits_array(), true),
            ],
            extra: false,
            description: String::new(),
        }
    }

    fn mode_enum() -> ParamSchema {
        ParamSchema::Enum {
            variants: vec!["research".to_owned(), "general".to_owned()],
            aliases: Vec::new(),
            hint: String::new(),
            description: String::new(),
        }
    }

    #[test]
    fn param_kind_distinguishes_integer_from_number() {
        assert_eq!(ParamKind::of(&json!(3)), ParamKind::Integer);
        assert_eq!(ParamKind::of(&json!(1.5)), ParamKind::Number);
    }

    #[test]
    fn to_json_schema_omits_required_when_empty() {
        let all_optional = ParamSchema::Object {
            properties: vec![prop("hint", prim(ParamKind::String), false)],
            extra: false,
            description: String::new(),
        };
        let v = to_json_schema(&all_optional);
        assert!(
            v.get("required").is_none(),
            "empty required should be omitted, got: {v}"
        );
    }

    #[test]
    fn to_json_schema_object_is_closed_with_required_and_nested_items() {
        let v = to_json_schema(&multiedit_like());
        assert_eq!(v["type"], "object");
        assert_eq!(v["additionalProperties"], false);
        let req: Vec<&str> = v["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert_eq!(req, vec!["path", "edits"]);
        assert_eq!(v["properties"]["edits"]["type"], "array");
        assert_eq!(v["properties"]["edits"]["items"]["type"], "object");
        assert_eq!(
            v["properties"]["edits"]["items"]["additionalProperties"],
            false
        );
    }

    #[test]
    fn validate_missing_required_nested_has_dotted_path_and_display() {
        let err = validate(
            &multiedit_like(),
            json!({"path": "/x", "edits": [{"old_string": "a"}]}),
        )
        .unwrap_err();
        assert!(matches!(err.kind, ToolInputErrorKind::Missing { .. }));
        assert_eq!(err.path.to_string(), "edits[0].new_string");
        let rendered = err.to_string();
        assert!(rendered.contains(MSG_MISSING), "render: {rendered}");
    }

    #[test]
    fn missing_required_names_the_unknown_keys_and_the_property_hint() {
        let schema_json = json!({
            "type": "object",
            "properties": {
                "old_string": {
                    "type": "string",
                    "required": true,
                    "hint": "Use multiedit for several edits.",
                },
                "new_string": {
                    "type": "string",
                    "required": true,
                    "hint": "Use multiedit for several edits.",
                },
            },
        });
        let schema = try_from_json(&schema_json).unwrap();
        let err = validate(&schema, json!({"edits": [{"old_string": "a"}]})).unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains(MSG_MISSING), "render: {rendered}");
        assert!(
            rendered.contains("Unknown keys: \"edits\""),
            "render: {rendered}"
        );
        assert!(
            rendered.ends_with("Use multiedit for several edits."),
            "render: {rendered}"
        );
    }

    #[test_case(json!({"end": 2}), Some(MSG_REQUIRED_LIST) ; "every_required_parameter")]
    #[test_case(json!({"start": 1, "end": 2, "range": {}}), None ; "nothing_for_a_lone_required_parameter")]
    fn missing_required_lists_what_the_object_requires(input: Value, listed: Option<&str>) {
        let integer = json!({ "type": "integer", "required": true });
        let schema_json = json!({
            "type": "object",
            "properties": {
                "end": integer,
                "note": { "type": "string" },
                "range": {
                    "type": "object",
                    "required": true,
                    "properties": { "path": { "type": "string", "required": true } },
                },
                "start": integer,
            },
        });
        let schema = try_from_json(&schema_json).unwrap();
        let rendered = validate(&schema, input).unwrap_err().to_string();
        assert_eq!(
            rendered
                .split_once(MSG_REQUIRED_PREFIX)
                .map(|(_, list)| list),
            listed,
            "render: {rendered}"
        );
    }

    #[test]
    fn missing_required_omits_the_unknown_list_when_there_is_none() {
        let err = validate(&multiedit_like(), json!({"path": "/x"})).unwrap_err();
        assert!(!err.to_string().contains("Unknown keys"), "render: {err}");
    }

    #[test]
    fn unknown_key_list_is_capped_and_says_how_many_are_left_out() {
        let schema_json = json!({
            "type": "object",
            "properties": { "path": { "type": "string", "required": true } },
        });
        let schema = try_from_json(&schema_json).unwrap();
        let input = json!({"aaaa": 1, "bbbb": 2, "cccc": 3, "dddd": 4, "eeee": 5});
        let err = validate(&schema, input).unwrap_err();
        let rendered = err.to_string();
        assert!(
            rendered.contains(r#"Unknown keys: "aaaa", "bbbb", "cccc" and 2 more"#),
            "render: {rendered}"
        );
    }

    #[test]
    fn coerce_stringified_json_array_is_accepted() {
        let input = json!({
            "path": "/x",
            "edits": r#"[{"old_string": "a", "new_string": "b"}]"#
        });
        let out = validate(&multiedit_like(), input).unwrap();
        assert_eq!(out["edits"][0]["old_string"], "a");
    }

    #[test]
    fn coerce_stringified_array_with_bad_inner_item_reports_nested_path() {
        let input = json!({
            "path": "/x",
            "edits": r#"[{"old_string": "a"}]"#
        });
        let err = validate(&multiedit_like(), input).unwrap_err();
        assert_eq!(err.path.to_string(), "edits[0].new_string");
        assert!(matches!(err.kind, ToolInputErrorKind::Missing { .. }));
    }

    #[test]
    fn huge_string_for_array_has_bounded_error_with_hint() {
        let huge: String = "x".repeat(50 * 1024);
        let input = json!({"path": "/x", "edits": huge});
        let err = validate(&multiedit_like(), input).unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.len() < BOUNDED_ERR_MAX, "too long: {rendered}");
        assert!(rendered.contains(MSG_EXPECTED_ARRAY));
        assert!(rendered.contains(MSG_JSON_ENCODED_HINT));
    }

    #[test_case(json!("30"),                     ParamKind::Integer, Some(json!(30))   ; "string_to_integer")]
    #[test_case(json!(" 42"),                    ParamKind::Integer, Some(json!(42))   ; "whitespace_trimmed")]
    #[test_case(json!("-5"),                     ParamKind::Integer, Some(json!(-5))   ; "negative")]
    #[test_case(json!(""),                       ParamKind::Integer, None              ; "empty_string")]
    #[test_case(json!("30, \"offset\": 2075"),   ParamKind::Integer, None              ; "embedded_trailing_fields_rejected")]
    #[test_case(json!("-3-5"),                   ParamKind::Integer, None              ; "malformed_number_rejected")]
    #[test_case(json!("20.0"),                    ParamKind::Integer, Some(json!(20))   ; "float_string_to_integer")]
    #[test_case(json!("20.5"),                    ParamKind::Integer, None              ; "fractional_float_string_rejected")]
    #[test_case(json!("NaN"),                     ParamKind::Integer, None              ; "nan_string_rejected")]
    #[test_case(json!("inf"),                     ParamKind::Integer, None              ; "inf_string_rejected")]
    #[test_case(json!("1.25"),                   ParamKind::Number,  Some(json!(1.25)) ; "string_to_float")]
    #[test_case(json!("true"),                   ParamKind::Bool,    Some(json!(true)) ; "string_to_true")]
    #[test_case(json!("false"),                  ParamKind::Bool,    Some(json!(false)) ; "string_to_false")]
    #[test_case(json!("True"),                   ParamKind::Bool,    Some(json!(true)) ; "capitalized_string_to_true")]
    #[test_case(json!("FALSE"),                  ParamKind::Bool,    Some(json!(false)) ; "uppercase_string_to_false")]
    #[test_case(json!("yes"),                    ParamKind::Bool,    None              ; "non_bool_word_rejected")]
    #[test_case(json!(30),                       ParamKind::Integer, None              ; "already_correct_type_no_coercion")]
    fn coerce_primitive_cases(value: Value, expected: ParamKind, wanted: Option<Value>) {
        assert_eq!(coerce_primitive(&value, expected), wanted);
    }

    #[test]
    fn preview_escapes_and_truncates_on_char_boundary() {
        assert_eq!(preview("a\nb\"c"), "\"a\\nb\\\"c\"");

        let long: String = "\u{1F600}".repeat(PARAM_PREVIEW_MAX);
        let out = preview(&long);
        assert!(out.ends_with(&format!("{PREVIEW_SUFFIX}\"")));
        assert!(out.len() <= PARAM_PREVIEW_MAX + PREVIEW_SUFFIX.len() + 2);
    }

    #[test]
    fn enum_errors_report_type_mismatch_and_render_variants() {
        let type_err = validate(&mode_enum(), json!(42)).unwrap_err();
        assert!(matches!(
            type_err.kind,
            ToolInputErrorKind::TypeMismatch {
                expected: ParamKind::String,
                got: ParamKind::Integer,
                ..
            }
        ));

        let value_err = validate(&mode_enum(), json!("human")).unwrap_err();
        let rendered = value_err.to_string();
        assert_eq!(rendered, MSG_ENUM_ERROR);
    }

    #[test]
    fn enum_error_carries_the_schema_hint() {
        let schema_json = json!({
            "type": "string",
            "enum": ["list", "read"],
            "hint": "Use the command that matches what you need.",
        });
        let schema = try_from_json(&schema_json).unwrap();
        let rendered = validate(&schema, json!("search")).unwrap_err().to_string();
        assert!(
            rendered.ends_with("Use the command that matches what you need."),
            "render: {rendered}"
        );
    }

    #[test_case("research notes.md tags: [a]", true ; "space_separated_arguments")]
    #[test_case("research\tnotes.md", true ; "tab_separated_arguments")]
    #[test_case("research\nnotes.md", true ; "newline_separated_arguments")]
    #[test_case("research\u{2003}notes.md", true ; "unicode_whitespace")]
    #[test_case("research ", true ; "trailing_whitespace")]
    #[test_case("researcher notes.md", false ; "partial_variant")]
    #[test_case("research=notes.md", false ; "no_whitespace")]
    #[test_case("human notes.md", false ; "unknown_variant")]
    fn enum_errors_hint_when_arguments_follow_a_variant(input: &str, has_hint: bool) {
        let err = validate(&mode_enum(), json!(input)).unwrap_err();
        assert!(matches!(err.kind, ToolInputErrorKind::NotInEnum { .. }));
        assert_eq!(err.to_string().contains(MSG_ENUM_ARGUMENTS_HINT), has_hint);
    }

    #[test]
    fn enum_accepts_exact_multiword_variant() {
        let schema = ParamSchema::Enum {
            variants: vec!["research".to_owned(), "research notes".to_owned()],
            aliases: Vec::new(),
            hint: String::new(),
            description: String::new(),
        };
        let input = json!("research notes");
        assert_eq!(validate(&schema, input.clone()).unwrap(), input);
    }

    #[test]
    fn value_alias_resolves_and_stays_out_of_the_advertised_enum() {
        let schema_json = json!({
            "type": "string",
            "enum": ["pending", "completed"],
            "value_alias": {"done": "completed"},
        });
        let schema = try_from_json(&schema_json).unwrap();
        assert_eq!(validate(&schema, json!("done")).unwrap(), json!("completed"));
        assert_eq!(
            to_json_schema(&schema),
            json!({"type": "string", "enum": ["pending", "completed"]})
        );
    }

    #[test]
    fn value_alias_target_must_be_a_variant() {
        let schema_json = json!({
            "type": "string",
            "enum": ["pending"],
            "value_alias": {"done": "finished"},
        });
        let err = try_from_json(&schema_json).unwrap_err();
        assert!(err.contains("is not an enum variant"), "err: {err}");
    }

    #[test]
    fn optional_null_treated_as_absent() {
        let schema = ParamSchema::Object {
            properties: vec![
                prop("name", prim(ParamKind::String), true),
                prop("hint", prim(ParamKind::String), false),
            ],
            extra: false,
            description: String::new(),
        };
        let out = validate(&schema, json!({"name": "x", "hint": null})).unwrap();
        assert_eq!(out["name"], "x");
        assert!(out.get("hint").is_none());
    }

    #[test]
    fn validate_float_number_coerced_to_integer() {
        let schema = prim(ParamKind::Integer);
        assert_eq!(validate(&schema, json!(20.0)).unwrap(), json!(20));
        assert!(validate(&schema, json!(20.5)).is_err());
    }

    #[test]
    fn extra_keys_dropped() {
        let schema = ParamSchema::Object {
            properties: vec![prop("name", prim(ParamKind::String), true)],
            extra: false,
            description: String::new(),
        };
        let out = validate(&schema, json!({"name": "x", "extra": 42})).unwrap();
        assert!(out.get("extra").is_none());
    }

    /// A schema that opts in with `additionalProperties: true` keeps the keys
    /// it does not declare: a tool whose parameters arrive both nested and
    /// flat must not lose the flat ones before its own handler runs.
    #[test]
    fn extra_keys_kept_when_object_is_open() {
        let schema = ParamSchema::Object {
            properties: vec![prop("name", prim(ParamKind::String), true)],
            extra: true,
            description: String::new(),
        };
        let out = validate(&schema, json!({"name": "x", "extra": 42, "more": [1]})).unwrap();
        assert_eq!(out, json!({"name": "x", "extra": 42, "more": [1]}));
    }

    #[test]
    fn try_from_json_reads_additional_properties() {
        let open = try_from_json(&json!({
            "type": "object",
            "additionalProperties": true,
            "properties": { "name": { "type": "string" } },
        }))
        .expect("open object schema must parse");
        assert!(matches!(&*open, ParamSchema::Object { extra: true, .. }));

        let strict = try_from_json(&json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "name": { "type": "string" } },
        }))
        .expect("strict object schema must parse");
        assert!(matches!(&*strict, ParamSchema::Object { extra: false, .. }));

        // Absent by default, and dropping stays the answer there.
        let implied = try_from_json(&json!({
            "type": "object",
            "properties": { "name": { "type": "string" } },
        }))
        .expect("flagless object schema must parse");
        assert!(matches!(&*implied, ParamSchema::Object { extra: false, .. }));
    }

    /// What the model is told must agree with what the validator does: an
    /// open object advertises `additionalProperties: true`, a strict one
    /// `false`, so a round trip through the JSON schema preserves the flag.
    #[test]
    fn to_json_schema_mirrors_the_extra_flag() {
        let open = to_json_schema(&ParamSchema::Object {
            properties: vec![prop("name", prim(ParamKind::String), true)],
            extra: true,
            description: String::new(),
        });
        assert_eq!(open["additionalProperties"], json!(true));

        let strict = to_json_schema(&ParamSchema::Object {
            properties: vec![prop("name", prim(ParamKind::String), true)],
            extra: false,
            description: String::new(),
        });
        assert_eq!(strict["additionalProperties"], json!(false));

        let recovered = try_from_json(&open).expect("round trip must parse");
        assert!(matches!(&*recovered, ParamSchema::Object { extra: true, .. }));
        let recovered = try_from_json(&strict).expect("round trip must parse");
        assert!(matches!(
            &*recovered,
            ParamSchema::Object { extra: false, .. }
        ));
    }

    #[test_case(ParamKind::String,  json!("hello"), json!(42)    ; "string_accepts_string_rejects_int")]
    #[test_case(ParamKind::Integer, json!(7),        json!("no") ; "integer_accepts_int_rejects_string")]
    #[test_case(ParamKind::Bool,    json!(true),     json!(1)    ; "bool_accepts_bool_rejects_int")]
    fn roundtrip_primitive(kind: ParamKind, good: Value, bad: Value) {
        let schema = prim(kind);
        let json_schema = to_json_schema(&schema);
        let recovered = try_from_json(&json_schema).expect("try_from_json failed");
        assert!(validate(&recovered, good).is_ok());
        assert!(validate(&recovered, bad).is_err());
    }

    #[test]
    fn roundtrip_object() {
        let schema = ParamSchema::Object {
            properties: vec![
                prop("name", prim(ParamKind::String), true),
                prop("count", prim(ParamKind::Integer), false),
            ],
            extra: false,
            description: String::new(),
        };
        let json_schema = to_json_schema(&schema);
        let recovered = try_from_json(&json_schema).expect("try_from_json failed");
        assert!(validate(&recovered, json!({"name": "x", "count": 3})).is_ok());
        assert!(validate(&recovered, json!({"name": "x"})).is_ok());
        assert!(validate(&recovered, json!({"count": 3})).is_err());
    }

    #[test]
    fn try_from_json_inline_required() {
        let schema_json = json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "required": true },
                "hint": { "type": "string" },
            }
        });
        let schema = try_from_json(&schema_json).unwrap();
        assert!(validate(&schema, json!({"path": "/x"})).is_ok());
        assert!(validate(&schema, json!({"hint": "y"})).is_err());
    }

    #[test]
    fn try_from_json_typeless_with_properties_is_an_object() {
        let schema_json = json!({
            "properties": { PATH_PROP: { "type": "string" } },
            "required": [PATH_PROP],
        });
        let schema = try_from_json(&schema_json).unwrap();
        assert_eq!(
            to_json_schema(&schema)["properties"][PATH_PROP]["type"],
            json!("string"),
            "{TYPELESS_KEEPS_PROPERTIES}"
        );
        assert!(validate(&schema, json!({})).is_err());
    }

    #[test]
    fn try_from_json_typeless_root_with_broken_property_degrades_to_any() {
        let properties = json!({ ANY_PROP: {"type": "array"} });
        let typeless = try_from_json(&json!({ "properties": properties, "description": "typeless broken probe" })).unwrap();
        assert!(
            matches!(&*typeless, ParamSchema::Any { .. }),
            "{TYPELESS_ROOT_NEVER_FAILS}"
        );

        let explicit = try_from_json(&json!({ "type": "object", "properties": properties }));
        assert!(explicit.is_err(), "{EXPLICIT_OBJECT_STILL_FAILS}");
    }

    #[test_case(json!({"a": 1}) ; "object_passes_through")]
    #[test_case(json!("{\"a\": 1}") ; "stringified_object_is_decoded")]
    fn open_object_keeps_keys_and_decodes_strings(value: Value) {
        let schema = try_from_json(&json!({ "type": "object" })).unwrap();
        assert_eq!(
            to_json_schema(&schema),
            json!({ "type": "object", "additionalProperties": true })
        );
        assert_eq!(validate(&schema, value).unwrap(), json!({"a": 1}));
        assert!(validate(&schema, json!([1])).is_err());
    }

    /// The cache tests inspect strong counts, so they must not interleave:
    /// only one of them touches the shared map at a time.
    static CACHE_TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(Mutex::default);

    /// A distinct schema text every time, so each test owns its tree no
    /// matter which others ran before it.
    fn sample_schema_json() -> Value {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        json!({
            "type": "object",
            "properties": {
                PATH_PROP: { "type": "string" },
                "probe": { "type": "integer" },
            },
            "description": format!("schema under test {unique}"),
        })
    }

    #[test]
    fn try_from_json_caches_a_schema_once() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let schema_json = sample_schema_json();
        let first = try_from_json(&schema_json).unwrap();
        assert!(Arc::ptr_eq(&first, &try_from_json(&schema_json).unwrap()));
        assert_eq!(Arc::strong_count(&first), 2, "both handles must share one tree");
    }

    /// A replaced schema must hand back a fresh tree and let the old one go.
    #[test]
    fn try_from_json_replaces_a_changed_schema() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let original = sample_schema_json();
        let replaced = json!({
            "type": "object",
            "properties": {
                PATH_PROP: { "type": "integer" },
                "probe": { "type": "integer" },
            },
            "description": "a different schema",
        });

        let old = try_from_json(&original).unwrap();
        assert!(
            Arc::ptr_eq(&old, &try_from_json(&original).unwrap()),
            "identical JSON must reuse the tree"
        );

        let rebuilt = try_from_json(&replaced).unwrap();
        assert!(
            validate(&rebuilt, json!({ PATH_PROP: 3 })).is_ok(),
            "the replacement must validate as the new schema"
        );
        assert!(validate(&rebuilt, json!({ PATH_PROP: "str" })).is_err());

        // Both keys stay cached: a new key must not evict the old entry.
        assert!(
            Arc::ptr_eq(&old, &try_from_json(&original).unwrap()),
            "inserting a different key must not evict the cached schema"
        );
        assert!(
            Arc::ptr_eq(&rebuilt, &try_from_json(&replaced).unwrap()),
            "the new key must be cached too"
        );

        // Releasing the map entries must free both trees: nothing was leaked
        // into `'static`.
        SCHEMAS.lock().unwrap().clear();
        assert_eq!(Arc::strong_count(&old), 1, "old schema leaked");
        assert_eq!(Arc::strong_count(&rebuilt), 1, "replaced schema leaked");
    }

    #[test]
    fn try_from_json_releasing_the_cache_drops_the_schema() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let schema_json = sample_schema_json();
        let schema = try_from_json(&schema_json).unwrap();
        let handle = Arc::clone(&schema);
        drop(schema);

        SCHEMAS.lock().unwrap().clear();

        assert_eq!(
            Arc::strong_count(&handle),
            1,
            "clearing the cache must drop the schema the map owned"
        );
        drop(handle);
    }

    #[test]
    fn try_from_json_does_not_cache_a_broken_schema() {
        let broken = json!({ "type": "array" });
        assert_eq!(try_from_json(&broken).unwrap_err(), ARRAY_MISSING_ITEMS);
        assert_eq!(try_from_json(&broken).unwrap_err(), ARRAY_MISSING_ITEMS);
    }

    /// Past `SCHEMAS_MAX` entries the cache clears itself; rebuild-on-demand
    /// is the whole safety story, since callers own their `Arc`s.
    #[test]
    fn try_from_json_cache_stays_bounded() {
        let _guard = CACHE_TEST_LOCK.lock().unwrap();
        let probe = json!({ "description": "bound probe" });
        // Two passes: concurrent tests keep inserting, so only a full second
        // pass guarantees the bound is crossed and the cache cleared.
        for pass in 0..2 {
            for i in 0..SCHEMAS_MAX {
                let v = if pass == 0 && i == SCHEMAS_MAX - 1 {
                    probe.clone()
                } else {
                    json!({ "description": format!("bound filler {pass}-{i}") })
                };
                try_from_json(&v).unwrap();
            }
        }
        // The map is now at the bound, so one more insert must clear first:
        // the probe entry can never come back on its own.
        let after = json!({ "description": "after the bound" });
        try_from_json(&after).unwrap();
        let cache = SCHEMAS.lock().unwrap();
        assert!(
            !cache.contains_key(&probe.to_string()),
            "crossing the bound must clear the cache"
        );
        assert!(cache.contains_key(&after.to_string()));
    }

    #[test_case(json!({}) ; "empty_schema")]
    #[test_case(json!({"description": ANY_DESCRIPTION}) ; "description_only")]
    fn try_from_json_without_properties_is_any(schema_json: Value) {
        let schema = try_from_json(&schema_json).unwrap();
        assert!(matches!(&*schema, ParamSchema::Any { .. }));
        assert!(validate(&schema, json!({"anything": 1})).is_ok());
    }

    #[test]
    fn coerce_stringified_array_with_unescaped_inner_quotes_via_repair() {
        let broken = r#"[{"old_string": "const x = { \"color\": 1 };", "new_string": "fixed"}]"#;
        let input = json!({"path": "/x", "edits": broken});
        let out = validate(&multiedit_like(), input).unwrap();
        assert_eq!(out["edits"][0]["new_string"], "fixed");
    }

    #[test]
    fn coerce_single_object_wrapped_as_array() {
        let input = json!({
            "path": "/x",
            "edits": {"old_string": "a", "new_string": "b"}
        });
        let out = validate(&multiedit_like(), input).unwrap();
        assert_eq!(out["edits"][0]["old_string"], "a");
    }

    /// The shape models send to `question` when they flatten one question.
    fn question_like() -> Arc<ParamSchema> {
        try_from_json(&json!({
            "type": "object",
            "required": ["questions"],
            "properties": {
                "questions": {
                    "type": "array",
                    "accept_single": true,
                    "items": {
                        "type": "object",
                        "required": ["question"],
                        "properties": {
                            "question": { "type": "string" },
                            "header": { "type": "string" },
                            "options": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "required": ["label"],
                                    "properties": { "label": { "type": "string" } },
                                },
                            },
                        },
                    },
                },
            },
        }))
        .unwrap()
    }

    #[test]
    fn accept_single_wraps_a_flattened_item() {
        let out = validate(
            &question_like(),
            json!({
                "question": "Pick a color",
                "header": "Color",
                "options": r#"[{"label": "Red"}]"#,
            }),
        )
        .unwrap();
        assert_eq!(out["questions"][0]["question"], "Pick a color");
        assert_eq!(out["questions"][0]["options"][0]["label"], "Red");
    }

    #[test]
    fn accept_single_needs_every_required_item_field() {
        let err = validate(&question_like(), json!({"header": "Color"})).unwrap_err();
        assert!(matches!(err.kind, ToolInputErrorKind::Missing { .. }));
        assert_eq!(err.path.to_string(), "questions");
    }

    #[test]
    fn coerce_stringified_single_object_wrapped_as_array() {
        let input = json!({
            "path": "/x",
            "edits": r#"{"old_string": "a", "new_string": "b"}"#
        });
        let out = validate(&multiedit_like(), input).unwrap();
        assert_eq!(out["edits"][0]["old_string"], "a");
    }

    #[test]
    fn prose_string_where_array_expected_still_errors() {
        let input = json!({"path": "/x", "edits": "please edit the file"});
        let err = validate(&multiedit_like(), input).unwrap_err();
        assert!(matches!(
            err.kind,
            ToolInputErrorKind::TypeMismatch {
                expected: ParamKind::Array,
                ..
            }
        ));
    }

    fn alias_schema() -> ParamSchema {
        ParamSchema::Object {
            properties: vec![
                prop_aliased(
                    "path",
                    prim(ParamKind::String),
                    true,
                    vec!["file_path".to_owned()],
                ),
                prop("content", prim(ParamKind::String), true),
            ],
            extra: false,
            description: String::new(),
        }
    }

    #[test_case(json!({"file_path": "/x", "content": "hi"}), "/x" ; "alias_resolves_to_canonical")]
    #[test_case(json!({"path": "/real", "file_path": "/alias", "content": "hi"}), "/real" ; "canonical_wins_over_alias")]
    fn alias_resolution(input: Value, expected_path: &str) {
        let out = validate(&alias_schema(), input).unwrap();
        assert_eq!(out["path"], expected_path);
    }

    #[test_case(json!({"alias": "file_path"}), json!({"file_path": "/x"}) ; "single_string_alias")]
    #[test_case(json!({"alias": ["file_path", "fp"]}), json!({"fp": "/x"}) ; "array_alias")]
    fn try_from_json_alias_parsing(alias_field: Value, input: Value) {
        let mut schema_json = json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "required": true },
            }
        });
        schema_json["properties"]["path"]
            .as_object_mut()
            .unwrap()
            .extend(alias_field.as_object().unwrap().clone());
        let schema = try_from_json(&schema_json).unwrap();
        assert!(validate(&schema, input).is_ok());
    }

    #[test_case(json!({"type": "string"}) ; "type_string_root")]
    #[test_case(json!({"type": "integer"}) ; "type_integer_root")]
    #[test_case(json!({"type": "boolean"}) ; "type_boolean_root")]
    #[test_case(json!({"type": "array", "items": {"type": "string"}}) ; "type_array_root")]
    fn sanitize_typed_root_is_unchanged(input: Value) {
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(result, input);
    }

    #[test_case(json!({}), json!({"type": "object", "properties": {}, "additionalProperties": true}) ; "empty_root")]
    #[test_case(json!(null), json!({"type": "object", "properties": {}, "additionalProperties": true}) ; "missing_root")]
    #[test_case(json!({"description": ANY_DESCRIPTION}), json!({"description": ANY_DESCRIPTION, "type": "object", "properties": {}, "additionalProperties": true}) ; "description_only_root")]
    #[test_case(json!({"required": ["path"]}), json!({"type": "object", "properties": {}, "required": [], "additionalProperties": true}) ; "typeless_root")]
    #[test_case(json!({"enum": [1, 2, 3]}), json!({"enum": [1, 2, 3], "type": "object", "properties": {}, "additionalProperties": true}) ; "enum_root")]
    fn sanitize_forces_object_root(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected, "{ROOT_IS_NEVER_EMPTY}");
    }

    #[test_case(json!({}) ; "empty_schema_any")]
    #[test_case(json!({"description": ANY_DESCRIPTION}) ; "description_only_any")]
    fn sanitize_keeps_nested_any_open(any_schema: Value) {
        let input = json!({"type": "object", "properties": { ANY_PROP: any_schema }});
        assert_eq!(sanitize_tool_input_schema(input.clone()), input);
    }

    #[test_case(json!({"type": "object", "required": {}}), json!({"type": "object", "properties": {}, "required": [], "additionalProperties": true}) ; "required_object")]
    #[test_case(json!({"type": "object", "required": {"foo": true}}), json!({"type": "object", "properties": {}, "required": [], "additionalProperties": true}) ; "required_object_with_content")]
    fn sanitize_required_object_to_array(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected);
    }

    #[test_case(json!({"type": "array", "prefixItems": [{"type": "string"}]}), json!({"type": "array", "items": {"type": "string"}}) ; "prefixitems_to_items")]
    fn sanitize_prefixitems_to_items(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected);
    }

    #[test_case(json!({"type": "object", "properties": {"foo": {"type": "string"}}, "required": ["foo", "bar"]}), json!({"type": "object", "properties": {"foo": {"type": "string"}}, "required": ["foo"]}) ; "required_filters_missing_props")]
    fn sanitize_required_filters_missing_properties(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected);
    }

    #[test_case(json!({"type": "object", "properties": {"foo": {"type": "string", "prefixItems": [{"type": "integer"}]}}}), json!({"type": "object", "properties": {"foo": {"type": "array", "items": {"type": "integer"}}}}) ; "nested_prefixitems")]
    fn sanitize_nested_prefixitems(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected);
    }

    #[test]
    fn sanitize_does_not_wrap_primitive_properties() {
        let input = json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout": {"type": "integer"}
            },
            "required": ["command"],
            "additionalProperties": false
        });
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(result, input);
    }

    #[test]
    fn sanitize_preserves_valid_schema() {
        let valid = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "count": {"type": "integer"}
            },
            "required": ["path"],
            "additionalProperties": false
        });
        let result = sanitize_tool_input_schema(valid.clone());
        assert_eq!(result, valid);
    }

    #[test]
    fn sanitize_leaves_primitive_with_description_unchanged() {
        let input = json!({
            "type": "string",
            "description": "A string value"
        });
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(result, input);
    }

    #[test_case(json!({"type": ["string", "null"]}) ; "type_union")]
    #[test_case(json!({"type": ["object", "null"], "properties": {}}) ; "nullable_object_union")]
    #[test_case(json!({"type": ["array", "null"], "items": {"type": "string"}}) ; "nullable_array_union")]
    fn sanitize_leaves_unrecognized_untouched(input: Value) {
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(result, input);
    }

    #[test]
    fn sanitize_leaves_nested_unrecognized_untouched() {
        let input = json!({
            "type": "object",
            "properties": {
                "mode": {"enum": [1, 2, 3]},
                "name": {"type": ["string", "null"]},
                "tags": {"items": {"type": "string"}}
            }
        });
        let result = sanitize_tool_input_schema(input.clone());
        assert_eq!(result, input);
    }

    #[test]
    fn sanitize_keeps_type_union_when_converting_prefix_items() {
        let input = json!({
            "type": "object",
            "properties": {
                "pair": {"type": ["array", "null"], "prefixItems": [{"type": "string"}]}
            }
        });
        let result = sanitize_tool_input_schema(input);
        assert_eq!(
            result["properties"]["pair"],
            json!({"type": ["array", "null"], "items": {"type": "string"}})
        );
    }

    #[test_case(json!({"type": "object"}), json!({"type": "object", "properties": {}, "additionalProperties": true}) ; "open_object_root")]
    #[test_case(json!({"type": "object", "properties": {"a": {"type": "string"}}}), json!({"type": "object", "properties": {"a": {"type": "string"}}}) ; "declared_properties_untouched")]
    #[test_case(json!({"type": "object", "additionalProperties": false}), json!({"type": "object", "properties": {}, "additionalProperties": false}) ; "explicitly_closed_kept")]
    #[test_case(json!({"type": "object", "additionalProperties": {"type": "string"}}), json!({"type": "object", "properties": {}, "additionalProperties": {"type": "string"}}) ; "map_value_schema_kept")]
    fn sanitize_marks_propertyless_objects_open(input: Value, expected: Value) {
        let result = sanitize_tool_input_schema(input);
        assert_eq!(result, expected);
    }
}
