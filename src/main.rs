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
/// mimalloc's `mi_option_purge_delay`: how long a purge is delayed, in ms.
const PURGE_DELAY: libc::c_int = 15;
/// mimalloc's `mi_option_generic_collect`: how often thread heaps are
/// collected, counted in generic allocation calls.
const GENERIC_COLLECT: libc::c_int = 34;
/// mimalloc's `mi_option_page_full_retain`, the option that shares the v2
/// index `generic_collect` once had. Nothing may write it by mistake.
const PAGE_FULL_RETAIN: libc::c_int = 36;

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
    // mimalloc keeps freed arenas by default (purge delay 1000ms) and may never
    // return them. Lower the default purge delay to 0 (immediate purge) only
    // when the user has not set it: mi_option_set_default is a no-op for
    // options already initialized from the environment.
    // Also reclaim segment heaps more eagerly: the default generic_collect
    // interval (10000 generic allocs) lets whole thread heaps stay abandoned
    // across maki's many short-lived threads (tool spawns, the highlight
    // thread's jobs), so the freed pages stay resident.
    //
    // Indices in libmimalloc-sys' `mi_option_t`. That crate builds the v3
    // header by default (the `v2` feature selects the other one), and the enum
    // gained four deprecated slots: under v3 `generic_collect` is 34, while
    // 36 is `page_full_retain`, whose default is 2. Setting 36 instead retains
    // N small pages per size class per heap — the opposite of the reclaim.
    tune_mimalloc();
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

unsafe extern "C" {
    fn mi_option_set_default(option: libc::c_int, value: libc::c_long);
    fn mi_option_get(option: libc::c_int) -> libc::c_long;
}

/// Reclaim memory back to the OS more eagerly. See the comment at the call
/// site in `main` for what each option does and how the indices are read.
fn tune_mimalloc() {
    unsafe {
        mi_option_set_default(PURGE_DELAY, 0);
        mi_option_set_default(GENERIC_COLLECT, 500);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// libmimalloc-sys builds the v3 `mi_option_t` unless the `v2` feature is
    /// on, and the v3 enum gained four deprecated slots at its head:
    /// `generic_collect` moved from 36 to 34, and 36 became `page_full_retain`.
    /// Tuning 36 instead silently retained up to N full small pages per size
    /// class per heap — the opposite of reclaiming a thread heap — while the
    /// eager collect never took effect at all.
    #[test]
    fn tuning_moves_generic_collect_and_leaves_page_full_retain_alone() {
        unsafe {
            // Reading an option initializes it from the environment (or its
            // default) without marking it user-set, so the `set_default` calls
            // inside `tune_mimalloc` still take effect, as they do in `main`.
            assert_eq!(
                mi_option_get(GENERIC_COLLECT),
                10_000,
                "mimalloc's default generic_collect changed; update this canary"
            );
            assert_eq!(
                mi_option_get(PAGE_FULL_RETAIN),
                2,
                "mimalloc's default page_full_retain changed; update this canary"
            );

            tune_mimalloc();

            assert_eq!(
                mi_option_get(GENERIC_COLLECT),
                500,
                "thread heaps must be collected eagerly"
            );
            assert_eq!(
                mi_option_get(PAGE_FULL_RETAIN),
                2,
                "v3 index 36 is page_full_retain; tuning it was the old bug"
            );
        }
    }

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

    /// libmimalloc-sys builds the v3 `mi_option_t` unless the `v2` feature is
    /// on, and the v3 enum gained four deprecated slots: `generic_collect`
    /// moved from 36 to 34, and 36 became `page_full_retain`. Tuning 36
    /// instead silently retained up to N full small pages per size class per
    /// heap — the opposite of reclaiming a thread heap — while the eager
    /// collect never took effect.
    #[test]
    fn tuning_moves_generic_collect_and_leaves_page_full_retain_alone() {
        // Reading an option initializes it from the environment (or its
        // default) without marking it explicit, so `mi_option_set_default`
        // inside `tune_mimalloc` still takes effect, exactly as in `main`.
        unsafe {
            assert_eq!(
                mi_option_get(GENERIC_COLLECT),
                10_000,
                "mimalloc's default generic_collect changed; update this canary"
            );
            tune_mimalloc();
            assert_eq!(
                mi_option_get(GENERIC_COLLECT),
                500,
                "thread heaps must be collected eagerly"
            );
            assert_eq!(
                mi_option_get(PAGE_FULL_RETAIN),
                2,
                "v3 index 36 is page_full_retain; tuning it was the old bug"
            );
        }
    }
}
