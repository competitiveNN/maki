use std::ffi::c_void;

use mlua::{FromLua, IntoLua, Lua, LuaSerdeExt, Result as LuaResult, Table, Value};
use serde_json::{Number, Value as JsonValue};

use crate::api::image::LuaImage;

pub(crate) const NIL_TOOL_RESULT_ERR: &str = "tool returned nil without an error message";
pub(crate) const UNSUPPORTED_JSON_VALUE_ERR: &str = "cannot convert to JSON a value of type";
const UNSUPPORTED_JSON_KEY_ERR: &str = "cannot make a JSON object key from a key of type";
const RECURSIVE_TABLE_ERR: &str = "cannot convert to JSON a table that contains itself";
const TOO_DEEP_ERR: &str = "cannot convert to JSON tables nested deeper than";
pub(crate) const UNKNOWN_FIELD_ERR: &str = "unknown field";
pub(crate) const REQUIRED_ERR: &str = "is required";
const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_992.0;

/// How many nulls an array encoding may invent for keys the table does not
/// hold. A JSON null arrives as an absent Lua key, so a round trip has to be
/// able to put a few back, but nothing bounds the largest key a table carries.
/// Past this the table is a sparse map, not an array, and the object encoding
/// keeps every key while allocating per entry.
const MAX_ARRAY_HOLES: usize = 4096;
/// lua-cjson's `encode_sparse_array` defaults, so a table `vim.json.encode`
/// writes as an array is an array here too. Plugins copy that code over.
/// cjson errors on a table sparser than this, we write an object instead.
const SPARSE_ARRAY_SAFE_LEN: usize = 10;
const SPARSE_ARRAY_RATIO: usize = 2;
/// How deep a JSON conversion follows nested tables, so a deep structure
/// fails instead of overflowing the stack. Same as mlua's serde limit.
const MAX_JSON_DEPTH: usize = 128;
/// Bytes of string content one [`json_to_lua_bounded`] conversion may build.
/// Tool payloads are read once by a handler or hook, and a multi-MB output
/// becomes many small Lua strings inside the heap every plugin shares, so
/// past this a payload is cut instead of copied whole. Well above the 50 KiB
/// default tool output cap, so ordinary payloads stay exact.
pub(crate) const MAX_CONVERT_BYTES: usize = 256 * 1024;
/// Table slots a bounded conversion reserves up front; Luau grows the
/// table amortized for elements that actually fit the budget.
const BOUNDED_CAP: usize = 64;

/// An `Option<T>` that reads `maki.NIL` as `None`. mlua reads any non-nil
/// value as `Some`, so a field from `maki.json.decode` that held null would
/// count as set, and an `Option<String>` would throw on it. `#[lua_fn]` reads
/// every `Option<T>` parameter through this.
pub(crate) struct NilAsNone<T>(pub(crate) Option<T>);

impl<T: FromLua> FromLua for NilAsNone<T> {
    fn from_lua(value: Value, lua: &Lua) -> LuaResult<Self> {
        if value.is_null() {
            return Ok(Self(None));
        }
        Option::<T>::from_lua(value, lua).map(Self)
    }
}

/// The way the host reads an optional key from a plugin's table. Absent, nil
/// and `maki.NIL` all give `None`, so a table straight from `maki.json.decode`
/// works and `{ focus = maki.NIL }` never reads as `focus = true`.
/// `get::<Option<T>>` and `get::<bool>` miss that, and a test keeps them out.
pub(crate) trait TableExt {
    /// Errors only when the value is there and has the wrong type.
    fn opt<T: FromLua>(&self, key: impl IntoLua) -> LuaResult<Option<T>>;

    /// mlua reads `bool` by Lua truthiness and never fails, so `get::<bool>`
    /// answers `Ok(false)` for a missing key and quietly kills whatever
    /// `unwrap_or(true)` sat behind it. `Option<bool>` keeps absent apart from
    /// an explicit `false`.
    fn opt_bool(&self, key: &str) -> Option<bool> {
        self.opt(key).ok().flatten()
    }

    /// A size or a timeout, where `0` means "use the default", so
    /// it gives `None` like a missing key. There is no ceiling here on purpose:
    /// sizes are capped where the buffer is taken, so no caller can forget it.
    /// The error names {key} because mlua's conversion error does not.
    fn opt_nonzero<T: FromLua + PartialEq + Default>(&self, key: &str) -> LuaResult<Option<T>> {
        let value = self
            .opt::<T>(key)
            .map_err(|e| mlua::Error::runtime(format!("invalid {key}: {e}")))?;
        Ok(value.filter(|v| *v != T::default()))
    }
}

impl TableExt for Table {
    fn opt<T: FromLua>(&self, key: impl IntoLua) -> LuaResult<Option<T>> {
        Ok(self.get::<NilAsNone<T>>(key)?.0)
    }
}

/// A missing `opts` table reads like an empty one.
impl TableExt for Option<&Table> {
    fn opt<T: FromLua>(&self, key: impl IntoLua) -> LuaResult<Option<T>> {
        match self {
            Some(table) => table.opt(key),
            None => Ok(None),
        }
    }
}

pub(crate) fn bytes_arg(val: &Value, what: &str) -> LuaResult<Vec<u8>> {
    match val {
        Value::String(s) => Ok(s.as_bytes().to_vec()),
        Value::Buffer(b) => Ok(b.to_vec()),
        _ => Err(mlua::Error::runtime(format!(
            "{what}: expected string or buffer, got {}",
            val.type_name()
        ))),
    }
}

pub(crate) fn required<T: mlua::FromLua>(opts: &Table, context: &str, key: &str) -> LuaResult<T> {
    opts.opt::<T>(key)?
        .ok_or_else(|| mlua::Error::runtime(format!("{context}: '{key}' {REQUIRED_ERR}")))
}

