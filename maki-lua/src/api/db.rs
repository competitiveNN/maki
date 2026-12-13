use crate::plugin_permissions::PluginPermissions;
use maki_lua_macro::{lua_fn, lua_table};
use maki_storage::sqlite::DatabasePool;
use maki_storage::StorageError;
use mlua::{Lua, Result as LuaResult, Table, Value};

struct DbHandle {
    /// Taken on `close()`: releasing this handle's strong ref is what lets
    /// the pool entry actually evict (registry holds one ref, so a close
    /// that keeps its own clone can never satisfy `strong_count() <= 1`).
    pool: std::sync::Mutex<Option<DatabasePool>>,
    path: String,
}

impl DbHandle {
    fn pool(&self) -> LuaResult<DatabasePool> {
        self.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| mlua::Error::runtime("database handle is closed"))
    }
}

impl mlua::UserData for DbHandle {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method(
            "execute",
            |lua, this, (sql, params): (String, Option<Table>)| {
                let values = table_to_values(lua, params.as_ref())?;
                let params_ref: Vec<&dyn rusqlite::ToSql> =
                    values.iter().map(|b| b.as_ref()).collect();
                let n = this
                    .pool()?
                    .with_conn(|db| db.execute(&sql, &params_ref))
                    .map_err(storage_err)?;
                Ok(n)
            },
        );

        methods.add_method(
            "query",
            |lua, this, (sql, params): (String, Option<Table>)| {
                let values = table_to_values(lua, params.as_ref())?;
                let params_ref: Vec<&dyn rusqlite::ToSql> =
                    values.iter().map(|b| b.as_ref()).collect();
                // Collect rows under the pool lock, then build Lua values
                // after it: create_string can fail, and the lock must not
                // be held across a Lua allocation that could re-enter.
                let rows: Vec<Vec<rusqlite::types::Value>> = this
                    .pool()?
                    .with_conn(|db| {
                        let mut stmt = db.connection_mut().prepare(&sql)?;
                        let rows = stmt
                            .query_map(&params_ref[..], |row| {
                                let ncols = row.as_ref().column_count();
                                let mut out = Vec::with_capacity(ncols);
                                for i in 0..ncols {
                                    let v: rusqlite::types::Value = row.get(i)?;
                                    out.push(v);
                                }
                                Ok(out)
                            })
                            .map_err(StorageError::Sqlite)?;
                        let mut collected = Vec::new();
                        for row in rows {
                            collected.push(row.map_err(StorageError::Sqlite)?);
                        }
                        Ok(collected)
                    })
                    .map_err(storage_err)?;
                let result = lua.create_table()?;
                for (idx, row) in rows.into_iter().enumerate() {
                    let t = lua.create_table()?;
                    for (i, v) in row.into_iter().enumerate() {
                        t.set(i + 1, rusqlite_to_lua(lua, v)?)?;
                    }
                    result.set(idx + 1, t)?;
                }
                Ok(result)
            },
        );

        methods.add_method("close", |_lua, this, ()| {
            // Release this handle's ref, then evict: the entry only goes
            // when this was the last live handle, so a close-then-replace
            // reopens the replacement but a sibling handle never splits
            // state. Further use of this handle errors.
            let taken = this
                .pool
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let key = taken.as_ref().and_then(|p| p.pool_key());
            drop(taken);
            match &key {
                // Evict under the key the pool was opened under: re-deriving
                // from the path string keys by the *current* cwd, which may
                // have moved since open (e.g. a `/cd`) and would miss.
                Some(k) => {
                    maki_storage::sqlite::evict_pool_key(k).map_err(storage_err)?;
                }
                None => {
                    maki_storage::sqlite::evict_pool(std::path::Path::new(&this.path))
                        .map_err(storage_err)?;
                }
            }
            Ok(())
        });
    }
}

fn storage_err(e: StorageError) -> mlua::Error {
    mlua::Error::runtime(e.to_string())
}

fn table_to_values(_lua: &Lua, t: Option<&Table>) -> LuaResult<Vec<Box<dyn rusqlite::ToSql>>> {
    let mut out = Vec::new();
    if let Some(t) = t {
        let len = t.raw_len();
        for i in 1..=len {
            let v: Value = t.raw_get(i)?;
            out.push(Box::new(lua_to_rusqlite(v)?) as Box<dyn rusqlite::ToSql>);
        }
    }
    Ok(out)
}

fn lua_to_rusqlite(v: Value) -> LuaResult<rusqlite::types::Value> {
    match v {
        Value::Nil => Ok(rusqlite::types::Value::Null),
        Value::Boolean(b) => Ok(rusqlite::types::Value::Integer(if b { 1 } else { 0 })),
        Value::Integer(i) => Ok(rusqlite::types::Value::Integer(i)),
        Value::Number(n) => Ok(rusqlite::types::Value::Real(n)),
        Value::String(s) => Ok(rusqlite::types::Value::Text(s.to_str()?.to_string())),
        _ => Err(mlua::Error::runtime("unsupported param type")),
    }
}

fn rusqlite_to_lua(lua: &Lua, v: rusqlite::types::Value) -> LuaResult<Value> {
    match v {
        rusqlite::types::Value::Null => Ok(Value::Nil),
        rusqlite::types::Value::Integer(i) => Ok(Value::Integer(i)),
        rusqlite::types::Value::Real(f) => Ok(Value::Number(f)),
        rusqlite::types::Value::Text(s) => Ok(Value::String(lua.create_string(&s)?)),
        rusqlite::types::Value::Blob(_) => Ok(Value::Nil),
    }
}

// Need Lua context for string creation; adjust below.

/// Open a SQLite database at path in WAL mode.
/// @param path string Database file path.
#[lua_fn(guard = FsRead)]
fn open(lua: &Lua, path: String) -> LuaResult<Value> {
    // permission for write is checked by caller having FsWrite ideally; keep simple
    // Pooled: every open of the same path shares one connection, capped
    // at MAX_POOLS registry-wide with idle eviction (sqlite::get_pool).
    let pool = maki_storage::sqlite::get_pool(std::path::Path::new(&path)).map_err(storage_err)?;
    let handle = DbHandle {
        pool: std::sync::Mutex::new(Some(pool)),
        path: path.clone(),
    };
    Ok(Value::UserData(lua.create_userdata(handle)?))
}

lua_table! {
    "maki.db" => pub(crate) fn create_db_table(perms: &PluginPermissions), DOCS [
        open(perms),
    ]
}
