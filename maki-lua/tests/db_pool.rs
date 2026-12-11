//! `maki.db.open` routes through the shared pool registry: two handles to
//! the same path share one connection (and its uncommitted state) instead
//! of opening a second connection per handle.

use std::sync::Arc;

use maki_agent::tools::ToolRegistry;
use maki_agent::{AgentMode, ToolOutput};
use maki_lua::PluginHost;
use maki_lua::test_support::runtime;

fn run_tool(reg: &ToolRegistry, name: &str) -> String {
    runtime().block_on(async {
        let entry = reg
            .get(name)
            .unwrap_or_else(|| panic!("{name} not registered"));
        let inv = entry
            .tool
            .parse(&serde_json::json!({}))
            .expect("parse failed");
        let ctx = maki_agent::tools::test_support::stub_ctx(&AgentMode::Build);
        let out = inv
            .execute(&ctx)
            .await
            .output
            .unwrap_or_else(|e| panic!("{name} failed: {e}"));
        match out {
            ToolOutput::Plain(s) => s.text,
            other => panic!("unexpected output: {other:?}"),
        }
    })
}

#[test]
fn db_open_shares_one_pooled_connection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("probe.db");
    let path_lua = format!("{:?}", path.to_string_lossy());
    let src = format!(
        r#"
maki.api.register_tool({{
  name = "db_pool_probe",
  description = "open twice, share writes",
  schema = {{ type = "object", properties = {{}}, additionalProperties = false }},
  audiences = {{ "main" }},
  handler = function()
    local db = maki.db.open({path_lua})
    db:execute("CREATE TABLE t (x INTEGER)")
    db:execute("INSERT INTO t VALUES (42)")
    local rows = db:query("SELECT x FROM t")
    local same = maki.db.open({path_lua})
    local rows2 = same:query("SELECT x FROM t")
    db:close()
    same:close()
    return tostring(rows[1][1]) .. "/" .. tostring(rows2 and rows2[1] and rows2[1][1])
  end,
}})
"#
    );
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("db_pool_probe_plugin", &src)
        .unwrap_or_else(|e| panic!("plugin failed:\n{e}"));

    let out = run_tool(&reg, "db_pool_probe");
    assert_eq!(out, "42/42", "both handles read the pooled write: {out}");

    // Pool identity: a fresh get_pool for the same path is the shared one.
    let pool = maki_storage::sqlite::get_pool(&path).unwrap();
    pool.with_read(|db| {
        let v: Option<i64> = db.query_one("SELECT x FROM t", &[], |r| r.get(0))?;
        assert_eq!(v, Some(42));
        Ok(())
    })
    .unwrap();
}

/// `close()` releases the handle's own ref before evicting, so a
/// close-then-replace-file pattern reopens the replacement — and using the
/// closed handle errors instead of writing through a kept connection.
#[test]
fn db_close_then_replace_reopens_the_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("probe.db");
    let path_lua = format!("{:?}", path.to_string_lossy());
    let src = format!(
        r#"
maki.api.register_tool({{
  name = "db_close_probe",
  description = "close, replace the file, reopen",
  schema = {{ type = "object", properties = {{}}, additionalProperties = false }},
  audiences = {{ "main" }},
  handler = function()
    local db = maki.db.open({path_lua})
    db:execute("CREATE TABLE t (x INTEGER)")
    db:execute("INSERT INTO t VALUES (1)")
    db:close()
    maki.fs.rm({path_lua})
    local db2 = maki.db.open({path_lua})
    db2:execute("CREATE TABLE t (x INTEGER)")
    db2:execute("INSERT INTO t VALUES (2)")
    local rows = db2:query("SELECT x FROM t")
    local err = ""
    local ok = pcall(function() db:execute("INSERT INTO t VALUES (3)") end)
    if not ok then err = "closed" end
    db2:close()
    return tostring(rows[1][1]) .. "/" .. err
  end,
}})
"#
    );
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source("db_close_probe_plugin", &src)
        .unwrap_or_else(|e| panic!("plugin failed:\n{e}"));

    let out = run_tool(&reg, "db_close_probe");
    assert_eq!(out, "2/closed", "close-then-replace must reopen: {out}");
}
