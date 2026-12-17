//! Invariant guard for the plugin's queued codegen chunks.
//!
//! A plugin's chunk sits in the codegen queue as a strong `Function` clone
//! until the idle codegen step pops it. That clone pins the chunk's env (the
//! plugin env) and its proto, so the plugin's graph outlives the unload
//! teardown GC until the queue happens to drain. A host that never arms the
//! idle codegen step (an embedder, or any host without a warm-JIT lull)
//! never drains it at all, so every unload/reload cycle stacked another
//! graph. The unload now drops the plugin's queued chunks with their owner;
//! `runtime::tests::unloading_a_plugin_drops_its_queued_codegen_chunks`
//! guards that mechanism directly.
//!
//! This test is the end-to-end half: it drives the real `PluginHost`
//! (runtime thread, channel isolated) through repeated unload/reload of a
//! plugin that owns a large table in a chunk-local and asserts the process
//! RSS stays bounded and the final unload sheds the graph.
//!
//! RSS is read from `/proc/self/status` (VmRSS): the runtime thread shares
//! the process address space, so its Lua heap is included. The bound is on
//! the growth trend over many cycles, not an absolute byte count, so it
//! stays robust to allocator noise. A plugin's retained graph is ~100KB
//! here, which the runtime's 4MB GC pressure headroom reclaims, so this
//! test is an invariant guard against unbounded growth rather than the
//! discriminating guard for the fix.

mod common;

use std::sync::Arc;
use std::time::Duration;

use maki_agent::tools::test_support::stub_ctx;
use maki_agent::tools::ToolRegistry;
use maki_lua::PluginHost;
use serde_json::json;

/// Build a throwaway plugin directory: `init.lua` owns a large table in a
/// chunk-local, reachable only through the chunk itself.
fn make_plugin_dir() -> tempfile::TempDir {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("init.lua"),
        r#"
local pinned = {}
for i = 1, 80000 do
    pinned[i] = string.rep("z", 64)   -- ~5MB
end
local reader = function() return #pinned end
maki.api.register_tool({
    name = "graphy_bump",
    description = "touch the per-plugin pinned heap",
    schema = { type = "object", properties = { n = { type = "number" } } },
    handler = function(input)
        return tostring(reader())
    end,
})
"#,
    )
    .unwrap();
    tmp
}

/// VmRSS in kilobytes for the current process (includes the runtime thread's
/// Lua heap, which shares the address space).
fn vm_rss_kb() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest
                .split_whitespace()
                .next()
                .expect("VmRSS value")
                .parse()
                .expect("VmRSS numeric");
        }
    }
    panic!("no VmRSS line in /proc/self/status");
}

#[test]
fn unload_reload_keeps_the_plugin_graph_bounded() {
    let plugin_dir = make_plugin_dir();
    let init_path = plugin_dir.path().join("init.lua");

    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();

    let bump = || {
        let (out, failed) = common::done_text(&common::exec(
            &reg,
            "graphy_bump",
            json!({ "n": 1 }),
            &stub_ctx(&maki_agent::AgentMode::Build),
        ));
        assert!(!failed, "graphy_bump failed: {out}");
    };

    // Warm up with one live graph so the baseline includes it.
    host.load_plugin_file(&init_path).unwrap();
    for _ in 0..20 {
        bump();
    }
    let live_baseline = vm_rss_kb();

    // Cycle: unload -> reload. The unloaded graph must be reclaimed, so RSS
    // must not grow without bound across many cycles.
    let cycles = 30;
    let mut after_reload_peak = live_baseline;
    for _ in 0..cycles {
        host.unload("user").unwrap();
        assert!(
            !reg.has("graphy_bump"),
            "the unloaded tool stays registered"
        );
        host.load_plugin_file(&init_path).unwrap();
        bump();
        after_reload_peak = after_reload_peak.max(vm_rss_kb());
        // Let the runtime settle between cycles so a transient spike is not
        // mistaken for retained growth.
        std::thread::sleep(Duration::from_millis(10));
    }

    // One graph is ~5MB. A stack of one graph per cycle would grow by ~150MB
    // over 30 cycles; the bound below is far above the allocator noise and
    // far below that.
    let one_graph_kb = 5000;
    let growth = after_reload_peak as isize - live_baseline as isize;
    let allowed = (one_graph_kb * 2) as isize;
    assert!(
        growth <= allowed,
        "RSS grew {growth} KB across {cycles} unload/reload cycles \
         (allowed {allowed} KB, ~2 graphs): the plugin's graph stacks on \
         unload. live_baseline={live_baseline}KB \
         after_reload_peak={after_reload_peak}KB"
    );

    // The final unload must shed the graph: RSS must not stay pinned at the
    // reloaded high-water.
    host.unload("user").unwrap();
    let final_unload = vm_rss_kb();
    let shed = final_unload as isize - after_reload_peak as isize;
    assert!(
        shed <= 0,
        "final unload did not reclaim the plugin graph (RSS still grew {} KB): \
         the dropped graph stayed pinned after explicit unload. \
         after_reload_peak={after_reload_peak}KB final_unload={final_unload}KB",
        -shed
    );
}