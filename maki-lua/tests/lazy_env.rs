//! Lazy-chunk environment binding: a plugin chunk compiled at runtime via
//! loadstring must run in the CALLING plugin's env table, not the real
//! globals. Regression probe for the goal plugin's lazy modules, which died
//! on the host at their load-time `log_info` call ("attempt to call a nil
//! value", picker unavailable) while passing under the LuaJIT test harness
//! (one shared _G there masks the difference).
//!
//! Findings on this host (Luau, sandboxed): bare globals resolve via the
//! closure env (`cl->env`), `_ENV` is nil in plugin chunks, and
//! `getfenv(0)` is the thread globals -- so the legacy
//! `setfenv(chunk, getfenv(0))` and any `_ENV`-vararg capture both land in
//! the wrong table. `getfenv(1)` (the caller) is the plugin env, and
//! `setfenv(chunk, getfenv(1))` makes the lazy chunk read plugin globals
//! and publish where `rawget(getfenv(), name)` resolves them.

use std::sync::Arc;

use maki_agent::tools::ToolRegistry;
use maki_agent::{AgentMode, ToolOutput};
use maki_lua::PluginHost;
use maki_lua::test_support::runtime;

const PLUGIN: &str = "lazy_env_probe";

/// One src, three loaders. Each returns "ok:<greeting>" or "err:<message>".
const SRC: &str = r#"
local probe = {}
function log_info(msg) probe[#probe + 1] = msg end
local top_probe = {}
top_probe.env_type = type(_ENV)
top_probe.env_log_info = type(_ENV and _ENV.log_info)
top_probe.rawget_log_info = type(_ENV and rawget(_ENV, "log_info"))
top_probe.G_log_info = type(_G and _G.log_info)
local _ = top_probe
local function helper_local() return "localok" end

local lazy_src = [[
  log_info("lazy loaded")
  function lazy_greeting() return "hello" end
]]

local function attempt(chunk)
  if not chunk then return "err:compile" end
  local ok, err = pcall(chunk)
  if not ok then return "err:load:" .. tostring(err) end
  local f = rawget(getfenv(1), "lazy_greeting")
  if not f then return "err:missing" end
  return "ok:" .. f() .. ":" .. table.concat(probe, ",")
end

maki.api.register_tool({
  name = "env_plain",
  description = "loadstring with no env handling",
  schema = { type = "object", properties = {}, additionalProperties = false },
  audiences = { "main" },
  handler = function()
    return attempt((loadstring or load)(lazy_src, "lazy"))
  end,
})

maki.api.register_tool({
  name = "env_setfenv",
  description = "legacy compile_module: loadstring + setfenv(getfenv(0))",
  schema = { type = "object", properties = {}, additionalProperties = false },
  audiences = { "main" },
  handler = function()
    local chunk = (loadstring or load)(lazy_src, "lazy")
    if chunk and setfenv and getfenv then setfenv(chunk, getfenv(0)) end
    return attempt(chunk)
  end,
})

maki.api.register_tool({
  name = "env_probe",
  description = "diagnose env capture",
  handler = function()
    local parts = {}
    parts[#parts+1] = "getfenv_type=" .. type(getfenv)
    parts[#parts+1] = "setfenv_type=" .. type(setfenv)
    local lvl0 = (getfenv and getfenv(0)) or nil
    local lvl1 = (getfenv and getfenv(1)) or nil
    local lvldef = (getfenv and getfenv()) or nil
    parts[#parts+1] = "getfenv0_is_G=" .. tostring(lvl0 == _G)
    parts[#parts+1] = "getfenvdef_is_G=" .. tostring(lvldef == _G)
    parts[#parts+1] = "getfenv1_log_info=" .. type(lvl1 and lvl1.log_info)
    parts[#parts+1] = "getfenv0_maki=" .. type(lvl0 and lvl0.maki)
    parts[#parts+1] = "getfenv1_maki=" .. type(lvl1 and lvl1.maki)
    parts[#parts+1] = "getfenvdef_maki=" .. type(lvldef and lvldef.maki)
    local cA = (loadstring or load)(lazy_src, "lazyA")
    if cA and setfenv then setfenv(cA, lvl1) end
    local rA = cA and attempt(cA) or "err:compile"
    parts[#parts+1] = "setfenv_getfenv1=" .. rA
    local cB = (loadstring or load)(lazy_src, "lazyB")
    if cB and setfenv then setfenv(cB, lvldef) end
    local rB = cB and attempt(cB) or "err:compile"
    parts[#parts+1] = "setfenv_getfenvdef=" .. rB
    local cC = (loadstring or load)(lazy_src, "lazyC")
    if cC and setfenv then setfenv(cC, lvl0) end
    local rC = cC and attempt(cC) or "err:compile"
    parts[#parts+1] = "setfenv_getfenv0=" .. rC
    local captured = _ENV
    parts[#parts+1] = "handler_ENV_type=" .. type(captured)
    local cD = (loadstring or load)("local _ENV = select(1, ...)\n" .. lazy_src, "lazyD")
    local rD = cD and attempt(function(...) return cD(captured, ...) end) or "err:compile"
    parts[#parts+1] = "vararg_handler_ENV=" .. rD
    local cE = (loadstring or load)(lazy_src, "lazyE")
    if cE and setfenv and getfenv then setfenv(cE, getfenv(1)) end
    local rE = cE and attempt(cE) or "err:compile"
    parts[#parts+1] = "setfenv_inline=" .. rE
    return table.concat(parts, ";")
  end,
})
"#;

fn run_tool(reg: &ToolRegistry, name: &str) -> String {
    runtime().block_on(async {
        let entry = reg.get(name).unwrap_or_else(|| panic!("{name} not registered"));
        let inv = entry.tool.parse(&serde_json::json!({})).expect("parse failed");
        let ctx = maki_agent::tools::test_support::stub_ctx(&AgentMode::Build);
        let out = inv.execute(&ctx).await.output.unwrap_or_else(|e| panic!("{name} failed: {e}"));
        match out {
            ToolOutput::Plain(s) => s.text,
            other => panic!("unexpected output: {other:?}"),
        }
    })
}

#[test]
fn lazy_chunk_env_binding() {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.load_source(PLUGIN, SRC).unwrap_or_else(|e| panic!("plugin failed:\n{e}"));

    let probe = run_tool(&reg, "env_probe");
    eprintln!("probe: {probe}");
    assert!(probe.contains("getfenv_type=function"), "getfenv must exist on host: {probe}");
    assert!(probe.contains("getfenv1_log_info=function"), "getfenv(1) must be plugin env: {probe}");
    assert!(probe.contains("getfenv0_maki=nil"), "getfenv(0) must be thread globals: {probe}");
    assert!(probe.contains("setfenv_getfenv1=ok:hello:lazy loaded"), "caller-env setfenv must work: {probe}");
    assert!(probe.contains("setfenv_getfenvdef=ok:hello"), "default-level getfenv must work: {probe}");
    assert!(probe.contains("setfenv_getfenv0=err:load:"), "legacy getfenv(0) must fail: {probe}");
    assert!(probe.contains("vararg_handler_ENV=err:load:"), "_ENV vararg must fail (nil capture): {probe}");
    assert!(probe.contains("handler_ENV_type=nil"), "_ENV must be nil in plugin chunks: {probe}");

    // Plain loadstring inherits the thread globals: the lazy chunk cannot
    // see plugin globals. This is the original picker failure.
    let plain = run_tool(&reg, "env_plain");
    assert!(plain.starts_with("err:load:"), "plain loadstring must fail on host: {plain}");

    // Legacy handler pattern (getfenv(0)) fails identically.
    let legacy = run_tool(&reg, "env_setfenv");
    assert!(legacy.starts_with("err:"), "legacy getfenv(0) pattern must fail: {legacy}");
}
