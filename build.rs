use std::env;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");

    // aws-lc's assembly (from s2n-bignum) reads tables out of code memory,
    // which breaks with OpenBSD's default execute-only .text.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("openbsd")
        && matches!(
            env::var("CARGO_CFG_TARGET_ARCH").as_deref(),
            Ok("x86_64" | "aarch64")
        )
    {
        println!("cargo::rustc-link-arg-bins=-Wl,--no-execute-only");
    }

    // A large PIE carries a full `.rela.dyn` table of relative relocations
    // that the loader faults in 100% at startup (BIND_NOW). Packing them into
    // `DT_RELR` drops a table that scales with the binary (2.34 MiB here) to
    // ~0.1 MiB, freeing that much RSS and startup fixup work on every run.
    // Needs GNU ld >= 2.39 / lld >= 17 (DT_RELR support) and a glibc >=
    // 2.36 loader at run time. Gated to x86_64; if the linker cannot honor
    // the flag the link fails loudly rather than silently ignoring it.
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_arch == "x86_64" && target_os != "openbsd" {
        println!("cargo::rustc-link-arg-bins=-Wl,-z,pack-relative-relocs");
    }
}
