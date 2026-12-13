mod cli;
mod cmd;
mod interrupt;
mod print;
mod project_trust;
mod provider_scripts;
mod resume;
mod sdk_mode;
mod setup;
mod subagent_tasks;
mod update;

use std::time::Duration;

use clap::Parser;

use cli::Cli;

// CountingAllocator wraps mimalloc to feed monty's max_memory counters.
// The `no_thp` mimalloc feature keeps the allocator from advising huge pages
// so RSS tracks touched pages; `mimalloc_allow_thp=0` in the environment also
// prctl-disable's THP process-wide, for kernels set to THP=always.
#[global_allocator]
static GLOBAL: maki_interpreter::CountingAllocator<mimalloc::MiMalloc> =
    maki_interpreter::CountingAllocator(mimalloc::MiMalloc);

/// How long a final telemetry export may take before maki stops waiting.
const TELEMETRY_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// What Rust's own panic path exits with.
const PANIC_EXIT_CODE: i32 = 101;

/// A blocking task still parked on stdin would hold up the runtime's drop,
/// so every way out of `main` exits the process instead: the normal path
/// below, and a panic through this guard.
struct ExitOnPanic;

impl Drop for ExitOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            std::process::exit(PANIC_EXIT_CODE);
        }
    }
}

#[tokio::main(worker_threads = 4)]
async fn main() {
    // Limit glibc malloc arenas to reduce fragmentation/RSS bloat.
    // Default allows 8x cores (160 on 20-core), each with 64MB virtual.
    #[cfg(all(unix, target_env = "gnu"))]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
    // mimalloc keeps freed arenas by default (purge delay ~1s) and may never
    // return them. Lower the default purge delay to 0 (immediate purge) only
    // when the user has not set it: mi_option_set_default is a no-op for
    // options already initialized from the environment.
    // Also reclaim segment heaps more eagerly: the default generic_collect
    // interval (10000 generic allocs) lets whole thread heaps stay abandoned
    // across maki's many short-lived threads (tool spawns, the highlight
    // thread's jobs), so the freed pages stay resident.
    // mi_option_purge_delay == 15 and mi_option_generic_collect == 36 in
    // mimalloc's mi_option_t enum.
    unsafe extern "C" {
        fn mi_option_set_default(option: libc::c_int, value: libc::c_long);
    }
    unsafe {
        mi_option_set_default(15, 0);
        mi_option_set_default(36, 500);
    }
    color_eyre::install().ok();
    let _exit = ExitOnPanic;
    let result = cmd::dispatch(Cli::parse()).await;
    // Detached export tasks die with the process; drain them here, before
    // the `exit` below skips every destructor.
    maki_otel::shutdown(TELEMETRY_SHUTDOWN_TIMEOUT);
    let code = match result {
        Ok(()) => 0,
        Err(e) => {
            print_error(&e);
            1
        }
    };
    std::process::exit(code)
}

fn print_error(e: &color_eyre::Report) {
    const RED: &str = "\x1b[31m";
    const BOLD_RED: &str = "\x1b[1;31m";
    const DIM: &str = "\x1b[2m";
    const RESET: &str = "\x1b[0m";

    eprintln!();
    eprintln!("{BOLD_RED}✖ {e}{RESET}");
    let causes: Vec<_> = e.chain().skip(1).collect();
    let last = causes.len().saturating_sub(1);
    for (i, cause) in causes.iter().enumerate() {
        let branch = if i == last { "└─" } else { "├─" };
        eprintln!("{DIM}{branch}{RESET} {RED}{cause}{RESET}");
    }
    eprintln!();
}

#[cfg(test)]
mod tests {
    /// mimalloc advises MADV_HUGEPAGE on its arena reserve (see the
    /// `CountingAllocator` call site); under THP=madvise the kernel then
    /// answers a single 4KiB fault with a full 2MiB huge page, so RSS stops
    /// tracking what the process actually touched. Fault spread-out blocks
    /// through the global allocator and insist no huge pages appeared.
    /// Only meaningful on a kernel in madvise mode (always would build THPs
    /// whatever mimalloc does; never has none to observe).
    #[test]
    #[cfg(target_os = "linux")]
    fn faults_do_not_become_anonymous_huge_pages() {
        let mode = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled").unwrap_or_default();
        if !mode.contains("[madvise]") {
            return;
        }
        let held: Vec<Box<[u8; 512]>> = (0..4096).map(|i| Box::new([i as u8; 512])).collect();
        let huge: usize = std::fs::read_to_string("/proc/self/smaps")
            .unwrap()
            .lines()
            .filter_map(|l| l.strip_prefix("AnonHugePages:"))
            .map(|v| v.split_whitespace().next().unwrap_or("0").parse().unwrap_or(0))
            .sum();
        drop(held);
        assert_eq!(huge, 0, "global allocator backed a fault with a huge page");
    }
}
