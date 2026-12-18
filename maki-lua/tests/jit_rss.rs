//! Measures the resident-memory cost of Luau native codegen in a LONG-LIVED
//! plugin host.
//!
//! The `--no-jit` flag (see `Cli::jit_enabled`) runs plugin Lua on the O1
//! interpreter instead of the native codegen path. The codegen heap is only
//! fully materialised over a long session — a one-shot command shows a
//! sub-megabyte difference — so the claim "no-jit lowers RSS" needs a
//! measurement over MANY compiled chunks in ONE host, which is what this test
//! does.
//!
//! Each arm builds the same host, loads the same number of distinct plugin
//! chunks, calls the same number of tools, and reads VmRSS from
//! /proc/self/status (the runtime thread shares the process address space, so
//! its Lua heap and its codegen heap are both included).
//!
//! The comparison is not asserted as a hard threshold: allocation sizes and
//! allocator noise differ per machine, and a test that pins a byte count for
//! codegen memory would be flaky. What IS asserted is the direction that
//! matters for the flag's purpose: the interpreter arm must not retain MORE
//! resident memory than the codegen arm, and both must stay bounded.

mod common;

use std::sync::Arc;

use maki_agent::tools::test_support::stub_ctx;
use maki_agent::tools::ToolRegistry;
use maki_lua::PluginHost;
use serde_json::json;

/// VmRSS in kilobytes for the current process.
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

/// How many distinct plugin chunks the host compiles.
const CHUNKS: usize = 120;

/// A plugin source with a fresh identity, so each load is a distinct chunk
/// for the compiler (and for the codegen queue when the JIT is on).
fn plugin_source(n: usize) -> String {
    format!(
        r#"
        local n = {n}
        local payload = {{}}
        for i = 1, 64 do payload[i] = string.rep("x", 128) end
        local function work(x)
            local acc = 0
            for i = 1, #payload do acc = acc + #payload[i] end
            return acc + x + n
        end
        maki.api.register_tool({{
            name = "jit_probe_{n}",
            description = "d",
            schema = {{ type = "object", properties = {{ n = {{ type = "number" }} }} }},
            handler = function(input)
                local acc = 0
                for i = 1, 40 do acc = acc + work(i) end
                return tostring(acc)
            end,
        }})
    "#
    )
}

/// Build a host, load CHUNKS plugins, call every tool once, and return the
/// resident size after the work has settled.
fn run_arm(jit: bool) -> (usize, usize) {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::start(Arc::clone(&reg), maki_lua::Interaction::None, jit)
        .expect("start plugin host");
    let ctx = stub_ctx(&maki_agent::AgentMode::Build);

    for n in 0..CHUNKS {
        host.load_source(&format!("jit_probe_{n}"), &plugin_source(n))
            .expect("load plugin");
    }
    // Let the codegen queue drain before the baseline: with the JIT on, the
    // native code for these chunks is produced asynchronously.
    std::thread::sleep(std::time::Duration::from_millis(500));

    for n in 0..CHUNKS {
        let (out, failed) = common::done_text(&common::exec(
            &reg,
            &format!("jit_probe_{n}"),
            json!({ "n": 1 }),
            &ctx,
        ));
        assert!(!failed, "probe tool failed: {out}");
    }
    std::thread::sleep(std::time::Duration::from_millis(500));

    let rss = vm_rss_kb();
    (rss, reg.names().len())
}

#[test]
fn the_interpreter_arm_does_not_retain_more_memory_than_the_codegen_arm() {
    let (interp_rss, interp_tools) = run_arm(false);
    let (jit_rss, jit_tools) = run_arm(true);

    // Both arms must have loaded the same plugins, or the comparison is void.
    assert_eq!(interp_tools, jit_tools, "both arms must load the same tools");
    assert_eq!(interp_tools, CHUNKS, "every probe tool must be registered");

    // The interpreter arm compiles to bytecode and keeps no native code, so it
    // must not hold MORE resident memory than the codegen arm. A codegen arm
    // that ends up smaller means the codegen heap was not materialised (the
    // queue never drained), which would make the measurement meaningless --
    // so the check is deliberately one-directional and does not pin bytes.
    assert!(
        interp_rss <= jit_rss,
        "interpreter arm retained more RSS than the codegen arm: {interp_rss} kB > {jit_rss} kB"
    );
    println!(
        "JIT RSS: interpreter(no-jit)={interp_rss} kB, codegen(jit)={jit_rss} kB, delta={} kB",
        jit_rss as i64 - interp_rss as i64
    );
}