/// Throws on a key of {table} outside {allowed}, so a typo is an error
/// instead of an option that silently does nothing.
pub(crate) fn reject_unknown_fields(
    table: &Table,
    allowed: &[&str],
    context: &str,
) -> LuaResult<()> {
    for pair in table.pairs::<Value, Value>() {
        let (key, _) = pair?;
        let Value::String(key) = key else {
            return Err(mlua::Error::runtime(format!(
                "{context}: field names must be strings"
            )));
        };
        let key = key.to_str()?;
        if !allowed.contains(&key.as_ref()) {
            return Err(mlua::Error::runtime(format!(
                "{context}: {UNKNOWN_FIELD_ERR} {key:?}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn lua_tool_result(values: mlua::MultiValue) -> Result<String, String> {
    let mut iter = values.into_iter();
    match iter.next() {
        Some(Value::String(s)) => Ok(s.to_string_lossy()),
        Some(Value::Nil) | None => match iter.next() {
            Some(Value::String(err)) => Err(err.to_string_lossy()),
            _ => Err(NIL_TOOL_RESULT_ERR.into()),
        },
        Some(other) => Err(format!(
            "tool returned {} (expected string)",
            other.type_name()
        )),
    }
}

/// Which JSON nulls become nil instead of [`Value::NULL`] (`maki.NIL`) inside
/// a container, mirroring the `luanil` option of `vim.json.decode`.
pub(crate) struct Luanil {
    pub object: bool,
    pub array: bool,
}

impl Luanil {
    pub(crate) const NONE: Self = Self {
        object: false,
        array: false,
    };
    pub(crate) const ALL: Self = Self {
        object: true,
        array: true,
    };
}

/// Convert a [`serde_json::Value`] into a Lua value for the plugin to
/// consume: every null becomes nil, so a key holding null is simply absent.
///
/// Use this for host-built tables (handler arguments, event payloads, ctx
/// fields, provider tables), where `if opts.limit then` must keep working.
/// Use [`json_to_lua_exact`] for JSON a plugin may hand back to the host.
///
/// Converts by hand rather than with mlua's `to_value`: monty turns on
/// serde_json's `arbitrary_precision` feature for the whole workspace, and with
/// it a number serializes as a little tagged struct instead of a plain scalar,
/// so plugins would get a Lua table where they asked for a number.
pub(crate) fn json_to_lua(lua: &Lua, value: &JsonValue) -> LuaResult<Value> {
    if value.is_null() {
        return Ok(Value::Nil);
    }
    json_to_lua_with(lua, value, &Luanil::ALL)
}

/// [`json_to_lua`] for a payload a plugin reads once, like tool input or hook
/// values, with at most [`MAX_CONVERT_BYTES`] of string content. Past the
/// budget strings are cut at a char boundary and containers stop adding
/// elements; every container that lost content gains `truncated = true`
/// (the same flag `maki.fn`/`maki.fs` use for an incomplete listing), so a
/// handler can tell a short payload from a cut one instead of guessing.
/// The flag is only ever added over budget — an exact conversion that fits
/// keeps its shape, so round-trips stay exact. On the way back through
/// [`lua_to_json_within`] a synthetic flag is dropped again, so a
/// pass-through layer returns the original JSON, not `{"truncated": true}`.
pub(crate) fn json_to_lua_bounded(lua: &Lua, value: &JsonValue) -> LuaResult<Value> {
    json_to_lua_budgeted(lua, value, &Luanil::ALL, MAX_CONVERT_BYTES)
}

/// [`json_to_lua`], except every null becomes `maki.NIL`, so a Lua → JSON
/// round trip gives back the same JSON.
pub(crate) fn json_to_lua_exact(lua: &Lua, value: &JsonValue) -> LuaResult<Value> {
    json_to_lua_with(lua, value, &Luanil::NONE)
}

/// A top-level null stays `maki.NIL`, as in `vim.json.decode`, since there is
/// no container for `luanil` to apply to.
pub(crate) fn json_to_lua_with(lua: &Lua, value: &JsonValue, luanil: &Luanil) -> LuaResult<Value> {
    json_to_lua_inner(lua, value, luanil, &mut None, &mut false)
}

fn json_to_lua_budgeted(
    lua: &Lua,
    value: &JsonValue,
    luanil: &Luanil,
    budget: usize,
) -> LuaResult<Value> {
    let mut budget = Some(budget);
    let mut cut = false;
    json_to_lua_inner(lua, value, luanil, &mut budget, &mut cut)
}

/// `budget` is the string bytes left for this conversion, shared by every
/// nested container; `None` converts the whole value. `cut` is set when any
/// string was shortened or any element dropped to the budget — `charge` is
/// the only spend and a nested container can spend it all, so the parent's
/// flag comes from the child's `cut`, not from re-measuring `left`.
fn json_to_lua_inner(
    lua: &Lua,
    value: &JsonValue,
    luanil: &Luanil,
    budget: &mut Option<usize>,
    cut: &mut bool,
) -> LuaResult<Value> {
    Ok(match value {
        JsonValue::Null => Value::NULL,
        JsonValue::Bool(b) => Value::Boolean(*b),
        JsonValue::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => lua.pack(i)?,
            (_, Some(f)) => Value::Number(f),
            _ => Value::Nil,
        },
        JsonValue::String(s) => {
            let kept = charge(budget, s, cut);
            Value::String(lua.create_string(kept)?)
        }
        JsonValue::Array(items) => {
            // Bounded: reserve a small fixed cap, not the whole source —
            // elements past the budget are dropped and must not pre-allocate.
            let cap = if budget.is_some() {
                items.len().min(BOUNDED_CAP)
            } else {
                items.len()
            };
            let table = lua.create_table_with_capacity(cap, 0)?;
            let mut local_cut = false;
            for (idx, item) in items.iter().enumerate() {
                if spent(budget) {
                    local_cut = true;
                    *cut = true;
                    break;
                }
                let mut child_cut = false;
                let value = element(lua, item, luanil.array, luanil, budget, &mut child_cut)?;
                if child_cut {
                    local_cut = true;
                    *cut = true;
                }
                table.set(idx + 1, value)?;
            }
            table.set_metatable(Some(lua.array_metatable()))?;
            if local_cut {
                table.set("truncated", true)?;
            }
            Value::Table(table)
        }
        JsonValue::Object(map) => {
            let cap = if budget.is_some() {
                map.len().min(BOUNDED_CAP)
            } else {
                map.len()
            };
            let table = lua.create_table_with_capacity(0, cap)?;
            let mut local_cut = false;
            // A real `truncated` payload key keeps its value or stays
            // absent when the budget dies before it; the synthetic flag
            // only fills a table whose source never carried the key.
            let real_truncated = map.contains_key("truncated");
            for (key, val) in map {
                if spent(budget) {
                    local_cut = true;
                    *cut = true;
                    break;
                }
                charge_key(budget, key);
                if spent(budget) {
                    // The key alone met or passed the remaining budget:
                    // charge_key saturates to 0, so without this check the
                    // oversized key would be emitted whole — one key bigger
                    // than the whole conversion budget, bypassing the cap.
                    local_cut = true;
                    *cut = true;
                    break;
                }
                let mut child_cut = false;
                let value = element(lua, val, luanil.object, luanil, budget, &mut child_cut)?;
                if child_cut {
                    local_cut = true;
                    *cut = true;
                }
                table.set(key.as_str(), value)?;
            }
            if local_cut && !real_truncated {
                table.set("truncated", true)?;
            }
            Value::Table(table)
        }
    })
}

fn element(
    lua: &Lua,
    value: &JsonValue,
    null_is_nil: bool,
    luanil: &Luanil,
    budget: &mut Option<usize>,
    cut: &mut bool,
) -> LuaResult<Value> {
    if null_is_nil && value.is_null() {
        return Ok(Value::Nil);
    }
    json_to_lua_inner(lua, value, luanil, budget, cut)
}

fn spent(budget: &Option<usize>) -> bool {
    budget.is_some_and(|left| left == 0)
}

/// Takes {s}'s bytes from the budget and gives back what fit, cut at a char
/// boundary so Lua always gets valid UTF-8. Sets `cut` when the string lost
/// bytes to the budget.
fn charge<'a>(budget: &mut Option<usize>, s: &'a str, cut: &mut bool) -> &'a str {
    let Some(left) = budget else {
        return s;
    };
    let mut n = s.len().min(*left);
    while n > 0 && !s.is_char_boundary(n) {
        n -= 1;
    }
    if n < s.len() {
        *cut = true;
    }
    *left -= n;
    &s[..n]
}

/// Keys stay whole, since a renamed key loses the field, but they still count.
fn charge_key(budget: &mut Option<usize>, key: &str) {
    if let Some(left) = budget {
        *left = left.saturating_sub(key.len());
    }
}

/// Convert a Lua value into a [`serde_json::Value`] by hand.
///
/// Symmetric counterpart to [`json_to_lua`]. We avoid mlua's `from_value`
/// for the same `arbitrary_precision` reason documented above. Both nil and
/// `maki.NIL` become null, and a `maki.image.Image` its storage shape. This is
/// the only Lua → JSON conversion, so `maki.json.encode` and every host reader
/// agree. Anything else JSON cannot hold (functions, threads, other userdata,
/// buffers, tables that contain themselves) is an error, never a silent null.
pub(crate) fn lua_to_json(lua: &Lua, val: &Value) -> LuaResult<JsonValue> {
    within_template(lua, val, None, &mut Vec::new()).map_err(ConvertError::into_lua)
}

/// [`lua_to_json`], guided by the JSON that [`json_to_lua`] built `val` from:
/// whatever the Lua side produced wins, and a null the Lua side left absent is
/// restored from `template`.
///
/// A JSON null arrives as a Lua nil, and assigning nil to a table key is a
/// no-op, so a layer never sees a null and cannot hand one back. They have to
/// be carried across instead. Guiding stops wherever the two sides stop being
/// the same container kind, so a layer that swapped a subtree for a scalar owns
/// it outright. The price: a layer cannot delete a key whose value is null, it
/// comes back, while deleting a key holding a real value works.
pub(crate) fn lua_to_json_within(
    lua: &Lua,
    val: &Value,
    template: &JsonValue,
) -> LuaResult<JsonValue> {
    within_template(lua, val, Some(template), &mut Vec::new()).map_err(ConvertError::into_lua)
}

/// A conversion error and the keys leading to the value that failed,
/// innermost first, so the author can find the bad value in a big table.
/// Keys are only added while the error unwinds, so a conversion that
/// succeeds never pays for the path.
struct ConvertError {
    error: mlua::Error,
    path: Vec<String>,
}

impl From<mlua::Error> for ConvertError {
    fn from(error: mlua::Error) -> Self {
        Self {
            error,
            path: Vec::new(),
        }
    }
}

impl ConvertError {
    fn at(mut self, key: &Value) -> Self {
        self.path.push(key_path_segment(key));
        self
    }

    fn into_lua(self) -> mlua::Error {
        if self.path.is_empty() {
            return self.error;
        }
        let message = match self.error {
            mlua::Error::RuntimeError(message) => message,
            other => other.to_string(),
        };
        let path: String = self.path.iter().rev().map(String::as_str).collect();
        mlua::Error::runtime(format!("{message} at {path}"))
    }
}

/// How Lua code would index `key`: `.name` for identifier keys, `[3]` for
/// numbers, and a quoted `["a.b"]` for strings that `.` cannot reach.
fn key_path_segment(key: &Value) -> String {
    match key {
        Value::String(s) => {
            let s = s.to_string_lossy();
            let identifier = s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if identifier {
                format!(".{s}")
            } else {
                format!("[{s:?}]")
            }
        }
        Value::Integer(i) => format!("[{i}]"),
        Value::Number(n) => format!("[{n}]"),
        Value::Boolean(b) => format!("[{b}]"),
        other => format!("[{}]", other.type_name()),
    }
}

/// `ancestors` holds the tables being converted around `val`, so a table
/// that contains itself fails instead of recursing forever.
fn within_template(
    lua: &Lua,
    val: &Value,
    template: Option<&JsonValue>,
    ancestors: &mut Vec<*const c_void>,
) -> Result<JsonValue, ConvertError> {
    Ok(match val {
        Value::Nil => JsonValue::Null,
        _ if val.is_null() => JsonValue::Null,
        Value::Boolean(b) => JsonValue::Bool(*b),
        Value::Integer(n) => JsonValue::Number((*n).into()),
        Value::Number(n) if n.fract() == 0.0 && n.abs() <= MAX_EXACT_INTEGER => {
            JsonValue::Number((*n as i64).into())
        }
        Value::Number(n) => Number::from_f64(*n)
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        Value::String(s) => JsonValue::String(s.to_str()?.to_owned()),
        Value::Table(tbl) => {
            let ptr = tbl.to_pointer();
            if ancestors.contains(&ptr) {
                return Err(mlua::Error::runtime(RECURSIVE_TABLE_ERR).into());
            }
            if ancestors.len() >= MAX_JSON_DEPTH {
                return Err(
                    mlua::Error::runtime(format!("{TOO_DEEP_ERR} {MAX_JSON_DEPTH}")).into(),
                );
            }
            ancestors.push(ptr);
            let json = table_to_json(lua, tbl, template, ancestors);
            ancestors.pop();
            json?
        }
        Value::UserData(ud) if ud.is::<LuaImage>() => {
            serde_json::to_value(ud.borrow::<LuaImage>()?.to_source())
                .map_err(mlua::Error::external)?
        }
        other => {
            return Err(mlua::Error::runtime(format!(
                "{UNSUPPORTED_JSON_VALUE_ERR} {}",
                other.type_name()
            ))
            .into());
        }
    })
}

fn table_to_json(
    lua: &Lua,
    tbl: &Table,
    template: Option<&JsonValue>,
    ancestors: &mut Vec<*const c_void>,
) -> Result<JsonValue, ConvertError> {
    // An untagged table serializes as a JSON array only when every key
    // is a positive integer, so no string key silently disappears. Gaps
    // become nulls by lua-cjson's rule, decided by the keys alone since
    // `lua_rawlen` borders are implementation-defined for sparse tables.
    // The array metatable outranks that, since `json_to_lua` writes it
    // on every JSON array and a null element leaves an absent key:
    // density cannot be re-derived, and the gaps are holes to fill with
    // null. Keys an array cannot express still fall back to the object
    // encoding, which keeps all of them. A fresh `{}` cannot say which
    // it is, so the template decides: a layer emptying a list with
    // `value.paths = {}` must not hand back an object.
    // `truncated` is host metadata from a bounded conversion, not payload:
    // drop it here unless the template really carried the key, so a
    // pass-through layer hands the original JSON back unchanged (and a
    // flagged array still encodes as an array, not an object). Without a
    // template there is nothing to round-trip against, so keep the key.
    let synthetic_truncated = template.is_some_and(|t| match t {
        JsonValue::Object(map) => !map.contains_key("truncated"),
        JsonValue::Array(_) => true,
        _ => false,
    });
    let mut has_non_int = false;
    let mut int_count = 0;
    let mut max_int = 0;
    let mut entries = Vec::new();
    for pair in tbl.pairs::<Value, Value>() {
        let (k, v) = pair?;
        if synthetic_truncated
            && let Value::String(s) = &k
            && s.to_str().is_ok_and(|s| s == "truncated")
        {
            continue;
        }
        match k {
            Value::Integer(i) if i > 0 => {
                int_count += 1;
                max_int = max_int.max(i as usize);
            }
            _ => has_non_int = true,
        }
        entries.push((k, v));
    }

    let tagged = tbl.metatable().as_ref() == Some(&lua.array_metatable());
    // Slots the entries do not pay for. The array encoding has to
    // materialize every one of them, and the largest key alone decides
    // how many, so this is the only thing standing between
    // `decoded[os.time()] = 1` and an allocation the size of a clock.
    let is_array = !has_non_int
        && if tagged {
            max_int - int_count <= MAX_ARRAY_HOLES
        } else if int_count == 0 {
            template.is_some_and(JsonValue::is_array)
        } else {
            max_int <= SPARSE_ARRAY_SAFE_LEN || max_int <= SPARSE_ARRAY_RATIO * int_count
        };
    if is_array {
        let template = template.and_then(JsonValue::as_array);
        // A trailing null never moved `max_int`, so only the template
        // knows the array ran on past the last key the Lua side kept.
        // A trailing non-null there was a real value the layer dropped.
        let mut len = max_int;
        while template.is_some_and(|t| t.get(len).is_some_and(JsonValue::is_null)) {
            len += 1;
        }
        let mut arr = vec![JsonValue::Null; len];
        for (k, v) in entries {
            let Value::Integer(i) = k else { unreachable!() };
            let idx = i as usize - 1;
            arr[idx] = within_template(lua, &v, template.and_then(|t| t.get(idx)), ancestors)
                .map_err(|e| e.at(&k))?;
        }
        return Ok(JsonValue::Array(arr));
    }

    let template = template.and_then(JsonValue::as_object);
    let mut map = serde_json::Map::new();
    for (k, v) in entries {
        let key = match &k {
            Value::String(s) => s.to_str()?.to_owned(),
            Value::Integer(i) => i.to_string(),
            Value::Number(n) => n.to_string(),
            Value::Boolean(b) => b.to_string(),
            other => {
                return Err(mlua::Error::runtime(format!(
                    "{UNSUPPORTED_JSON_KEY_ERR} {}",
                    other.type_name()
                ))
                .into());
            }
        };
        let child = template.and_then(|t| t.get(&key));
        let json = within_template(lua, &v, child, ancestors).map_err(|e| e.at(&k))?;
        map.insert(key, json);
    }
    for (key, _) in template.into_iter().flatten().filter(|(_, v)| v.is_null()) {
        map.entry(key.as_str()).or_insert(JsonValue::Null);
    }
    Ok(JsonValue::Object(map))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use mlua::{Integer, Lua, Table, Value};
    use regex::Regex;
    use serde_json::Value as JsonValue;
    use test_case::test_case;

    use super::{
        MAX_ARRAY_HOLES, MAX_CONVERT_BYTES, MAX_JSON_DEPTH, RECURSIVE_TABLE_ERR, TOO_DEEP_ERR,
        TableExt, UNSUPPORTED_JSON_KEY_ERR, UNSUPPORTED_JSON_VALUE_ERR, json_to_lua,
        json_to_lua_bounded, lua_to_json, lua_to_json_within,
    };

    const FLAG_KEY: &str = "flag";
    const BOUND_KEY: &str = "bound";

    const SRC_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    const TEST_MODULE_ATTR: &str = "#[cfg(test)]";
    /// Table reads that would take `maki.NIL` for a real value: a turbofish
    /// `get::<Option<..>>` or `get::<bool>`, a `get` into a binding typed
    /// `Option<..>` or `bool`, or a `get` of a named key whose type is
    /// inferred from a field, an argument or a match, where an `Option` hides.
    /// A `HashMap::get` answers an `Option` with no `?`, `.ok()` or
    /// `.unwrap_or` after it, so it doesn't match.
    const BYPASS_PATTERN: &str = r#"\.(?:raw_)?get::<(?:Option<|bool>)|let\s+(?:mut\s+)?\w+\s*:\s*(?:Option<[^=;]*>|bool)\s*=\s*[\w.]+\s*\.(?:raw_)?get\([^()]*\)\s*(?:\?|\.ok\(\)|\.unwrap_or)|(?:[(,:]|match)\s*\w+\.(?:raw_)?get\("[^"]*"\)\?"#;
    const BYPASS_MSG: &str = "read optional keys with `TableExt::opt` / `opt_bool` so `maki.NIL` counts as absent, and spell the type of a required one with `get::<T>`";

    /// The name `LAYER_CASES` snippets edit through, standing in for the
    /// `value` argument a real hook layer is handed.
    const LAYER_GLOBAL: &str = "value";

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    /// Blanks comments and top-level `#[cfg(test)] mod` blocks but keeps the
    /// line count, so a match still points at the right line. Tests only read
    /// tables the host built, where `maki.NIL` never shows up.
    fn production_code(source: &str) -> String {
        let mut in_tests = false;
        let mut prev = "";
        source
            .lines()
            .map(|line| {
                in_tests |= prev == TEST_MODULE_ATTR && line.starts_with("mod ");
                let keep = !in_tests && !line.trim_start().starts_with("//");
                in_tests &= line != "}";
                prev = line;
                if keep { line } else { "" }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn optional_reads_go_through_table_ext() {
        let bypass = Regex::new(BYPASS_PATTERN).unwrap();
        let mut files = Vec::new();
        rust_files(Path::new(SRC_DIR), &mut files);
        let offenders: Vec<String> = files
            .iter()
            .flat_map(|path| {
                let code = production_code(&fs::read_to_string(path).unwrap());
                bypass
                    .find_iter(&code)
                    .map(|m| {
                        let line = code[..m.start()].matches('\n').count() + 1;
                        format!("{}:{line}", path.display())
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        assert!(
            offenders.is_empty(),
            "{BYPASS_MSG}:\n{}",
            offenders.join("\n")
        );
    }

    #[test_case(None ; "missing_key_is_none")]
    #[test_case(Some(true) ; "explicit_true")]
    #[test_case(Some(false) ; "explicit_false_is_not_absent")]
    fn opt_bool_distinguishes_absent_from_false(value: Option<bool>) {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        if let Some(value) = value {
            tbl.raw_set(FLAG_KEY, value).unwrap();
        }
        assert_eq!(tbl.opt_bool(FLAG_KEY), value);
    }

    #[test]
    fn opt_reads_the_nil_sentinel_as_absent() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set(FLAG_KEY, Value::NULL).unwrap();
        assert_eq!(tbl.opt_bool(FLAG_KEY), None);
        assert_eq!(tbl.opt::<String>(FLAG_KEY).unwrap(), None);
    }

    #[test]
    fn opt_rejects_a_present_value_of_the_wrong_type() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set(FLAG_KEY, lua.create_table().unwrap()).unwrap();
        assert!(tbl.opt::<String>(FLAG_KEY).is_err());
    }

    #[test_case("{}", None ; "absent_is_none")]
    #[test_case("{ bound = 0 }", None ; "zero_is_none")]
    #[test_case("{ bound = 5 }", Some(5) ; "set_value_kept")]
    fn opt_nonzero_reads_a_bound(table: &str, expected: Option<u64>) {
        let lua = Lua::new();
        let tbl: Table = lua.load(format!("return {table}")).eval().unwrap();
        assert_eq!(tbl.opt_nonzero(BOUND_KEY).unwrap(), expected);
    }

    #[test_case("{ bound = 'big' }" ; "string")]
    #[test_case("{ bound = -1 }" ; "negative")]
    #[test_case("{ bound = math.huge }" ; "infinity")]
    fn opt_nonzero_rejects_a_non_integer_and_names_the_key(table: &str) {
        let lua = Lua::new();
        let tbl: Table = lua.load(format!("return {table}")).eval().unwrap();
        let error = tbl.opt_nonzero::<u64>(BOUND_KEY).unwrap_err().to_string();
        assert!(error.contains(BOUND_KEY), "{error}");
    }

    #[test_case(Value::Nil, JsonValue::Null ; "nil_to_null")]
    #[test_case(Value::NULL, JsonValue::Null ; "sentinel_to_null")]
    #[test_case(Value::Boolean(true), JsonValue::Bool(true) ; "bool_true")]
    #[test_case(Value::Boolean(false), JsonValue::Bool(false) ; "bool_false")]
    #[test_case(Value::Integer(42), serde_json::json!(42) ; "integer")]
    #[test_case(Value::Number(1.5), serde_json::json!(1.5) ; "float")]
    fn lua_to_json_scalars(input: Value, expected: JsonValue) {
        let lua = Lua::new();
        let result = lua_to_json(&lua, &input).unwrap();
        assert_eq!(result, expected);
    }

    #[test_case(0.0, "0" ; "zero")]
    #[test_case(-0.0, "0" ; "negative_zero")]
    #[test_case(2_147_483_647.0, "2147483647" ; "i32_max")]
    #[test_case(2_147_483_648.0, "2147483648" ; "above_i32_max")]
    #[test_case(-2_147_483_648.0, "-2147483648" ; "i32_min")]
    #[test_case(-2_147_483_649.0, "-2147483649" ; "below_i32_min")]
    #[test_case(3_000_000_000.0, "3000000000" ; "positive_large_integer")]
    #[test_case(-3_000_000_000.0, "-3000000000" ; "negative_large_integer")]
    #[test_case(9_007_199_254_740_991.0, "9007199254740991" ; "below_exact_limit")]
    #[test_case(-9_007_199_254_740_991.0, "-9007199254740991" ; "above_negative_exact_limit")]
    #[test_case(9_007_199_254_740_992.0, "9007199254740992" ; "exact_limit")]
    #[test_case(-9_007_199_254_740_992.0, "-9007199254740992" ; "negative_exact_limit")]
    #[test_case(9_007_199_254_740_994.0, "9007199254740994.0" ; "past_exact_limit_stays_float")]
    #[test_case(-9_007_199_254_740_994.0, "-9007199254740994.0" ; "past_negative_exact_limit_stays_float")]
    #[test_case(1.5, "1.5" ; "positive_fraction")]
    #[test_case(-1.5, "-1.5" ; "negative_fraction")]
    fn lua_to_json_numbers_preserve_exact_integers(n: f64, expected: &str) {
        let lua = Lua::new();
        let result = lua_to_json(&lua, &Value::Number(n)).unwrap();
        assert_eq!(serde_json::to_string(&result).unwrap(), expected);
    }

    #[test_case(0 ; "zero")]
    #[test_case(i64::from(i32::MAX) ; "i32_max")]
    #[test_case(i64::from(i32::MIN) ; "i32_min")]
    #[test_case(i64::from(i32::MAX) + 1 ; "above_i32_max")]
    #[test_case(i64::from(i32::MIN) - 1 ; "below_i32_min")]
    fn json_to_lua_integers_use_numbers_when_outside_lua_integer_range(n: i64) {
        let lua = Lua::new();
        let value = json_to_lua(&lua, &serde_json::json!(n)).unwrap();
        assert_eq!(value.is_integer(), Integer::try_from(n).is_ok());
        assert_eq!(lua.unpack::<i64>(value).unwrap(), n);
    }

    #[test_case(f64::NAN ; "nan")]
    #[test_case(f64::INFINITY ; "positive_infinity")]
    #[test_case(f64::NEG_INFINITY ; "negative_infinity")]
    fn lua_to_json_non_finite_floats_become_null(n: f64) {
        let lua = Lua::new();
        let result = lua_to_json(&lua, &Value::Number(n)).unwrap();
        assert_eq!(result, JsonValue::Null);
    }

    #[test_case(Integer::MAX ; "integer_max")]
    #[test_case(Integer::MIN ; "integer_min")]
    #[test_case(0 ; "zero")]
    fn lua_to_json_integer_boundaries(n: Integer) {
        let lua = Lua::new();
        let result = lua_to_json(&lua, &Value::Integer(n)).unwrap();
        assert_eq!(result, serde_json::json!(n));
    }

    #[test]
    fn lua_to_json_string() {
        let lua = Lua::new();
        let s = lua.create_string("hello").unwrap();
        let result = lua_to_json(&lua, &Value::String(s)).unwrap();
        assert_eq!(result, serde_json::json!("hello"));
    }

    #[test]
    fn lua_to_json_array_table() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set(1, 10).unwrap();
        tbl.raw_set(2, 20).unwrap();
        tbl.raw_set(3, 30).unwrap();

        let result = lua_to_json(&lua, &Value::Table(tbl)).unwrap();
        assert_eq!(result, serde_json::json!([10, 20, 30]));
    }

    #[test]
    fn lua_to_json_object_table() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.set("key", "value").unwrap();

        let result = lua_to_json(&lua, &Value::Table(tbl)).unwrap();
        assert_eq!(result, serde_json::json!({"key": "value"}));
    }

    #[test]
    fn lua_to_json_empty_table_is_empty_object() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();

        let result = lua_to_json(&lua, &Value::Table(tbl)).unwrap();
        assert_eq!(result, serde_json::json!({}));
    }

    #[test]
    fn lua_to_json_nested_table() {
        let lua = Lua::new();

        let inner_obj = lua.create_table().unwrap();
        inner_obj.set("z", true).unwrap();

        let inner_arr = lua.create_table().unwrap();
        inner_arr.raw_set(1, 1).unwrap();
        inner_arr.raw_set(2, inner_obj).unwrap();

        let outer = lua.create_table().unwrap();
        outer.set("items", inner_arr).unwrap();

        let result = lua_to_json(&lua, &Value::Table(outer)).unwrap();
        assert_eq!(result, serde_json::json!({"items": [1, {"z": true}]}));
    }

    #[test_case("return { 1, 2, 3 }", "[1,2,3]" ; "dense")]
    #[test_case(r#"return { "a", nil, "c" }"#, r#"["a",null,"c"]"# ; "small_gap")]
    #[test_case("return { [10] = 1 }", "[null,null,null,null,null,null,null,null,null,1]" ; "gaps_up_to_the_safe_length")]
    #[test_case("local t = {} for i = 2, 12, 2 do t[i] = i end return t", "[null,2,null,4,null,6,null,8,null,10,null,12]" ; "half_full_past_the_safe_length")]
    #[test_case("return { [11] = 1 }", r#"{"11":1}"# ; "lone_key_past_the_safe_length")]
    #[test_case(r#"return { [1] = "a", [12] = "b" }"#, r#"{"1":"a","12":"b"}"# ; "excessively_sparse")]
    fn lua_to_json_untagged_integer_keys_follow_cjson(chunk: &str, expected: &str) {
        let lua = Lua::new();
        let value: Value = lua.load(chunk).eval().unwrap();
        let result = lua_to_json(&lua, &value).unwrap();
        assert_eq!(result, serde_json::from_str::<JsonValue>(expected).unwrap());
    }

    #[test]
    fn lua_to_json_array_metatable_with_string_key_becomes_object() {
        let lua = Lua::new();
        let arr = json_to_lua(&lua, &serde_json::json!([10, 20])).unwrap();
        let tbl = arr.as_table().unwrap();
        tbl.set("total", 5).unwrap();

        let result = lua_to_json(&lua, &arr).unwrap();
        assert_eq!(result, serde_json::json!({"1": 10, "2": 20, "total": 5}));
    }

    /// The array encoding materializes every hole, and the largest key alone
    /// says how many, so a table used as a sparse map has to leave the encoding
    /// rather than allocate up to its key. Nothing is lost: the object keeps
    /// every entry.
    #[test_case(MAX_ARRAY_HOLES,     true  ; "holes_the_entries_can_carry")]
    #[test_case(MAX_ARRAY_HOLES + 1, false ; "a_key_too_far_falls_back_to_object")]
    fn lua_to_json_array_encoding_bounds_the_holes_it_invents(holes: usize, array: bool) {
        let lua = Lua::new();
        let value = json_to_lua(&lua, &serde_json::json!([1])).unwrap();
        let key = holes + 2;
        value.as_table().unwrap().set(key, 2).unwrap();

        let result = lua_to_json(&lua, &value).unwrap();
        assert_eq!(result.is_array(), array);
        assert_eq!(
            result.get(key - 1).or_else(|| result.get(key.to_string())),
            Some(&serde_json::json!(2)),
            "either encoding keeps the entry"
        );
    }

    #[test]
    fn lua_to_json_mixed_table_becomes_object() {
        let lua = Lua::new();
        let tbl = lua.create_table().unwrap();
        tbl.raw_set(1, "first").unwrap();
        tbl.set("pattern", "grep").unwrap();

        let result = lua_to_json(&lua, &Value::Table(tbl)).unwrap();
        assert_eq!(result, serde_json::json!({"1": "first", "pattern": "grep"}));
    }

    #[test_case("return { nested = function() end }", UNSUPPORTED_JSON_VALUE_ERR, Some(".nested") ; "function")]
    #[test_case("return { nested = coroutine.create(function() end) }", UNSUPPORTED_JSON_VALUE_ERR, Some(".nested") ; "thread")]
    #[test_case("return { nested = newproxy() }", UNSUPPORTED_JSON_VALUE_ERR, Some(".nested") ; "foreign_userdata")]
    #[test_case("return function() end", UNSUPPORTED_JSON_VALUE_ERR, None ; "top_level_value_has_no_path")]
    #[test_case("return { [{}] = 1 }", UNSUPPORTED_JSON_KEY_ERR, None ; "table_key")]
    #[test_case("return { a = { [{}] = 1 } }", UNSUPPORTED_JSON_KEY_ERR, Some(".a") ; "nested_table_key_names_its_table")]
    #[test_case("local t = {}; t.again = { t }; return t", RECURSIVE_TABLE_ERR, Some(".again[1]") ; "table_that_contains_itself")]
    #[test_case("return { children = { {}, {}, { cb = print } } }", UNSUPPORTED_JSON_VALUE_ERR, Some(".children[3].cb") ; "array_index_then_field")]
    #[test_case(r#"return { ["a.b"] = { [2.5] = print } }"#, UNSUPPORTED_JSON_VALUE_ERR, Some(r#"["a.b"][2.5]"#) ; "keys_dot_cannot_reach")]
    fn lua_to_json_rejects_what_json_cannot_hold(chunk: &str, expected: &str, path: Option<&str>) {
        let lua = Lua::new();
        let value: Value = lua.load(chunk).eval().unwrap();
        let err = lua_to_json(&lua, &value).unwrap_err().to_string();
        assert!(err.contains(expected), "got: {err}");
        assert_eq!(
            err.rsplit_once(" at ").map(|(_, at)| at),
            path,
            "got: {err}"
        );
    }

    #[test]
    fn lua_to_json_accepts_a_table_shared_by_siblings() {
        let lua = Lua::new();
        let value: Value = lua
            .load("local s = { 1 }; return { a = s, b = s }")
            .eval()
            .unwrap();
        let result = lua_to_json(&lua, &value).unwrap();
        assert_eq!(result, serde_json::json!({"a": [1], "b": [1]}));
    }

    #[test_case(MAX_JSON_DEPTH, true ; "at_the_limit")]
    #[test_case(MAX_JSON_DEPTH + 1, false ; "past_the_limit")]
    fn lua_to_json_bounds_nesting(depth: usize, ok: bool) {
        let lua = Lua::new();
        let mut value = Value::Table(lua.create_table().unwrap());
        for _ in 1..depth {
            let outer = lua.create_table().unwrap();
            outer.raw_set(1, value).unwrap();
            value = Value::Table(outer);
        }
        match lua_to_json(&lua, &value) {
            Ok(_) => assert!(ok),
            Err(err) => {
                let err = err.to_string();
                assert!(!ok && err.contains(TOO_DEEP_ERR), "got: {err}");
                assert!(
                    err.ends_with(&format!(" at {}", "[1]".repeat(MAX_JSON_DEPTH))),
                    "got: {err}"
                );
            }
        }
    }

    const ROUNDTRIP_CASES: &[&str] = &[
        "null",
        "true",
        "42",
        "3.14",
        r#""hello""#,
        "[1,2,3]",
        "[]",
        r#"{}"#,
        r#"{"a":1,"b":[true,"x"]}"#,
        "[1,null,3]",
        "[[],{}]",
        r#"{"a":[1,2,null,3]}"#,
    ];

    #[test_case(0 ; "null")]
    #[test_case(1 ; "bool")]
    #[test_case(2 ; "integer")]
    #[test_case(3 ; "float")]
    #[test_case(4 ; "string")]
    #[test_case(5 ; "array")]
    #[test_case(6 ; "empty_array")]
    #[test_case(7 ; "empty_object")]
    #[test_case(8 ; "nested_object")]
    #[test_case(9 ; "array_with_interior_null")]
    #[test_case(10 ; "nested_empty_containers")]
    #[test_case(11 ; "object_holding_array_with_null")]
    fn lua_to_json_roundtrip(idx: usize) {
        let original: JsonValue = serde_json::from_str(ROUNDTRIP_CASES[idx]).unwrap();
        let lua = Lua::new();
        let lua_val = json_to_lua(&lua, &original).unwrap();
        let back = lua_to_json(&lua, &lua_val).unwrap();
        assert_eq!(back, original);
    }

    #[test]
    fn consume_conversion_turns_null_into_nil() {
        let lua = Lua::new();
        let value = json_to_lua(&lua, &serde_json::json!({"a": null, "b": [1, null]})).unwrap();
        let table = value.as_table().unwrap();
        assert!(!table.contains_key("a").unwrap());
        let list: mlua::Table = table.get("b").unwrap();
        assert_eq!(list.raw_len(), 1);
        assert!(json_to_lua(&lua, &JsonValue::Null).unwrap().is_nil());
    }

    /// A budget ending inside a multi-byte char backs off to the last whole
    /// one, so Lua never gets invalid UTF-8.
    #[test]
    fn bounded_conversion_cuts_a_long_string_at_the_budget() {
        let lua = Lua::new();
        let long = format!("{}é{}", "a".repeat(MAX_CONVERT_BYTES - 1), "b".repeat(10));
        let value = json_to_lua_bounded(&lua, &JsonValue::String(long.clone())).unwrap();
        let kept: String = lua.unpack(value).unwrap();
        assert_eq!(kept, "a".repeat(MAX_CONVERT_BYTES - 1));
        assert!(long.starts_with(&kept));
    }

    /// Past the budget the array keeps its prefix and stays a valid array.
    #[test]
    fn bounded_conversion_stops_an_array_at_the_budget() {
        let lua = Lua::new();
        let each = 1024;
        let items = vec!["x".repeat(each); MAX_CONVERT_BYTES / each + 4];
        let value = json_to_lua_bounded(&lua, &serde_json::json!(items)).unwrap();
        let table = value.as_table().unwrap();
        assert_eq!(table.raw_len(), MAX_CONVERT_BYTES / each);
        assert_eq!(table.raw_get::<String>(1).unwrap(), "x".repeat(each));
        // Dropped elements are reported, not silent.
        assert_eq!(table.raw_get::<bool>("truncated").unwrap(), true);
    }

    /// Regression (r171): the bounded path reserved table capacity for the
    /// whole source container before spending any budget, so a payload
    /// whose first element eats the budget (dropping the rest) still
    /// pre-allocated slots for every dropped element — heap the budget
    /// exists to prevent. Capacity must be capped, not follow the source.
    #[test]
    fn bounded_conversion_does_not_preallocate_for_dropped_elements() {
        let lua = Lua::new();
        let mut items = vec![serde_json::json!("x".repeat(MAX_CONVERT_BYTES))];
        items.extend((0..1_000_000).map(|_| serde_json::json!("")));
        let before = lua.used_memory();
        let value = json_to_lua_bounded(&lua, &serde_json::json!(items)).unwrap();
        let table = value.as_table().unwrap();
        assert_eq!(table.raw_len(), 1, "budget spent by the first element");
        assert_eq!(table.raw_get::<bool>("truncated").unwrap(), true);
        let growth = lua.used_memory().saturating_sub(before);
        assert!(
            growth < 4 * 1024 * 1024,
            "bounded conversion pre-allocated {growth} bytes for dropped elements"
        );
    }

    /// A cut over-budget object flags itself; a payload that fits does not,
    /// so exact round-trips keep their shape.
    #[test]
    fn bounded_conversion_marks_a_cut_object_truncated() {
        let lua = Lua::new();
        let big = serde_json::json!({
            "a": "x".repeat(MAX_CONVERT_BYTES),
            "b": "y",
        });
        let value = json_to_lua_bounded(&lua, &big).unwrap();
        let table = value.as_table().unwrap();
        assert_eq!(table.raw_get::<bool>("truncated").unwrap(), true);

        let small = serde_json::json!({ "a": "x", "b": 2 });
        let value = json_to_lua_bounded(&lua, &small).unwrap();
        let table = value.as_table().unwrap();
        assert!(table.raw_get::<mlua::Value>("truncated").unwrap().is_nil());
    }

    /// Every container that lost content flags itself, not just the root: a
    /// handler reading a nested cut string must see the signal locally. And
    /// the synthetic flag never survives a template-guided round trip, so a
    /// pass-through layer returns the original JSON unchanged.
    #[test]
    fn bounded_conversion_flags_nested_containers_and_strips_on_round_trip() {
        let lua = Lua::new();
        let big = serde_json::json!({
            "files": [{ "content": "x".repeat(MAX_CONVERT_BYTES) }],
        });
        let value = json_to_lua_bounded(&lua, &big).unwrap();
        let root = value.as_table().unwrap();
        assert_eq!(root.raw_get::<bool>("truncated").unwrap(), true);
        let files: mlua::Table = root.raw_get("files").unwrap();
        let first: mlua::Table = files.raw_get(1).unwrap();
        assert_eq!(first.raw_get::<bool>("truncated").unwrap(), true);

        let back = lua_to_json_within(&lua, &value, &big).unwrap();
        let obj = back.as_object().unwrap();
        assert!(
            !obj.contains_key("truncated"),
            "synthetic flag leaked: {back}"
        );
        let files = obj["files"].as_array().unwrap();
        assert!(
            !files[0].as_object().unwrap().contains_key("truncated"),
            "nested synthetic flag leaked: {back}"
        );

        // A template that really had the key keeps the layer's value.
        let real = serde_json::json!({ "truncated": false, "a": 1 });
        let value = json_to_lua(&lua, &real).unwrap();
        let back = lua_to_json_within(&lua, &value, &real).unwrap();
        assert_eq!(back, real);
    }

    /// Regression: an over-budget object that really carries a `truncated`
    /// key must keep its payload value — stamping the synthetic flag over it
    /// turned a pass-through's `false` into `true` on the way back.
    #[test]
    fn bounded_conversion_never_clobbers_a_real_truncated_key() {
        let lua = Lua::new();
        // `zzz` sorts after `truncated`, so the real key lands before the
        // budget runs out; the cut still happens in `zzz`.
        let big = serde_json::json!({
            "truncated": false,
            "zzz": "x".repeat(MAX_CONVERT_BYTES + 1),
        });
        let value = json_to_lua_bounded(&lua, &big).unwrap();
        let table = value.as_table().unwrap();
        assert!(!table.raw_get::<bool>("truncated").unwrap());
        let kept: String = table.raw_get("zzz").unwrap();
        assert_eq!(
            kept.len(),
            MAX_CONVERT_BYTES - "truncated".len() - "zzz".len()
        );

        let back = lua_to_json_within(&lua, &value, &big).unwrap();
        let obj = back.as_object().unwrap();
        assert_eq!(obj["truncated"], serde_json::json!(false));
    }

    /// Regression: a real `truncated` key that sorts after a value eating
    /// the whole budget is never emitted, so the loop must not stamp the
    /// synthetic flag in its place — an untouched pass-through would hand
    /// back a fabricated `truncated: true` the template never carried.
    /// serde_json's sorted map puts the big `a` first here.
    #[test]
    fn bounded_conversion_keeps_a_real_truncated_key_the_budget_never_reached() {
        let lua = Lua::new();
        let big = serde_json::json!({
            "a": "x".repeat(MAX_CONVERT_BYTES),
            "truncated": false,
        });
        let value = json_to_lua_bounded(&lua, &big).unwrap();
        let table = value.as_table().unwrap();
        assert!(
            table.raw_get::<mlua::Value>("truncated").unwrap().is_nil(),
            "budget died before the real key; no synthetic flag may stand in"
        );
        // The key past the budget is simply gone (the cut working as
        // designed), and nothing fabricates a `truncated` in its place:
        // back-conversion must not invent `\"truncated\": true` either.
        let back = lua_to_json_within(&lua, &value, &big).unwrap();
        let obj = back.as_object().unwrap();
        assert!(
            !obj.contains_key("truncated"),
            "no fabricated flag may stand in for the dropped key: {back}"
        );
    }

    /// Regression (r172): a key larger than the whole budget bypassed the
    /// cap. `charge_key` saturates the budget to 0 but the loop still
    /// emitted the oversized key whole (keys are never cut, by design) —
    /// a single 10 MiB key became a 10 MiB Lua string in a conversion
    /// whose budget is 256 KiB. The key must be dropped and flagged.
    #[test]
    fn bounded_conversion_drops_a_key_bigger_than_the_budget() {
        let lua = Lua::new();
        let huge_key = "k".repeat(MAX_CONVERT_BYTES * 4);
        let mut map = serde_json::Map::new();
        map.insert(huge_key.clone(), serde_json::json!(1));
        map.insert("small".into(), serde_json::json!(2));
        let value = json_to_lua_bounded(&lua, &JsonValue::Object(map)).unwrap();
        let table = value.as_table().unwrap();
        assert!(
            table.raw_get::<Value>(huge_key.as_str()).unwrap().is_nil(),
            "oversized key must not be emitted whole"
        );
        assert_eq!(table.raw_get::<bool>("truncated").unwrap(), true);
    }

    /// The exact path everywhere else relies on has no budget at all.
    #[test]
    fn exact_conversion_keeps_a_large_string_whole() {
        let lua = Lua::new();
        let long = "y".repeat(MAX_CONVERT_BYTES * 2);
        let value = json_to_lua(&lua, &JsonValue::String(long.clone())).unwrap();
        let kept: String = lua.unpack(value).unwrap();
        assert_eq!(kept, long);
    }

    /// A layer sees no null at all, so a pass-through of any input has to come
    /// back exactly as it went in.
    const TEMPLATE_IDENTITY_CASES: &[&str] = &[
        r#"{"a":null,"b":1}"#,
        "[1,null]",
        "[null]",
        r#"{"a":[1,null]}"#,
        "[1,null,3]",
        "{}",
        "[]",
        r#"{"a":{"b":null,"c":[null,{"d":null},null]},"e":[[null],null],"f":null}"#,
    ];

    #[test_case(0 ; "object_with_null")]
    #[test_case(1 ; "array_with_trailing_null")]
    #[test_case(2 ; "array_of_one_null")]
    #[test_case(3 ; "nested_array_with_trailing_null")]
    #[test_case(4 ; "array_with_interior_null")]
    #[test_case(5 ; "empty_object")]
    #[test_case(6 ; "empty_array")]
    #[test_case(7 ; "deeply_nested_mix")]
    fn lua_to_json_within_template_roundtrips_nulls(idx: usize) {
        let original: JsonValue = serde_json::from_str(TEMPLATE_IDENTITY_CASES[idx]).unwrap();
        let lua = Lua::new();
        let lua_val = json_to_lua(&lua, &original).unwrap();

        let back = lua_to_json_within(&lua, &lua_val, &original).unwrap();
        assert_eq!(back, original);
    }

    /// `(template, what the layer does to it, what the caller must get back)`.
    const LAYER_CASES: &[(&str, &str, &str)] = &[
        ("[1,2,3]", "value[3] = nil", "[1,2]"),
        (
            r#"{"a":null,"b":1}"#,
            r#"value.a = "x""#,
            r#"{"a":"x","b":1}"#,
        ),
        (
            r#"{"a":{"b":null},"c":2}"#,
            "value.a = 1",
            r#"{"a":1,"c":2}"#,
        ),
        (r#"{"a":null,"b":1}"#, "value.b = nil", r#"{"a":null}"#),
        (r#"{"a":[1,2]}"#, "value.a = {}", r#"{"a":[]}"#),
        (r#"{"a":{"b":1}}"#, "value.a = {}", r#"{"a":{}}"#),
    ];

    #[test_case(0 ; "truncating_a_real_value_shortens_the_array")]
    #[test_case(1 ; "a_null_replaced_by_a_value_keeps_the_value")]
    #[test_case(2 ; "an_object_replaced_by_a_scalar_ends_the_template")]
    #[test_case(3 ; "deleting_a_non_null_key_still_deletes_it")]
    #[test_case(4 ; "a_fresh_empty_table_in_place_of_an_array_stays_an_array")]
    #[test_case(5 ; "a_fresh_empty_table_in_place_of_an_object_stays_an_object")]
    fn lua_to_json_within_template_lets_the_layer_win(idx: usize) {
        let (template, edit, expected) = LAYER_CASES[idx];
        let template: JsonValue = serde_json::from_str(template).unwrap();
        let lua = Lua::new();
        let lua_val = json_to_lua(&lua, &template).unwrap();
        lua.globals().set(LAYER_GLOBAL, lua_val.clone()).unwrap();
        lua.load(edit).exec().unwrap();

        let result = lua_to_json_within(&lua, &lua_val, &template).unwrap();
        assert_eq!(result, serde_json::from_str::<JsonValue>(expected).unwrap());
    }
}
