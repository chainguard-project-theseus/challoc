//! Drivers for the C test programs: the per-feature programs in `tests/c/`
//! the fuzz driver in `fuzz/`, the negative tests, the glibc malloc tests
//! in `tests/glibc/` and mimalloc's stress test in `tests/mimalloc/`. The
//! programs check their own invariants; this file only
//! reports their verdict.
//!
//! One table, one driver. Every test is a row of [`CTest`] (or a few rows
//! under one name): the program, its arguments, `MALLOC_CONF` and other
//! environment for the preloaded run, compiler flags, what to expect
//! ([`Expect::Ok`]: exit 0 and an `ok <prog>` line; [`Expect::Abort`]: a
//! signal and the `challoc: ` line on stderr), strings the stdout must and
//! must not carry, and a [`Gate`] naming the host feature the row needs.
//! [`run_row`] compiles the program once per distinct (dir, program, flags)
//! through `scripts/ctest-cc.sh`, the one compiler line every driver
//! shares (a process-wide cache, so negative.c is compiled once for all
//! its modes), runs it bare (it must refuse to run without the preload), then
//! under `LD_PRELOAD=libchalloc.so`, and checks the expectation.
//! [`ctests!`] makes one `#[test]` per table entry so `cargo test` still
//! names every test.
//!
//! Skips. A row whose gate is closed on this host, and a program that
//! prints a `SKIP <name> <reason>` line (tests/c/common.h `skip_note`),
//! is reported as one `SKIP <test> <reason>` line on stderr and fails the
//! test unless `CHALLOC_TEST_ALLOW_SKIP` is set (docs/testing.md,
//! "Skips"); the Makefile sets it for local runs.
//!
//! These tests need `target/release/libchalloc.so`; `make test` builds it
//! first. They never touch the in-process allocator, but they live under
//! `api::` so `make test` groups them with the other `LD_PRELOAD` tests.

use std::collections::HashMap;
use std::env;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus};
use std::string::String;
use std::sync::{Arc, Mutex, OnceLock};
use std::vec::Vec;

/// Linux signal numbers (same on x86_64 and aarch64) for the negative tests.
const SIGABRT: i32 = 6;
const SIGSEGV: i32 = 11;

fn root() -> &'static str {
    env!("CARGO_MANIFEST_DIR")
}

fn target_dir() -> String {
    env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| std::format!("{}/target", root()))
}

/// The release `.so` the C tests load (`CARGO_TARGET_DIR` or the tree's
/// `target/`); shared with the symbol-table tests of the sibling modules.
pub(crate) fn release_so() -> String {
    let so = std::format!("{}/release/libchalloc.so", target_dir());
    assert!(
        std::path::Path::new(&so).exists(),
        "{so} missing: run `cargo build --release` first (`make test` does)"
    );
    so
}

// ---------------------------------------------------------------------------
// Skips
// ---------------------------------------------------------------------------

/// Whether a skip is a pass with a note (`CHALLOC_TEST_ALLOW_SKIP` set) or
/// a failure (unset: the strict mode of a host that must have every
/// feature, the reference VMs).
fn skips_allowed() -> bool {
    env::var_os("CHALLOC_TEST_ALLOW_SKIP").is_some()
}

/// Print the one structured skip line and, in the strict mode, fail.
fn skip_line(test: &str, reason: &str) {
    crate::testutil::skip(test, reason);
}

/// `skip!(test, "reason {}", arg)`: report the skip as `SKIP <test>
/// <reason>`, fail unless skips are allowed, and return from the test.
macro_rules! skip {
    ($test:expr, $($arg:tt)*) => {{
        skip_line($test, &std::format!($($arg)*));
        return;
    }};
}

/// The `SKIP <name> <reason>` lines a program printed: each becomes a
/// `SKIP <test> <name> <reason>` line here and, in the strict mode, a
/// failure.
fn report_program_skips(test: &str, stdout: &str) {
    let skips: Vec<&str> = stdout.lines().filter(|l| l.starts_with("SKIP ")).collect();
    for s in &skips {
        crate::testutil::print_skip(test, &s[5..]);
    }
    assert!(
        skips.is_empty() || skips_allowed(),
        "{test}: the program skipped a claim on this host:\n{}\n(set CHALLOC_TEST_ALLOW_SKIP=1 to accept)",
        skips.join("\n")
    );
}

// ---------------------------------------------------------------------------
// The table
// ---------------------------------------------------------------------------

/// What the preloaded run must do.
#[derive(Clone, Copy)]
enum Expect<'a> {
    /// Exit 0 and print a line `ok <prog>`.
    Ok,
    /// Die of `signal` after printing a `<prog>: ...` line (the program
    /// started); for `SIGABRT` stderr must carry `challoc: ` lines and every
    /// string in `stderr_contains` must appear in one of them. The program
    /// must not have finished (no `survived`, no `ok <prog>`).
    Abort {
        signal: i32,
        stderr_contains: &'a [&'a str],
    },
}

/// The host feature a row needs; a closed gate is a skip.
#[derive(Clone, Copy)]
enum Gate {
    Always,
    /// The kernel installs guard regions (`MADV_GUARD_INSTALL`, 6.13+), so
    /// guard slabs exist.
    GuardInstall,
}

/// One run of one C program.
#[derive(Clone, Copy)]
struct CTest<'a> {
    /// Directory of the source, relative to the crate root.
    dir: &'a str,
    /// Program name: `<dir>/<prog>.c` (`.cpp` with `cxx`), and the name in
    /// its `ok <prog>` line.
    prog: &'a str,
    /// Compile with the C++ compiler (`-std=c++17`).
    cxx: bool,
    /// Extra compiler flags, before the source (`-D`, `-I`, `-Wno-`).
    cflags: &'a [&'a str],
    /// Extra linker flags, after the source (`-L`, `-l`).
    ldflags: &'a [&'a str],
    /// Program arguments (the same for the bare and the preloaded run).
    args: &'a [&'a str],
    /// `MALLOC_CONF` for the preloaded run.
    conf: Option<&'a str>,
    /// Other environment for the preloaded run.
    env: &'a [(&'a str, &'a str)],
    expect: Expect<'a>,
    /// Strings the preloaded run's stdout must contain.
    stdout_has: &'a [&'a str],
    /// Strings the preloaded run's stdout must not contain.
    stdout_lacks: &'a [&'a str],
    /// Strings the preloaded run's stderr must contain.
    stderr_has: &'a [&'a str],
    /// Strings the preloaded run's stderr must not contain.
    stderr_lacks: &'a [&'a str],
    gate: Gate,
}

/// The defaults a row overrides with `..BASE`.
const BASE: CTest<'static> = CTest {
    dir: "tests/c",
    prog: "",
    cxx: false,
    cflags: &[],
    ldflags: &[],
    args: &[],
    conf: None,
    env: &[],
    expect: Expect::Ok,
    stdout_has: &[],
    stdout_lacks: &[],
    stderr_has: &[],
    stderr_lacks: &[],
    gate: Gate::Always,
};

/// A mode of `tests/c/negative.c` that must die of `signal` with the
/// strings in its `challoc: ` line (the driver checks the program printed
/// `negative: <mode>` first). Further fields follow by name.
macro_rules! negative {
    ($mode:literal, $signal:expr, $stderr:expr $(, $field:ident : $value:expr)* $(,)?) => {
        CTest {
            prog: "negative",
            args: &[$mode],
            expect: Expect::Abort { signal: $signal, stderr_contains: $stderr },
            $($field: $value,)*
            ..BASE
        }
    };
}

/// `mimalloc/test-stress.c` through `tests/mimalloc/stress.c` at THREADS=8
/// SCALE=50 ITER=10; the include shims stand in for
/// mimalloc's headers. `-Wno-unused-parameter`: `run_os_threads()` ignores
/// its subproc argument on POSIX.
const MIMALLOC_STRESS: CTest<'static> = CTest {
    dir: "tests/mimalloc",
    prog: "stress",
    cflags: &["-Wno-unused-parameter", "-Itests/mimalloc/include"],
    args: &["8", "50", "10"],
    ..BASE
};

/// One unmodified glibc malloc test from `tests/glibc/malloc/`.
/// `tests/glibc/test-skeleton.c` supplies `main` and the `ok
/// <name>` line; `tests/glibc/include/` shims glibc's internal headers.
/// glibc builds its tests with `-Wall -Werror` but not `-Wextra`; the
/// sources are unmodified, so drop the one `-Wextra` warning they trip.
macro_rules! glibc {
    ($name:literal) => {
        CTest {
            dir: "tests/glibc/malloc",
            prog: $name,
            cflags: &[
                "-D_GNU_SOURCE",
                "-Wno-unused-parameter",
                "-Itests/glibc/include",
                concat!("-DTEST_NAME=\"", $name, "\""),
            ],
            ..BASE
        }
    };
}

/// One `#[test]` per entry, named as the entry; the entry's rows run in
/// order. Doc comments on an entry are kept on the test.
macro_rules! ctests {
    ($( $(#[$m:meta])* $name:ident => [ $($row:expr),+ $(,)? ] ;)+) => {
        $(
            $(#[$m])*
            #[test]
            fn $name() {
                $( run_row(stringify!($name), &$row); )+
            }
        )+
    };
}

// ---------------------------------------------------------------------------
// Compiling
// ---------------------------------------------------------------------------

/// What makes two compilations the same binary.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    dir: String,
    prog: String,
    cxx: bool,
    cflags: Vec<String>,
    ldflags: Vec<String>,
}

/// The binary for `row`, compiled once per process for each distinct
/// [`Key`] (tests run concurrently: the map lock is held only to find the
/// cell, the cell's `OnceLock` serialises the one compile).
fn compiled(row: &CTest<'_>) -> String {
    static CACHE: OnceLock<Mutex<HashMap<Key, Arc<OnceLock<String>>>>> = OnceLock::new();
    let key = Key {
        dir: row.dir.into(),
        prog: row.prog.into(),
        cxx: row.cxx,
        cflags: row.cflags.iter().map(|s| String::from(*s)).collect(),
        ldflags: row.ldflags.iter().map(|s| String::from(*s)).collect(),
    };
    let cell = {
        let mut map = CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        map.entry(key.clone())
            .or_insert_with(|| Arc::new(OnceLock::new()))
            .clone()
    };
    cell.get_or_init(|| compile_now(&key)).clone()
}

/// Compile `<dir>/<prog>.c` (or `.cpp`) through `scripts/ctest-cc.sh` into
/// `target/ctests/<prog>-<hash>`: the script holds the flag line and reads
/// QUANTUM from the built library. Relative `-I` flags are made absolute
/// (the table writes them from the crate root).
fn compile_now(key: &Key) -> String {
    use std::hash::{Hash, Hasher};
    let root = root();
    let src = std::format!(
        "{root}/{}/{}.{}",
        key.dir,
        key.prog,
        if key.cxx { "cpp" } else { "c" }
    );
    let dir = std::format!("{}/ctests", target_dir());
    std::fs::create_dir_all(&dir).unwrap();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    let out = std::format!("{dir}/{}-{:016x}", key.prog, h.finish());
    let tmp = std::format!("{out}.tmp-{}", std::process::id());
    let cflags: Vec<String> = key
        .cflags
        .iter()
        .map(|f| match f.strip_prefix("-I") {
            Some(p) if !p.starts_with('/') => std::format!("-I{root}/{p}"),
            _ => f.clone(),
        })
        .collect();
    let mut cmd = Command::new("sh");
    cmd.arg(std::format!("{root}/scripts/ctest-cc.sh"))
        .env("CHALLOC_LIB", release_so());
    if key.cxx {
        cmd.arg("--cxx");
    }
    let status = cmd
        .args(&cflags)
        .args([&src, "-o", &tmp])
        .args(&key.ldflags)
        .status()
        .unwrap();
    assert!(status.success(), "compiling {src} failed");
    std::fs::rename(&tmp, &out).unwrap();
    out
}

// ---------------------------------------------------------------------------
// The driver
// ---------------------------------------------------------------------------

/// Run one row: the gate, the compile, the bare run (must exit non-zero
/// without a signal: `require_challoc` refuses to run on glibc), the
/// preloaded run, the expectation, the stdout/stderr strings, and the
/// program's skip lines.
fn run_row(test: &str, row: &CTest<'_>) {
    let prog = row.prog;
    let args = row.args;
    match row.gate {
        Gate::Always => {}
        Gate::GuardInstall => {
            // Guard slabs exist only where the kernel installs guard regions
            // (`Shared::init` zeroes the interval otherwise); the Rust test
            // `heap::tests::class_lines::sized_slot_rejects_guard_slabs` forces them on.
            if !crate::sys::features::Features::probe(true).guard_install {
                skip!(
                    test,
                    "guard_install=no on this kernel; {prog} {} not run",
                    args.join(" ")
                );
            }
        }
    }
    let so = release_so();
    let bin = compiled(row);

    let bare = Command::new(&bin)
        .args(args)
        .env_remove("LD_PRELOAD")
        .output()
        .unwrap();
    assert!(
        !bare.status.success() && bare.status.signal().is_none(),
        "{test}: {prog} {args:?} without libchalloc preloaded: {:?}\nstdout: {}\nstderr: {}",
        bare.status,
        String::from_utf8_lossy(&bare.stdout),
        String::from_utf8_lossy(&bare.stderr)
    );

    let mut cmd = Command::new(&bin);
    // A suite run under `CHALLOC_CONF` would override the test's own
    // `MALLOC_CONF` (the environment key is
    // read after it and wins) and turn every both-ways test one way.
    cmd.args(args)
        .env_remove("CHALLOC_CONF")
        .env("LD_PRELOAD", &so);
    if let Some(conf) = row.conf {
        cmd.env("MALLOC_CONF", conf);
    }
    for (k, v) in row.env {
        cmd.env(k, v);
    }
    let run = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    let what = std::format!("{test}: {prog} {}", args.join(" "));
    let detail = std::format!("({:?})\nstdout: {stdout}\nstderr: {stderr}", run.status);
    match row.expect {
        Expect::Ok => {
            assert!(run.status.success(), "{what} failed {detail}");
            let ok = std::format!("ok {prog}");
            assert!(
                stdout.lines().any(|l| l == ok),
                "{what} did not print `{ok}` {detail}"
            );
        }
        Expect::Abort {
            signal,
            stderr_contains,
        } => run_c_negative(
            &what,
            prog,
            args,
            signal,
            stderr_contains,
            run.status,
            &stdout,
            &stderr,
            &detail,
        ),
    }
    for s in row.stdout_has {
        assert!(stdout.contains(s), "{what}: stdout lacks `{s}` {detail}");
    }
    for s in row.stdout_lacks {
        assert!(!stdout.contains(s), "{what}: stdout has `{s}` {detail}");
    }
    for s in row.stderr_has {
        assert!(stderr.contains(s), "{what}: stderr lacks `{s}` {detail}");
    }
    for s in row.stderr_lacks {
        assert!(!stderr.contains(s), "{what}: stderr has `{s}` {detail}");
    }
    if matches!(row.expect, Expect::Ok) {
        std::eprintln!("{what}: {}", stdout.trim_end());
    }
    report_program_skips(test, &stdout);
}

/// The checks of a row that must abort: the program
/// started, the run died of `signal`, the program never finished (no `survived`, no `ok
/// <prog>`), and for an abort stderr carries `challoc: ` lines with every
/// string in `expect` found in one of them (the allocator's own message,
/// or for the conf tests the issue line and the `abort_conf` line).
#[allow(clippy::too_many_arguments)]
fn run_c_negative(
    what: &str,
    prog: &str,
    args: &[&str],
    signal: i32,
    expect: &[&str],
    status: ExitStatus,
    stdout: &str,
    stderr: &str,
    detail: &str,
) {
    // A mode program reached its bad operation (`negative: <mode>`). A row
    // without arguments aborts before `main` (tests/c/conf.c: the first
    // allocation is libc's, and `abort_conf` fires there), so nothing on
    // stdout is expected of it.
    if let Some(mode) = args.first() {
        let started = std::format!("{prog}: {mode}");
        assert!(
            stdout.lines().any(|l| l == started),
            "{what} never started (no `{started}` line) {detail}"
        );
    }
    assert!(!stdout.contains("survived"), "{what} survived {detail}");
    assert!(
        !stdout.contains(&std::format!("ok {prog}")),
        "{what} finished {detail}"
    );
    assert_eq!(
        status.signal(),
        Some(signal),
        "{what} wrong signal {detail}"
    );
    if signal == SIGABRT {
        let lines: Vec<&str> = stderr
            .lines()
            .filter(|l| l.starts_with("challoc: "))
            .collect();
        assert!(
            !lines.is_empty(),
            "{what} printed no `challoc: ` line {detail}"
        );
        for e in expect {
            assert!(
                lines.iter().any(|l| l.contains(e)),
                "{what}: no `challoc: ` line has `{e}` {detail}"
            );
        }
        std::eprintln!("{what}: {}", lines.join(" | "));
    } else {
        assert!(
            expect.is_empty(),
            "{what}: stderr strings are checked for SIGABRT only"
        );
        std::eprintln!("{what}: signal {signal}");
    }
}

// ---------------------------------------------------------------------------
// Negative tests: one mode of tests/c/negative.c per row.
// ---------------------------------------------------------------------------

ctests! {
    /// The first free flushed to the slab before the second: the slot bit is
    /// clear, so the one-load check on `free` catches it.
    c_negative_double_free_stale => [
        negative!("double_free_stale", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"]),
    ];
    /// Both frees land in the thread cache; the batched release to the slab
    /// sees the duplicate (or the second release finds the bit clear).
    c_negative_double_free_cached => [
        negative!("double_free_cached", SIGABRT, &["double free of 0x"]),
    ];
    /// A sized double free returns from the second call (the sized path loads
    /// no descriptor) and is caught when the cache flushes both copies.
    c_negative_sized_double_free => [
        negative!("sized_double_free", SIGABRT, &["double free of 0x"],
            stdout_has: &["sized double free of 0x"]),
    ];
    c_negative_sized_mismatch => [
        negative!("sized_mismatch", SIGABRT, &["sized free of 0x", "size hint 1000 does not match"]),
    ];
    c_negative_free_sized_mismatch => [
        negative!("free_sized_mismatch", SIGABRT, &["sized free of 0x", "size hint 65 does not match"]),
    ];
    c_negative_interior_free => [
        negative!("interior_free", SIGABRT, &["invalid free of 0x", "not an allocation"]),
    ];
    c_negative_stack_free => [
        negative!("stack_free", SIGABRT, &["invalid free of 0x", "not an allocation"]),
    ];
    /// `malloc_usable_size` reads the located slot's
    /// bit the way `free` does and still aborts on a slot that is not
    /// allocated (the query of a freed, flushed block).
    c_negative_usable_size_freed => [
        negative!("usable_size_freed", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"],
            stdout_lacks: &["returned"]),
    ];
    /// The byte after a huge run is its guard page (`PROT_NONE`, or
    /// `MADV_GUARD_INSTALL` where the kernel has it); either way SIGSEGV.
    c_negative_huge_overflow => [
        negative!("huge_overflow", SIGSEGV, &[]),
    ];
    /// With `double_free_scan` the second free is caught at the call by
    /// the slot's state byte, on plain `free` and on the sized path (which
    /// otherwise defers every check to the flush).
    /// The same cached double free with
    /// `pac_pointers:true`, so the C-level detection at the flush split runs
    /// over signed entries (the straddle compare is signed against signed;
    /// the release authenticates the batch first). On a host without PAC the
    /// key is accepted and inert.
    c_negative_double_free_cached_with_pac_pointers => [
        negative!("double_free_cached", SIGABRT, &["double free of 0x"],
            conf: Some("pac_pointers:true,abort_conf:true")),
    ];
    c_negative_double_free_cached_with_scan => [
        negative!("double_free_cached", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true")),
    ];
    /// how2heap's `fastbin_dup` (`free(a); free(b); free(a)`): with
    /// `double_free_scan` the third free aborts at the call, with `a`'s
    /// first copy still cached under `b`'s.
    c_negative_fastbin_dup_with_scan => [
        negative!("fastbin_dup", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"),
            stdout_lacks: &["returned"]),
    ];
    /// The same `fastbin_dup` in the default configuration: the third free
    /// returns (the cached copy has its bit set), and the flush that
    /// releases the duplicates aborts.
    c_negative_fastbin_dup => [
        negative!("fastbin_dup", SIGABRT, &["double free of 0x"],
            stdout_has: &["returned"]),
    ];
    c_negative_sized_double_free_with_scan => [
        negative!("sized_double_free", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"),
            stdout_lacks: &["returned"]),
    ];
    /// With `exact_sized_free` a sized free runs plain `free`'s allocation
    /// check, so a slot start that no allocation returned aborts at the
    /// call (64 B and 256 B classes, `sdallocx` and `free_sized`).
    c_negative_sized_never_allocated_64 => [
        negative!("sized_never_allocated_64", SIGABRT, &["invalid"],
            conf: Some("exact_sized_free:true,abort_conf:true"),
            stdout_lacks: &["returned"]),
    ];
    c_negative_sized_never_allocated_256 => [
        negative!("sized_never_allocated_256", SIGABRT, &["invalid"],
            conf: Some("exact_sized_free:true,abort_conf:true"),
            stdout_lacks: &["returned"]),
    ];
    c_negative_free_sized_never_allocated_64 => [
        negative!("free_sized_never_allocated_64", SIGABRT, &["invalid"],
            conf: Some("exact_sized_free:true,abort_conf:true"),
            stdout_lacks: &["returned"]),
    ];
    c_negative_free_sized_never_allocated_256 => [
        negative!("free_sized_never_allocated_256", SIGABRT, &["invalid"],
            conf: Some("exact_sized_free:true,abort_conf:true"),
            stdout_lacks: &["returned"]),
    ];
    /// `exact_sized_free` with `double_free_scan`: a sized free takes the
    /// size check, then plain `free`'s bit test (a slot start never handed
    /// out, its bit clear) and the state byte (the slot after `p`, which a
    /// refill claimed: its bit is set, so only the state byte catches it).
    c_negative_sized_with_both_keys => [
        negative!("route_sdallocx_forged", SIGABRT, &["invalid or double free of 0x", " slab ", "slot is not allocated"],
            conf: Some("exact_sized_free:true,double_free_scan:true,abort_conf:true"),
            stdout_lacks: &["returned"]),
        negative!("route_free_sized_forged", SIGABRT, &["invalid or double free of 0x", " slab ", "slot is not allocated"],
            conf: Some("exact_sized_free:true,double_free_scan:true,abort_conf:true"),
            stdout_lacks: &["returned"]),
        negative!("route_sdallocx_forged_cached", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("exact_sized_free:true,double_free_scan:true,abort_conf:true"),
            stdout_lacks: &["returned"]),
        negative!("route_free_sized_forged_cached", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("exact_sized_free:true,double_free_scan:true,abort_conf:true"),
            stdout_lacks: &["returned"]),
    ];
    /// The two copies of a cached double free sort to
    /// the flush's split point, one released and one kept; the flush's
    /// neighbour pass over the kept half catches it.
    c_negative_double_free_straddle => [
        negative!("double_free_straddle", SIGABRT, &["double free of 0x", "both copies cached, one at the flush boundary"],
            stdout_has: &["pair at sorted indices"]),
    ];
    /// A sized free of a slot start inside a guard slab
    /// is rejected on the sized fast path (guard slabs are arithmetic on the
    /// table line) and aborts in the exact slow path with the guard named.
    c_negative_sized_guard => [
        negative!("sized_guard", SIGABRT, &["invalid free of 0x", "guard slab"],
            stdout_has: &["guard region at"],
            gate: Gate::GuardInstall),
    ];
    /// A plain `free` into a guard gap. The exact
    /// bit test finds the slot clear and the slab a guard, and says so.
    c_negative_guard_free => [
        negative!("guard_free", SIGABRT, &["invalid free of 0x", "guard slab"],
            stdout_has: &["guard region at"],
            gate: Gate::GuardInstall),
    ];
    /// Item 43: `realloc` and `sallocx` on a stale pointer (freed and
    /// flushed) take the exact bit test of `check_live` and abort.
    c_negative_realloc_stale => [
        negative!("realloc_stale", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"],
            stdout_lacks: &["returned"]),
    ];
    c_negative_sallocx_stale => [
        negative!("sallocx_stale", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"],
            stdout_lacks: &["returned"]),
    ];
    /// Item 43: `dallocx(p, MALLOCX_TCACHE_NONE)` twice. The uncached release
    /// checks the bit at the call, so the second is caught there, not at a
    /// flush.
    c_negative_dallocx_none_twice => [
        negative!("dallocx_none_twice", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"],
            stdout_lacks: &["returned"]),
    ];
    /// `dallocx(p, MALLOCX_TCACHE(4000))`, an explicit cache id past the
    /// table (`heap::tcaches::MAX_TCACHES`), so one `tcache.create` never
    /// returned: the routing finds no such cache and aborts at the call
    /// with the id in the message.
    c_negative_dallocx_bad_tcache => [
        negative!("dallocx_bad_tcache", SIGABRT, &["MALLOCX_TCACHE(4000): no such explicit cache"],
            stdout_lacks: &["returned"]),
    ];
    /// Item 43: `free_sized` with a huge size hint on a slab pointer. The hint
    /// names no class, so the sized fast path declines and the slow path's
    /// hint check aborts at the call.
    c_negative_free_sized_huge_hint => [
        negative!("free_sized_huge_hint", SIGABRT, &["sized free of 0x", "size hint 1048576 does not match"],
            stdout_lacks: &["returned"]),
    ];
    /// A sized free of a huge run with a size that does not round to the
    /// run's pages: the slow path's hint check aborts at the call.
    c_negative_sized_huge_mismatch => [
        negative!("sized_huge_mismatch", SIGABRT, &["sized free of 0x", "size hint 64 does not match the allocation (huge run"],
            stdout_lacks: &["returned"]),
    ];
    /// The same through C23 `free_sized` with a size larger than the run.
    c_negative_free_sized_huge_mismatch => [
        negative!("free_sized_huge_mismatch", SIGABRT, &["sized free of 0x", "size hint 4194304 does not match the allocation (huge run"],
            stdout_lacks: &["returned"]),
    ];
    /// Item 43: a huge run freed twice, and a free of a page inside a huge
    /// run; both are the huge allocator's own aborts.
    c_negative_huge_double_free => [
        negative!("huge_double_free", SIGABRT, &["free of 0x", "huge allocation"],
            stdout_lacks: &["returned"]),
    ];
    c_negative_huge_interior_free => [
        negative!("huge_interior_free", SIGABRT, &["invalid free of 0x", "not the start of a huge allocation"],
            stdout_lacks: &["returned"]),
    ];
    /// Design 13.7: `challoc_free_usable` is the exact `free` reporting the
    /// class it verified, so a bad pointer dies with `free`'s message at the
    /// call: an interior pointer, a stale (flushed) slot, a huge run that is
    /// no longer live; a cached double free is left to a flush by default
    /// (caught only if the slot is still unclaimed then) and caught at the
    /// call with `double_free_scan` (the slot's state byte).
    c_negative_free_usable_interior => [
        negative!("free_usable_interior", SIGABRT, &["invalid free of 0x", "not an allocation"],
            stdout_lacks: &["returned"]),
    ];
    c_negative_free_usable_stale => [
        negative!("free_usable_stale", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"],
            stdout_lacks: &["returned"]),
    ];
    c_negative_free_usable_cached => [
        negative!("free_usable_cached", SIGABRT, &["double free of 0x"],
            stdout_has: &["returned 64"]),
        negative!("free_usable_cached", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
    ];
    /// The free-route matrix under `double_free_scan` (the per-slot
    /// state, design 6.3 step 3): every route aborts at the bad free
    /// itself, before the program goes on, whichever cache holds the
    /// first copy (this thread's, another thread's) and whichever route
    /// the first free took. The cases are `cross`; `mixed` through
    /// the sized routes; `mixed` through `MALLOCX_TCACHE_NONE`;
    /// `forged` through the sized routes; and `same` through the
    /// sized routes.
    /// `forged_cached` frees a slot a refill claimed
    /// into the cache and never handed out (its bit set): only the state
    /// byte tells it from a live slot.
    /// `double_free_scan`: `malloc_usable_size`, `realloc` and `sallocx` on a
    /// pointer freed into the cache (bit still set) abort on its state byte.
    c_negative_cached_lookups_with_state => [
        negative!("usable_cached", SIGABRT, &["use of 0x", "after free: the slot is in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("realloc_cached_small", SIGABRT, &["use of 0x", "after free: the slot is in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("realloc_cached_large", SIGABRT, &["use of 0x", "after free: the slot is in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("sallocx_cached", SIGABRT, &["use of 0x", "after free: the slot is in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
    ];
    c_negative_route_matrix_with_state => [
        negative!("route_free_same", SIGABRT, &["double free of 0x"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_mixed", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_cross", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_forged", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_same", SIGABRT, &["double free of 0x"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_mixed", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_cross", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_forged", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_size", SIGABRT, &["does not match the allocation"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_sized_same", SIGABRT, &["double free of 0x"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_sized_mixed", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_sized_cross", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_sized_forged", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_sized_size", SIGABRT, &["does not match the allocation"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_dallocx_none_same", SIGABRT, &["double free of 0x"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_dallocx_none_mixed", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_dallocx_none_cross", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_dallocx_none_forged", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_none_same", SIGABRT, &["double free of 0x"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_none_mixed", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_none_cross", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_none_forged", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_none_size", SIGABRT, &["does not match the allocation"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_usable_same", SIGABRT, &["double free of 0x"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_usable_mixed", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_usable_cross", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_usable_forged", SIGABRT, &["invalid or double free of 0x", "slot is not allocated"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_forged_cached", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_forged_cached", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_sized_forged_cached", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_dallocx_none_forged_cached", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_sdallocx_none_forged_cached", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
        negative!("route_free_usable_forged_cached", SIGABRT, &["double free of 0x", "already in a thread cache"],
            conf: Some("double_free_scan:true"), stdout_lacks: &["returned"]),
    ];
    c_negative_free_usable_huge_twice => [
        negative!("free_usable_huge_twice", SIGABRT, &["double free of 0x", "huge allocation already freed"],
            stdout_lacks: &["returned"]),
    ];
}

// ---------------------------------------------------------------------------
// Positive programs
// ---------------------------------------------------------------------------

ctests! {
    /// `tests/c/tls_threads.c` (64 pthreads, distinct
    /// heaps through `thread.allocatedp`, allocations and frees on every
    /// thread) under `pac_pointers:true`: the shipped library's signed cache
    /// entries and signed TLS heap pointers, from C, on a PAC host; the plain
    /// path with the key accepted elsewhere.
    c_tls_threads_with_pac_pointers => [
        CTest { prog: "tls_threads", conf: Some("pac_pointers:true,abort_conf:true"), ..BASE },
    ];
    /// `tests/c/decay.c`, one mode per test with its
    /// `MALLOC_CONF`.
    c_decay_trim => [ CTest { prog: "decay", args: &["trim"], conf: Some("abort_conf:true"), ..BASE } ];
    c_decay_window => [ CTest { prog: "decay", args: &["decay"], conf: Some("abort_conf:true,dirty_decay_ms:200"), ..BASE } ];
    c_decay_curve => [ CTest { prog: "decay", args: &["curve"], conf: Some("abort_conf:true,dirty_decay_ms:2000"), ..BASE } ];
    c_decay_never => [ CTest { prog: "decay", args: &["never"], conf: Some("abort_conf:true,dirty_decay_ms:-1"), ..BASE } ];
    c_decay_background_thread => [
        CTest { prog: "decay", args: &["background"], conf: Some("abort_conf:true,background_thread:true,dirty_decay_ms:200"), ..BASE },
    ];
    /// `tests/c/setxid.c`: the background thread, started in a process
    /// that already has a second thread, leaves glibc's `SIGCANCEL` and
    /// `SIGSETXID` unblocked, and `seteuid`, `setegid`, `setresuid` and
    /// `setresgid` (each broadcast to every thread by glibc) return while
    /// another thread stops and restarts the background thread, whose start
    /// must not block `SIGSETXID` around `pthread_create`.
    c_setxid => [
        CTest { prog: "setxid", conf: Some("abort_conf:true,background_thread:true"), ..BASE },
    ];
    /// `tests/c/bg_restart.c`: a thread with no heap restarts the
    /// background thread; the heap its `pthread_join` creates is parked
    /// for `pthread_create` and is the thread's heap afterwards, holding
    /// the join's free and serving the thread's allocations.
    c_bg_restart => [
        CTest { prog: "bg_restart", conf: Some("abort_conf:true"), stdout_has: &["the join's free left"], ..BASE },
    ];
    /// `tests/c/mlock_purge.c`: purge over `mlock`ed memory, whose
    /// `madvise` fails. A freed locked huge run and locked slabs survive
    /// `malloc_trim(0)`, the purge at free time, the decay walk and the
    /// background thread, stay dirty (`calloc` clears them), are retried
    /// with a back-off, and are purged once unlocked.
    c_mlock_purge => [
        CTest { prog: "mlock_purge", args: &["huge"], conf: Some("abort_conf:true"), ..BASE },
        CTest { prog: "mlock_purge", args: &["slab"], conf: Some("abort_conf:true"), ..BASE },
        CTest { prog: "mlock_purge", args: &["free"], conf: Some("abort_conf:true,huge_dirty_decay_ms:0"), ..BASE },
        CTest { prog: "mlock_purge", args: &["decay"], conf: Some("abort_conf:true,background_thread:false,dirty_decay_ms:100"), ..BASE },
        CTest { prog: "mlock_purge", args: &["background"], conf: Some("abort_conf:true,background_thread:true,dirty_decay_ms:100"), ..BASE },
    ];
    /// `tests/c/no_madvise.c`: a kernel without `madvise` (a seccomp
    /// filter answers `ENOSYS` to every call, from before init). Small,
    /// large and huge blocks, `malloc_trim(0)`, the purge at free time,
    /// `calloc` over dirty memory, `realloc`, threads and fork work, in the
    /// default configuration and under the keys that add `madvise` calls;
    /// a huge run still ends in a guard; the decay walks, from the slow
    /// path and the background thread, back off when refused.
    c_no_madvise => [
        CTest { prog: "no_madvise", args: &["mixed"], conf: Some("abort_conf:true"), stdout_has: &["guard_install=no"], ..BASE },
        CTest { prog: "no_madvise", args: &["mixed"], conf: Some("abort_conf:true,dirty_decay_ms:0,huge_dirty_decay_ms:0"), ..BASE },
        CTest { prog: "no_madvise", args: &["mixed"], conf: Some("abort_conf:true,thp:always"), ..BASE },
        CTest { prog: "no_madvise", args: &["mixed"], conf: Some("abort_conf:true,guards:false,lazy_band:true"), ..BASE },
        CTest { prog: "no_madvise", args: &["guard"], conf: Some("abort_conf:true"), ..BASE },
        CTest { prog: "no_madvise", args: &["decay"], conf: Some("abort_conf:true,background_thread:false,dirty_decay_ms:100"), ..BASE },
        CTest { prog: "no_madvise", args: &["background"], conf: Some("abort_conf:true,background_thread:true,dirty_decay_ms:100"), ..BASE },
    ];
    /// `tests/c/lazy_bg.c`: the lazy background thread under the default
    /// configuration (design 8.1). A small workload stays single-threaded
    /// and can unshare a user namespace; a burst starts the thread and it
    /// purges the idle process; frees followed by no allocator call at
    /// all start it in a process that never had a thread, and not in one
    /// that did (the next allocation does); a fork child and an exec stay
    /// single-threaded; dirty memory over the floor starts it after the
    /// hold; `background_thread:false` and a filter that refuses `clone`
    /// start nothing, a thread limit that frees up is retried; a fork
    /// child of a dirty parent stays single-threaded; the thread does not
    /// keep the CPU pin and policy of the worker that started it.
    c_lazy_bg => [
        CTest { prog: "lazy_bg", args: &["small"], conf: Some("abort_conf:true"), ..BASE },
        CTest { prog: "lazy_bg", args: &["burst"], conf: Some("abort_conf:true,dirty_decay_ms:5000"),
            stdout_has: &["burst: exec small"], ..BASE },
        CTest { prog: "lazy_bg", args: &["idle"], conf: Some("abort_conf:true,dirty_decay_ms:5000"), ..BASE },
        CTest { prog: "lazy_bg", args: &["idlemt"], conf: Some("abort_conf:true,dirty_decay_ms:5000"), ..BASE },
        CTest { prog: "lazy_bg", args: &["hold"], conf: Some("abort_conf:true,dirty_decay_ms:5000"), ..BASE },
        CTest { prog: "lazy_bg", args: &["optout"], conf: Some("abort_conf:true,background_thread:false,dirty_decay_ms:500"), ..BASE },
        CTest { prog: "lazy_bg", args: &["seccomp"], conf: Some("abort_conf:true,dirty_decay_ms:500"), ..BASE },
        CTest { prog: "lazy_bg", args: &["nproc"], conf: Some("abort_conf:true,dirty_decay_ms:500"), ..BASE },
        CTest { prog: "lazy_bg", args: &["join"], conf: Some("abort_conf:true"), ..BASE },
        CTest { prog: "lazy_bg", args: &["forkburst"], conf: Some("abort_conf:true"), ..BASE },
        CTest { prog: "lazy_bg", args: &["forkdirty"], conf: Some("abort_conf:true"), ..BASE },
        CTest { prog: "lazy_bg", args: &["sched"], conf: Some("abort_conf:true"), ..BASE },
    ];
    c_align => [ CTest { prog: "align", ..BASE } ];
    c_realloc_tiers => [ CTest { prog: "realloc_tiers", ..BASE } ];
    c_calloc_zero => [ CTest { prog: "calloc_zero", ..BASE } ];
    /// The CVE shapes of verus/RESULTS.md's "Vulnerability classes ruled
    /// out" table, one row per CVE (`tests/c/cve_shapes.c`; CVE-2023-4911
    /// is [`c_cve_2023_4911`]). CVE-2006-7252: `calloc`, `je_calloc` and
    /// `reallocarray` with a count times a size that wraps to a small
    /// product fail with `ENOMEM`, and a failed `reallocarray` keeps the
    /// block.
    c_cve_2006_7252 => [ CTest { prog: "cve_shapes", args: &["cve-2006-7252"], ..BASE } ];
    /// CVE-2013-4332: `pvalloc`, `valloc`, `memalign`, `aligned_alloc`,
    /// `posix_memalign` and their `je_` twins at `SIZE_MAX - k`, where the
    /// page or alignment rounding wraps, fail with `ENOMEM`.
    c_cve_2013_4332 => [ CTest { prog: "cve_shapes", args: &["cve-2013-4332"], ..BASE } ];
    /// CVE-2018-6485: `memalign`, `aligned_alloc` and `posix_memalign`
    /// with a size for which size + alignment wraps, or an alignment of
    /// 2^47 or more (larger than the huge region, which `Huge::run_pages`
    /// refuses on every host), fail with `ENOMEM`; with large alignments that can be
    /// met the block is aligned and holds the size.
    c_cve_2018_6485 => [ CTest { prog: "cve_shapes", args: &["cve-2018-6485"], ..BASE } ];
    /// CVE-2017-17426: `malloc`, `je_malloc`, `calloc`, `realloc`,
    /// `je_realloc` and `challoc_malloc_usable` at `SIZE_MAX - k` fail with
    /// `ENOMEM` while the thread cache of every class up to 1024 bytes
    /// holds freed slots, on the main thread and a fresh one.
    c_cve_2017_17426 => [ CTest { prog: "cve_shapes", args: &["cve-2017-17426"], ..BASE } ];
    /// CVE-2018-6551: the same requests under `tcache:false`, so each
    /// reaches the class and huge paths.
    c_cve_2018_6551 => [
        CTest { prog: "cve_shapes", args: &["cve-2018-6551"], conf: Some("abort_conf:true,tcache:false"), ..BASE },
    ];
    /// CVE-2005-4895: `mallocx` and `je_mallocx` at `SIZE_MAX - k` with
    /// every `MALLOCX_LG_ALIGN` return NULL with `errno` untouched and
    /// `nallocx` answers 0; `rallocx` to such a size fails and `xallocx`
    /// with such a size, or a wrapping `extra`, returns the block's usable
    /// size, the block intact.
    c_cve_2005_4895 => [ CTest { prog: "cve_shapes", args: &["cve-2005-4895"], ..BASE } ];
    /// CVE-2026-0861 (GLIBC-SA-2026-0001): `memalign`, `aligned_alloc`,
    /// `posix_memalign` and their `je_` twins with an alignment of 2^62 or
    /// 2^63 and a size around `PTRDIFF_MAX` fail with `ENOMEM`, and a
    /// non-power-of-two alignment in [2^62 + 1, 2^63) fails with `EINVAL`.
    c_cve_2026_0861 => [ CTest { prog: "cve_shapes", args: &["cve-2026-0861"], ..BASE } ];
    /// `tests/c/raw_clone.c`: `malloc` and `free` on a raw `clone` child,
    /// which premises C9 to C12, C14, C15 and L2 (verus/kani/premises.md) put
    /// outside every theorem. The row records what happens, once with the
    /// creator's thread pointer and once with a zeroed one, and asserts
    /// only that the program ran both experiments.
    c_raw_clone => [
        CTest { prog: "raw_clone", stdout_has: &["raw_clone: shared: child ", "raw_clone: own: child "], ..BASE },
    ];
    /// Every zeroing entry point (`calloc`, `challoc_calloc_usable`,
    /// `MALLOCX_ZERO` through the cache, direct and `rallocx`) returns zero
    /// after an overflow, underflow or stale-pointer write reached memory not
    /// yet handed out: a fresh neighbour slot, the rest of the committed run,
    /// a `Purged` slab, a purged huge extent (SECURITY.md, "Zeroing
    /// allocations are zero").
    c_zero_trust => [ CTest { prog: "zero_trust", ..BASE } ];
    /// 64 pthreads each see their own heap (`thread.allocatedp` distinct per
    /// thread, per-thread counters moved only by that thread).
    c_tls_threads => [ CTest { prog: "tls_threads", ..BASE } ];
    /// The standard entry points from C (`tests/c/libc_api.c`), then the
    /// same program with the background thread requested by the
    /// configuration and created by a periodic tick that lands in a `free`:
    /// `errno` must survive it (design 8.1).
    c_libc_api => [
        CTest { prog: "libc_api", ..BASE },
        CTest { prog: "libc_api", args: &["background"], conf: Some("abort_conf:true,background_thread:true"), ..BASE },
    ];
    /// challoc's size-returning entry points from C (`tests/c/usable_api.c`,
    /// design 13.7; the header comes from include/): under the
    /// default configuration and the hardening keys that change the push (`zero_on_free` declines the
    /// fast push, `double_free_scan` scans it, `pac_pointers` signs).
    c_usable_api => [
        CTest { prog: "usable_api", cflags: &["-Iinclude"], ..BASE },
        CTest { prog: "usable_api", cflags: &["-Iinclude"],
            conf: Some("abort_conf:true,zero_on_free:true,double_free_scan:true,pac_pointers:true"), ..BASE },
    ];
    /// challoc's fork epochs from C (`tests/c/cow_epoch.c`, design 5,
    /// "Fork epochs", and 13.7): around a real `fork`, no block of before
    /// the epoch is handed out again while it is open, plain and sized
    /// frees alike; the drain answers the utilisation query and the
    /// defrag hint after it; the cap expires the floors; with
    /// `cow_epoch:false` begin is `ENOTSUP`.
    c_cow_epoch => [
        CTest { prog: "cow_epoch", cflags: &["-Iinclude"], ..BASE },
        CTest { prog: "cow_epoch", cflags: &["-Iinclude"], args: &["off"], conf: Some("abort_conf:true,cow_epoch:false"), ..BASE },
    ];
    /// Every nullable C export returns its Rust entry point's result
    /// (`tests/c/export_results.c`): NULL with the entry point's `errno`
    /// for a request nothing can serve, a block for a small one, across
    /// the libc names, their `je_` twins, challoc's size-returning names,
    /// `mallocx` and `rallocx` (verus/README.md, "Export boundary").
    c_export_results => [ CTest { prog: "export_results", ..BASE } ];
    c_random_ops_one_million_across_eight_threads => [ CTest { prog: "random_ops", args: &["1000000", "8"], ..BASE } ];
    /// Same driver, one thread: no cross-thread traffic, so a failure here
    /// is in the per-thread paths alone.
    c_random_ops_single_thread => [ CTest { prog: "random_ops", args: &["200000", "1", "0x1234"], ..BASE } ];
    c_producer_consumer => [ CTest { prog: "producer_consumer", ..BASE } ];
    c_fork_alloc => [ CTest { prog: "fork_alloc", ..BASE } ];
    /// `tests/c/fork_alloc.c mallctl`: forks while
    /// other threads hold the statistics and explicit-cache locks; every child
    /// must call `epoch` and `tcache.create` itself and exit 0 within its alarm.
    c_fork_alloc_under_mallctl => [ CTest { prog: "fork_alloc", args: &["mallctl"], ..BASE } ];
    /// A signal handler that forks, delivered while this thread is inside the
    /// fork handlers with every allocator lock held (the race in glibc's
    /// `tst-mallocfork`, made deterministic).
    c_fork_signal => [ CTest { prog: "fork_signal", ..BASE } ];
    /// `tests/c/fork_window.c`: a child atfork handler registered before
    /// challoc initialises asks for the background thread in the fork
    /// window and gets EAGAIN with nothing changed; afterwards the child
    /// turns the thread on and off and never has two.
    c_fork_window => [ CTest { prog: "fork_window", ..BASE } ];
    /// `tests/c/fork_bg_start.c`: a fork child of a process with a
    /// background thread has none, and turning `background_thread` on
    /// there starts exactly one (the child handler's reset of the state,
    /// `purge::background::fork_child`).
    c_fork_bg_start => [ CTest { prog: "fork_bg_start", ..BASE } ];
    /// `tests/c/fork_window_lazy.c`: a child atfork handler registered
    /// before challoc's frees a 96 MiB burst and keeps allocating past the
    /// lazy start's threshold in the fork window: no `challoc-bg` thread
    /// starts there (`start_requested`, `start`), and the child never has
    /// more than one afterwards.
    c_fork_window_lazy => [ CTest { prog: "fork_window_lazy", ..BASE } ];
    /// `tests/c/fork_spin.c`: a child atfork handler registered before
    /// challoc's reads the feature line and the cgroup record while
    /// another parent thread was building them at the fork: the read
    /// resets the orphaned work and does it, rather than wait forever in
    /// the window with every signal blocked.
    c_fork_spin => [ CTest { prog: "fork_spin", stdout_has: &["ok fork_spin"], ..BASE } ];
    /// `tests/c/fork_arena.c`: a prepare handler registered before
    /// challoc's allocates on a forking thread whose home arena is not
    /// built yet, and asks for `arenas.create`: no arena is built in the
    /// fork window (served from arena 0; `EAGAIN`), with another thread
    /// allocating throughout.
    c_fork_arena => [ CTest { prog: "fork_arena", stdout_has: &["ok fork_arena"], ..BASE } ];
    /// Atfork handlers that allocate in every tier, registered from the
    /// program's `.preinit_array`, before challoc's constructor registers
    /// its own: they run after challoc's prepare took the locks, inside
    /// the fork window (design 9), and `fork` returns. (A handler
    /// registered from a constructor runs before challoc's prepare,
    /// outside the window: `c_atfork_pool`.)
    c_atfork_early => [ CTest { prog: "atfork_early", ..BASE } ];
    /// A fork before the program's first allocation, with `.preinit_array`
    /// atfork handlers that allocate: the forking thread's own init passes
    /// the init/fork gate, from its prepare handler in the parent and from
    /// its child handler in the child (where its kernel thread ID is new;
    /// the gate knows it by `pthread_self`).
    c_fork_first_prepare => [ CTest { prog: "fork_first", args: &["prepare"], stdout_has: &["fork_first: prepare handler"], ..BASE } ];
    c_fork_first_child => [ CTest { prog: "fork_first", args: &["child"], stdout_has: &["fork_first: child handler"], ..BASE } ];
    /// The same fork, with its prepare handler raising a signal whose
    /// handler forks while the outer fork holds the gate with this thread
    /// in the forker slot: the nested fork's prepare returns rather than
    /// wait for the outer fork (#949).
    c_fork_first_signal => [ CTest { prog: "fork_first", args: &["signal"], stdout_has: &["fork_first: signal handler"], ..BASE } ];
    /// `tests/c/fork_race.c`: a second thread forks while the main
    /// thread's fork, which closed the init/fork gate and initialised
    /// challoc from its own prepare handler, is still in its handlers:
    /// the second fork's prepare waits for the gate, and the first fork's
    /// parent handler releases nothing it did not take (its thread keeps
    /// its own signal mask).
    c_fork_race => [ CTest { prog: "fork_race", stdout_has: &["fork_race: apart", "ok fork_race"], ..BASE } ];
    /// `tests/c/atfork_pool.c`: a thread pool registers, from the
    /// program's first constructor, a prepare handler that stops and joins
    /// its allocating workers: challoc's constructor registered its
    /// handlers first, so the pool's prepare runs before challoc's takes
    /// the locks, and every `fork` returns (also linked:
    /// `atfork_pool_with_challoc_linked`).
    c_atfork_pool => [ CTest { prog: "atfork_pool", stdout_has: &["ok atfork_pool"], ..BASE } ];
    c_thread_exit => [ CTest { prog: "thread_exit", ..BASE } ];
    /// `tests/c/stats_leader_exit.c`: the main thread `pthread_exit`s
    /// inside a statistics callback; with 63 other threads parked in
    /// reports, one more call still gets a scratch object, the zombie
    /// leader's (the pool, full, reads the leader's state:
    /// `sys::leader_exited`, #468).
    c_stats_leader_exit => [ CTest { prog: "stats_leader_exit", stdout_has: &["ok stats_leader_exit"], ..BASE } ];
    /// `tests/c/resource.c`: resource limits are resource failures, never
    /// aborts (design 14.1). `data_init`: a 32 MiB `RLIMIT_DATA` from the
    /// start runs a 15 MB working set, a request past the limit is
    /// NULL/`ENOMEM`, and succeeds once the limit is raised. `as_min`: an
    /// `RLIMIT_AS` just above the documented minimum layout starts 16
    /// processes out of 16 (the random reservation order no longer lets
    /// one region take what another needs). `arenas_create`: after
    /// `arenas.create` is refused, new threads still get small, medium
    /// and huge blocks. `narenas`: 600 threads under `narenas:1000`, more
    /// homes than the metadata region holds, are all served.
    /// `data_thread`: a thread whose arena cannot be built under
    /// `RLIMIT_DATA` gets NULL/`ENOMEM`, not an abort, and threads are
    /// served once the limit is raised. `data_threads`: 16 threads
    /// under a 3 to 128 MiB `RLIMIT_DATA` from the start make large
    /// requests on every route and never abort; at least one limit must
    /// start two threads. `data_grow`: under an `RLIMIT_DATA` with room
    /// for a moved run but not its gap, `realloc`, `rallocx` and
    /// `challoc_realloc_usable` growth moves still return the block (the
    /// gap placement falls back to the lowest fit).
    /// `mlock_huge`: huge runs placed
    /// over a freed, still `mlock`ed extent arrive (the guard is a
    /// `PROT_NONE` page where the kernel refuses the marker).
    /// `mlockall`: small, slab-guard and huge allocations under
    /// `mlockall`. `map_count`: with `vm.max_map_count` exhausted under
    /// `mlockall`, a slab guard that can be neither marked nor split
    /// makes `malloc` NULL/`ENOMEM`, not an abort, and allocation resumes
    /// once the mappings go. The last two skip where `mlockall` is
    /// refused. `bg_cancel`: a deferred `pthread_cancel` acted on while
    /// a thread restarts the background thread never leaves the start
    /// refused (`EAGAIN`) for good. `info_cancel`: `malloc_info` with a
    /// deferred cancellation pending, on an unbuffered stream, returns 0
    /// with the whole report; the thread is cancelled only after it.
    c_resource => [
        CTest { prog: "resource", args: &["data_init"], ..BASE },
        CTest { prog: "resource", args: &["as_min"], ..BASE },
        CTest { prog: "resource", args: &["arenas_create"], ..BASE },
        CTest { prog: "resource", args: &["arenas_create"], conf: Some("narenas:1000"), ..BASE },
        CTest { prog: "resource", args: &["narenas"], conf: Some("narenas:1000"), ..BASE },
        CTest { prog: "resource", args: &["data_thread"], ..BASE },
        CTest { prog: "resource", args: &["data_grow"], ..BASE },
        CTest { prog: "resource", args: &["data_threads"], ..BASE },
        CTest { prog: "resource", args: &["mlock_huge"], ..BASE },
        CTest { prog: "resource", args: &["mlockall"], ..BASE },
        CTest { prog: "resource", args: &["map_count"], ..BASE },
        CTest { prog: "resource", args: &["bg_cancel"], ..BASE },
        CTest { prog: "resource", args: &["info_cancel"], ..BASE },
    ];
    /// `tests/c/small_stack.c`: the allocation calls (`main`'s first
    /// included), the jemalloc and C++ ones, a read of the cgroup figures,
    /// `fork` (also from an `SA_ONSTACK` handler), the deferred cgroup
    /// discovery under the tick and `fork`, and the statistics (`mallinfo`,
    /// `malloc_info`, `malloc_stats`, `malloc_stats_print`, `epoch` and the
    /// `stats.arenas` reads, also from eight such threads at once), on a
    /// `PTHREAD_STACK_MIN` thread with 6 KiB of it already used, each in a
    /// fresh process: none overflows the stack (design 13.8). A report's
    /// callback runs on the caller's stack (one that needs 512 KiB) and may
    /// take a signal whose handler reads the statistics.
    c_small_stack => [ CTest {
        prog: "small_stack",
        stdout_has: &["done many_warm", "done fork_warm", "done stats_contend", "done big_callback"],
        ..BASE
    } ];
    /// `tests/c/jemalloc_api.c`: the jemalloc and glibc
    /// extras under the real `.so`, every non-standard symbol reached through
    /// a weak reference.
    c_jemalloc_api => [ CTest { prog: "jemalloc_api", ..BASE } ];
    /// The positive paths (`tests/c/positive.c`):
    /// `free_sized`/`free_aligned_sized` from C over every tier with the
    /// slots coming back, `xallocx` with `extra > 0` (in place, unchanged,
    /// the real size), and `malloc_trim` with nothing purgeable (0, nothing
    /// touched) then with a freed set (1, RSS down) then again (0).
    c_positive_free_sized => [ CTest { prog: "positive", args: &["free_sized"], ..BASE } ];
    c_positive_xallocx_extra => [ CTest { prog: "positive", args: &["xallocx_extra"], ..BASE } ];
    c_positive_malloc_trim_idle => [ CTest { prog: "positive", args: &["malloc_trim_idle"], conf: Some("abort_conf:true"), ..BASE } ];
    /// The C++ operators (`src/api/cxx.rs`): resolution into libchalloc,
    /// round trips, `std::bad_alloc` thrown through challoc's frames and the
    /// `new_handler` loop.
    cxx_new => [ CTest { prog: "cxx_new", cxx: true, ..BASE } ];
    glibc_tst_malloc => [ glibc!("tst-malloc") ];
    glibc_tst_calloc => [ glibc!("tst-calloc") ];
    glibc_tst_mallocfork => [ glibc!("tst-mallocfork") ];
    glibc_tst_posix_memalign => [ glibc!("tst-posix_memalign") ];
    glibc_tst_realloc => [ glibc!("tst-realloc") ];
    mimalloc_test_stress => [ MIMALLOC_STRESS ];
    /// The same stress test with `check_zero` on:
    /// every `Fresh` or `Purged` slot and page behind its `calloc`s is read by
    /// the allocator before it is handed out, so a dirty "zero" allocation
    /// aborts inside the allocator with the slab's prior state and the
    /// purge advice instead of in the C assertion, so a dirty `calloc` is
    /// diagnosable.
    mimalloc_test_stress_check_zero => [
        CTest { conf: Some("abort_conf:true,check_zero:true"), ..MIMALLOC_STRESS },
    ];
    /// `check_zero` under `slot_randomize`: a shuffled batch from a `Fresh` or
    /// `Purged` slab is still all zero (the shuffle changes the order, not the
    /// set), so `check_zero` stays clean with both keys on.
    mimalloc_test_stress_check_zero_slot_randomize => [
        CTest { conf: Some("abort_conf:true,check_zero:true,slot_randomize:true"), ..MIMALLOC_STRESS },
    ];
    /// The opt-in hardening tunables (`tests/c/tunables.c`).
    /// `zero_on_free`: a written block reads as zero after `free`, `sdallocx`
    /// and `free_sized`, and comes back zero from `malloc`; the control mode
    /// proves the default leaves the bytes. `slot_randomize`: one class's
    /// first allocations in a fresh process are a contiguous slot set in a
    /// non-monotone order; the control is ascending. `abort_conf` accepts
    /// both keys (they are live).
    c_tunables_zero_on_free => [
        CTest { prog: "tunables", args: &["zero"], conf: Some("abort_conf:true,zero_on_free:true"), ..BASE },
        CTest { prog: "tunables", args: &["dirty"], conf: Some("abort_conf:true"), ..BASE },
    ];
    c_tunables_slot_randomize => [
        CTest { prog: "tunables", args: &["random"], conf: Some("abort_conf:true,slot_randomize:true"), ..BASE },
        CTest { prog: "tunables", args: &["ordered"], conf: Some("abort_conf:true"), ..BASE },
    ];
    /// The fuzz driver (`c_fuzz_short`) under `exact_sized_free`: its sized
    /// frees all take the slow path.
    c_fuzz_short_under_exact_sized_free => [
        CTest { dir: "fuzz", prog: "fuzz", args: &["400000", "4"], conf: Some("abort_conf:true,exact_sized_free:true"), ..BASE },
    ];
    /// The fuzz driver (`c_fuzz_short`) once under each key, and both.
    c_fuzz_short_under_zero_on_free => [
        CTest { dir: "fuzz", prog: "fuzz", args: &["400000", "4"], conf: Some("abort_conf:true,zero_on_free:true"), ..BASE },
    ];
    c_fuzz_short_under_slot_randomize => [
        CTest { dir: "fuzz", prog: "fuzz", args: &["400000", "4"], conf: Some("abort_conf:true,slot_randomize:true"), ..BASE },
        CTest { dir: "fuzz", prog: "fuzz", args: &["200000", "4"],
            conf: Some("abort_conf:true,slot_randomize:true,zero_on_free:true,double_free_scan:true"), ..BASE },
    ];
    /// `tests/c/mseal.c`: the never-committed ranges of
    /// the reservations are sealed after init where the kernel allows it, and
    /// the allocator keeps working. A `SKIP` line where `mseal` is
    /// unavailable (Docker's default seccomp profile filters it).
    c_mseal => [ CTest { prog: "mseal", ..BASE } ];
    /// `tests/c/realloc_grow.c` (`huge/grow.rs`): a huge run grown by
    /// exact sizes through `realloc` stays where it is once it is the last
    /// run (at most one move), keeps its bytes and its guard; two runs
    /// grown in turn move only now and then; a grown run's usable size is
    /// `nallocx`'s, and the sized frees take it; `rallocx` and
    /// `challoc_realloc_usable` grow too, `MALLOCX_ZERO` zeroes the new
    /// bytes, `xallocx` never resizes; a grown run's pages come back zero
    /// through `calloc`; in a fork epoch a run grows past the mark but not
    /// into an extent freed during it. With `MADV_GUARD_INSTALL` markers,
    /// and under `guards:false`.
    c_realloc_grow => [
        CTest { prog: "realloc_grow", gate: Gate::GuardInstall, ..BASE },
        CTest { prog: "realloc_grow", conf: Some("abort_conf:true,guards:false"), ..BASE },
    ];
    /// `tests/c/realloc_shrink.c` (`huge/shrink.rs`): a huge run trimmed
    /// to fewer pages, still a run's size, stays where it is with its
    /// bytes; the pages it released are the next run's, zeroed by
    /// `calloc`; a shrunk run's usable size is `nallocx`'s, the sized frees
    /// take it, and the page past it faults; a read buffer trimmed to its
    /// length is not copied; `rallocx` (with `MALLOCX_ZERO` too) and
    /// `challoc_realloc_usable` shrink too; a shrink to a class size moves;
    /// the thread counters balance; in a fork epoch a run shrinks but
    /// does not grow back into what it released. With
    /// `MADV_GUARD_INSTALL` markers, and under `guards:false`. Under
    /// `zero_on_free` the trim moves, so the freed bytes are cleared and
    /// the next run on those pages reads zero.
    c_realloc_shrink => [
        CTest { prog: "realloc_shrink", gate: Gate::GuardInstall, ..BASE },
        CTest { prog: "realloc_shrink", conf: Some("abort_conf:true,guards:false"), ..BASE },
        CTest { prog: "realloc_shrink", args: &["zero_on_free"], conf: Some("abort_conf:true,zero_on_free:true"), ..BASE },
    ];
    /// `tests/c/features.c`: `challoc_features()` is a
    /// NUL-terminated `key=value` line equal to the `Kernel and CPU features:`
    /// line of `malloc_stats_print`, with every CPU key of this architecture.
    c_features => [ CTest { prog: "features", ..BASE } ];
    /// `tests/c/thp.c never`: the default issues
    /// no `MADV_HUGEPAGE` anywhere (no `hg` on the VMA of a class region,
    /// `stats.thp.mode` 0, nothing advised), `MADV_NOHUGEPAGE`s the class and
    /// metadata reservations (`nh`, `stats.thp.nohuge_ranges` 2) and leaves
    /// the huge region to the host's policy (no `nh` on the huge run; on an
    /// `always` host it shows `AnonHugePages` again).
    c_thp_never => [ CTest { prog: "thp", args: &["never"], ..BASE } ];
    /// `tests/c/thp.c always` under `thp:always`: with the PMD size enabled in
    /// sysfs the class region is committed in 2 MiB chunks, the VMA has `hg`
    /// and `THPeligible`, and 8 MiB touched show at least 4 MiB of
    /// `AnonHugePages`; with only smaller sizes the groups are advised; with
    /// nothing enabled the mode is off (a `SKIP` line). Forced to `never`
    /// under a cgroup limit below 1 GiB (a pass with a note).
    c_thp_always => [ CTest { prog: "thp", args: &["always"], conf: Some("thp:always"), ..BASE } ];
    /// `tests/c/thp.c always` again, named for `make test-cgroup-limit`'s
    /// `cargo test cgroup` filter so it runs under that target's 512 MiB
    /// limit: there `CHALLOC_EXPECT_CGROUP_LIMIT` is set, the program
    /// requires `opt.thp` forced to `never`, and the never checks (no class
    /// range advised, no `hg`, the `nh` flags) run on the slab tables
    /// `Shared::init` built with the cgroup's override (#933). Without a
    /// limit it is `c_thp_always`.
    c_cgroup_thp_always => [ CTest { prog: "thp", args: &["always"], conf: Some("thp:always"), ..BASE } ];
    /// `tests/c/thp.c auto` under `thp:auto`: active only where the kernel
    /// enables a folio size below the PMD and does not `madvise`-gate the PMD
    /// (needs `hugepages-64kB/enabled=madvise` and `hugepages-2048kB/enabled=
    /// never` from root; Ubuntu's default makes it inert, which the program
    /// checks as well, with a `SKIP` line).
    c_thp_auto => [ CTest { prog: "thp", args: &["auto"], conf: Some("thp:auto"), ..BASE } ];
    /// `tests/c/cgroup.c plain`: `stats.cgroup.*` read
    /// from C, `ENOENT` without a cgroup2, else `max` or a number that equals
    /// `CHALLOC_EXPECT_CGROUP_LIMIT` when `make test-cgroup-limit`'s
    /// `--memory=512m` run set it (the variable reaches the program through
    /// the inherited environment), and `current` following a 64 MiB
    /// allocation after the 10 ms sampling window.
    c_cgroup_stats => [ CTest { prog: "cgroup", args: &["plain"], ..BASE } ];
    /// `tests/c/cgroup.c off`: `cgroup:false` reads nothing (the keys are
    /// `ENOENT`, the report says `not tracked (cgroup:false)`) and the key is
    /// accepted by `abort_conf` (it is live).
    c_cgroup_off => [ CTest { prog: "cgroup", args: &["off"], conf: Some("cgroup:false,abort_conf:true"), ..BASE } ];
    /// `tests/c/cgroup.c bg`: with a background thread the cgroup is still
    /// tracked and sampled: the report prints the tracked `cgroup:` line and
    /// `stats.cgroup.current` follows the kernel's `memory.current`.
    c_cgroup_background_thread => [
        CTest { prog: "cgroup", args: &["bg"], conf: Some("background_thread:true,abort_conf:true"), ..BASE },
    ];
    /// `tests/c/cgroup_policy.c bands`: the design 11
    /// policy through the public keys. Without a cgroup2 the policy keys are
    /// `ENOENT`; tracked without a limit `decay_ms` is the configured period
    /// and `retention_cap` `SIZE_MAX`; under `make test-cgroup-limit`'s
    /// 512 MiB the program fills the cgroup to 80% (scaled `decay_ms`, then
    /// the 5% retention cap after freeing) and to 94% (`decay_ms` 0, one tick
    /// purges everything). Filling to 94% is why that target runs
    /// single-threaded.
    c_cgroup_policy_bands => [ CTest { prog: "cgroup_policy", args: &["bands"], ..BASE } ];
    /// `tests/c/cgroup_policy.c high`: the `memory.events` `high` row, in a
    /// child cgroup the program makes itself when the mount allows it (a
    /// `--privileged` container on a host without `nsdelegate` at the
    /// container's root); each refusal is a pass with a `SKIP` line.
    c_cgroup_policy_high => [ CTest { prog: "cgroup_policy", args: &["high"], ..BASE } ];
    /// `tests/c/cgroup_churn.c`: the churn program
    /// builds and runs under the preload at a small size in `report` mode (no
    /// criterion: the row proves the program runs). The criteria (held
    /// memory, RSS less `LazyFree`, under 100 MiB within 2 s of freeing
    /// 400 MiB and an eager purge with the policy on; RSS kept with
    /// `cgroup:false`) need a container of their own per run with swap off
    /// (`--memory=L --memory-swap=L`) and are `make test-cgroup-churn`,
    /// chained into `make test`.
    c_cgroup_churn_program => [ CTest { prog: "cgroup_churn", args: &["report", "64", "16"], ..BASE } ];
    /// `tests/c/cgroup_oscillate.c`: the oscillation
    /// program builds and completes a few cycles (3 s, 16..48 MiB live). The
    /// 5-minute run in 512 MiB is `make test-cgroup-oscillate` (opt-in).
    c_cgroup_oscillate_program => [ CTest { prog: "cgroup_oscillate", args: &["3", "16", "48", "200"], ..BASE } ];
    /// `tests/c/guard_slab.c fault`: under the preload,
    /// a write into the guard slab that follows a run of slabs of the 64-byte
    /// class faults (SIGSEGV caught in the program), while the last byte of
    /// the last slot before it and the first slot after it are writable. Guard
    /// slabs exist only where the kernel installs guard regions (6.13+), so
    /// the test skips elsewhere; the program finds the guard as the one slab
    /// no allocation came from, with the geometry from public `mallctl` keys.
    c_guard_slab_fault => [ CTest { prog: "guard_slab", args: &["fault"], gate: Gate::GuardInstall, ..BASE } ];
    /// `tests/c/guard_slab.c vmas`: 10,000 committed
    /// slabs of the 16-byte class (640 MiB of address space, one guard slab
    /// in eight where the kernel has `MADV_GUARD_INSTALL`) intersect at most
    /// `VMA_BOUND` (8) lines of `/proc/self/maps`: guard regions inside the
    /// read-write range do not split it. Runs on every kernel; without guard
    /// regions it checks that no slab was skipped and the bound still holds.
    c_guard_slab_vmas => [ CTest { prog: "guard_slab", args: &["vmas"], ..BASE } ];
    /// `tests/c/pagemap_guard.c on`: under the default configuration the
    /// guard slabs of the 16-, 64-, 256- and 1024-byte classes are found as
    /// the gaps no allocation came from and checked through
    /// `ioctl(PAGEMAP_SCAN)` without touching them: `PAGE_IS_GUARD` on the
    /// guard page and nowhere else (6.16+), or the fallback the program
    /// names (6.13..6.15: not present, swap-type; before 6.13: no guard slab
    /// exists; before 6.7: the gap check alone). Runs on every kernel.
    c_pagemap_guard_on => [ CTest { prog: "pagemap_guard", args: &["on"], ..BASE } ];
    /// `tests/c/pagemap_guard.c off`: the control, under `guards:false` no
    /// span has a gap and no page reads `PAGE_IS_GUARD`.
    c_pagemap_guard_off => [ CTest { prog: "pagemap_guard", args: &["off"], conf: Some("abort_conf:true,guards:false"), ..BASE } ];
    /// `tests/c/huge_hole.c`: the alignment holes the huge allocator leaves
    /// below an aligned run are committed memory. Once in the probed guard mode
    /// (guard-install on kernels with `MADV_GUARD_INSTALL`) and once under
    /// `guards:false` (no guard at all); the `PROT_NONE` fallback's holes
    /// are `huge::linux_tests::guard_vmas_are_bounded_by_live_runs`.
    c_huge_hole => [ CTest { prog: "huge_hole", ..BASE } ];
    c_huge_hole_no_guards => [ CTest { prog: "huge_hole", conf: Some("abort_conf:true,guards:false"), ..BASE } ];
    /// `tests/c/huge_vmas.c`: the VMAs the huge tier holds are bounded by
    /// its live runs (design 7). 40000 runs of
    /// 260 KiB placed, all freed and trimmed leave `/proc/self/maps` near
    /// its baseline and the process able to create a thread and open a
    /// file: in the probed mode, under `guards:false` (no guard at all),
    /// on an emulated kernel without `MADV_GUARD_INSTALL` (a seccomp
    /// filter; the `PROT_NONE` fallback), the same with `MADV_POPULATE_WRITE`
    /// refused too, and with every guard marker
    /// refused on an `mlock`ed span (the `PROT_NONE` guards of `mixed_guards`).
    c_huge_vmas => [
        CTest { prog: "huge_vmas", args: &["free"], conf: Some("abort_conf:true"), ..BASE },
        CTest { prog: "huge_vmas", args: &["free"], conf: Some("abort_conf:true,guards:false"), ..BASE },
        CTest { prog: "huge_vmas", args: &["noguard"], conf: Some("abort_conf:true"), stdout_has: &["guard_install=no"], ..BASE },
        CTest { prog: "huge_vmas", args: &["nopopulate"], conf: Some("abort_conf:true"), stdout_has: &["guard_install=no"], ..BASE },
        CTest { prog: "huge_vmas", args: &["mlock"], conf: Some("abort_conf:true"), ..BASE },
    ];
    /// The fuzz driver at a fraction of `make fuzz` (10M ops,
    /// 4 threads) so every `make test` runs it. Same seed as `make fuzz`.
    c_fuzz_short => [ CTest { dir: "fuzz", prog: "fuzz", args: &["400000", "4"], ..BASE } ];
    /// One thread and a 64-entry table: high churn per slot, no cross-thread
    /// traffic, so slots are reused quickly through the thread cache.
    c_fuzz_single_thread_small_table => [ CTest { dir: "fuzz", prog: "fuzz", args: &["200000", "1", "0x7", "64"], ..BASE } ];
    /// `free(NULL)`, `free_sized(NULL, 0)`, `malloc_usable_size(NULL)`,
    /// `realloc(NULL, 0)`, allocations and `newlocale`/`setlocale` from a
    /// `.preinit_array` entry, before any shared object's initialiser
    /// (glibc 2.44's `__newlocale` frees NULL from a static initialiser).
    c_preinit => [ CTest { prog: "preinit", ..BASE } ];
}

// ---------------------------------------------------------------------------
// Configuration sources: tests/c/conf.c under the
// real `.so`, through `run_conf`.
// ---------------------------------------------------------------------------

/// `conf` becomes the program's `je_malloc_conf` (statically initialised
/// and exported with `-rdynamic`, as a program linked against the
/// allocator would have it), `env` is added to the environment. With
/// `expect_abort` the first allocation must abort and stderr must carry
/// both the issue text and the `abort_conf` line; otherwise the program
/// must print `ok conf` and the allocator must not have complained.
fn run_conf(name: &str, conf: Option<&str>, env: &[(&str, &str)], expect_abort: Option<&str>) {
    run_conf_flags(name, conf, &[], env, expect_abort);
}

/// [`run_conf`] with extra compiler flags (`-DPLAIN` puts `conf` in the
/// program's `malloc_conf` instead of `je_malloc_conf`).
fn run_conf_flags(
    name: &str,
    conf: Option<&str>,
    extra: &[&str],
    env: &[(&str, &str)],
    expect_abort: Option<&str>,
) {
    let define = conf.map(|c| std::format!("-DCONF=\"{c}\""));
    let mut cflags = std::vec!["-rdynamic"];
    cflags.extend_from_slice(extra);
    if let Some(d) = &define {
        cflags.push(d);
    }
    let test = std::format!("c_conf {name}");
    match expect_abort {
        None => run_row(
            &test,
            &CTest {
                prog: "conf",
                cflags: &cflags,
                env,
                stderr_lacks: &["challoc:"],
                ..BASE
            },
        ),
        Some(text) => run_row(
            &test,
            &CTest {
                prog: "conf",
                cflags: &cflags,
                env,
                expect: Expect::Abort {
                    signal: SIGABRT,
                    stderr_contains: &[text, "challoc: abort_conf:"],
                },
                ..BASE
            },
        ),
    }
}

#[test]
fn c_conf_plain_symbol_interposes_the_library_definition() {
    // The program defines `malloc_conf` (Ruby-style, unprefixed); the
    // library defines one too, and the program's must be the one read: a
    // bad key in it aborts under abort_conf.
    run_conf_flags(
        "plain",
        Some("abort_conf:true,no_such_key:1"),
        &["-DPLAIN"],
        &[],
        Some("challoc: malloc_conf: unknown conf key \"no_such_key\""),
    );
    run_conf_flags(
        "plain_ok",
        Some("tcache:false,abort_conf:true"),
        &["-DPLAIN"],
        &[],
        None,
    );
}

#[test]
fn c_conf_symbol() {
    // Redis's own string plus abort_conf: parsed from the weak symbol
    // without complaint.
    run_conf(
        "symbol",
        Some("abort_conf:true,lg_tcache_nslots_mul:3,tcache_nslots_small_max:1000,junk:false"),
        &[],
        None,
    );
}

#[test]
fn c_conf_env() {
    run_conf(
        "env",
        None,
        &[(
            "MALLOC_CONF",
            "abort_conf:true,tcache_nslots_small_max:64,lg_tcache_nslots_mul:3",
        )],
        None,
    );
}

#[test]
fn c_conf_no_tcache() {
    run_conf(
        "notcache",
        None,
        &[("MALLOC_CONF", "abort_conf:true,tcache:false")],
        None,
    );
    run_conf(
        "check_zero",
        None,
        &[("MALLOC_CONF", "abort_conf:true,check_zero:true")],
        None,
    );
}

#[test]
fn c_conf_stats_print_reports_at_exit() {
    // `stats_print:true`: the text report on stderr (the
    // `malloc_message` path with no hook) at exit, and `abort_conf`
    // accepts the key. Without
    // the key nothing is printed at exit.
    run_row(
        "c_conf stats_print",
        &CTest {
            prog: "conf",
            env: &[("MALLOC_CONF", "abort_conf:true,stats_print:true")],
            stderr_has: &[
                "___ Begin jemalloc statistics ___",
                "  opt.stats_print: true\n",
                "--- End jemalloc statistics ---",
            ],
            ..BASE
        },
    );
    run_row(
        "c_conf stats_print off",
        &CTest {
            prog: "conf",
            env: &[("MALLOC_CONF", "abort_conf:true,stats_print:false")],
            stderr_lacks: &["jemalloc statistics"],
            ..BASE
        },
    );
    // A program that never allocates: challoc is never initialised, so
    // nothing prints and nothing initialises at exit.
    run_row(
        "c_conf stats_print never initialised",
        &CTest {
            prog: "stats_print_noinit",
            env: &[("MALLOC_CONF", "abort_conf:true,stats_print:true")],
            stderr_lacks: &["jemalloc statistics", "challoc:"],
            ..BASE
        },
    );
}

#[test]
fn c_conf_live_keys_pass_abort_conf() {
    // `thp` and `huge_retain_max` are live keys and pass.
    run_conf(
        "huge_retain_max",
        None,
        &[("MALLOC_CONF", "abort_conf:true,huge_retain_max:1048576")],
        None,
    );
    run_conf(
        "thp",
        None,
        &[("MALLOC_CONF", "abort_conf:true,thp:auto")],
        None,
    );
}

#[test]
fn c_conf_bad_symbol_aborts() {
    run_conf(
        "badsym",
        Some("abort_conf:true,no_such_key:1"),
        &[],
        Some("challoc: je_malloc_conf: unknown conf key \"no_such_key\""),
    );
}

#[test]
fn c_conf_bad_env_aborts_even_when_abort_conf_comes_later() {
    // The bad key is in CHALLOC_CONF, the highest-priority source, and
    // abort_conf arrives from the lower-priority symbol: it still applies.
    run_conf(
        "badenv",
        Some("abort_conf:true"),
        &[("CHALLOC_CONF", "tcache_nslots_small_max:1x")],
        Some("challoc: CHALLOC_CONF: invalid conf value \"1x\" for tcache_nslots_small_max"),
    );
}

#[test]
fn c_conf_env_overrides_the_symbol() {
    // The symbol asks for abort_conf, the environment turns it back off,
    // so the unknown key in the symbol only warns.
    run_row(
        "c_conf_env_overrides_the_symbol",
        &CTest {
            prog: "conf",
            cflags: &["-rdynamic", "-DCONF=\"abort_conf:true,no_such_key:1\""],
            conf: Some("abort_conf:false,narenas:-1"),
            stderr_has: &[
                "challoc: je_malloc_conf: unknown conf key \"no_such_key\"",
                "challoc: MALLOC_CONF: out-of-range conf value \"-1\" for narenas",
            ],
            ..BASE
        },
    );
}

/// CVE-2023-4911's shape (glibc's `GLIBC_TUNABLES`, parsed by a setuid
/// program's loader): a secure-execution process reads neither
/// `MALLOC_CONF` nor `CHALLOC_CONF` (`config::linux::theorem_secure_conf`
/// in `config.rs`). `tests/c/secure_conf.c` is linked against challoc
/// with an absolute run path, because the runtime linker ignores an
/// `LD_PRELOAD` path in a secure-execution process. Its plain copy under
/// `abort_conf:true,no_such_key:1,tcache:false`, in either variable,
/// aborts on the unknown key (and under `tcache:false` alone reads
/// `opt.tcache` false): the variables reach the parser. A setgid copy
/// (group 65534, so the effective group differs from the real one and
/// the kernel sets `AT_SECURE`) under both variables at once must not
/// abort, must read `opt.tcache` at its default (true), and must print
/// no `challoc:` line. The setgid copy needs `CAP_CHOWN` (root in the
/// test containers) and a mount that honours setgid (the target directory
/// or `/var/tmp`); elsewhere it is a skip.
#[test]
fn c_cve_2023_4911() {
    const TEST: &str = "c_cve_2023_4911";
    const BAD: &str = "abort_conf:true,no_such_key:1,tcache:false";
    let d = LinkedDir::new("secure-conf");
    let plain = d.path("secure_conf");
    let [ldir, rpath] = d.link_flags();
    d.cc(&[
        &std::format!("{}/tests/c/secure_conf.c", root()),
        "-o",
        &plain,
        &ldir,
        &rpath,
        "-lchalloc",
    ]);
    let run = |exe: &str, args: &[&str], env: &[(&str, &str)]| {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .env_remove("LD_PRELOAD")
            .env_remove("MALLOC_CONF")
            .env_remove("CHALLOC_CONF");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status, stdout, stderr)
    };

    // The controls: without AT_SECURE each variable is read.
    let (st, stdout, stderr) = run(&plain, &["0", "0"], &[("MALLOC_CONF", "tcache:false")]);
    assert!(
        st.success() && stdout.lines().any(|l| l == "ok secure_conf"),
        "{TEST}: plain copy under MALLOC_CONF=tcache:false ({st:?})\nstdout: {stdout}\nstderr: {stderr}"
    );
    for var in ["MALLOC_CONF", "CHALLOC_CONF"] {
        let (st, stdout, stderr) = run(&plain, &["0", "1"], &[(var, BAD)]);
        let want = std::format!("challoc: {var}: unknown conf key \"no_such_key\"");
        assert!(
            st.signal() == Some(SIGABRT) && stderr.contains(&want),
            "{TEST}: plain copy under {var}={BAD} must abort with `{want}` ({st:?})\nstdout: {stdout}\nstderr: {stderr}"
        );
    }

    // The setgid copy, compiled again rather than copied: a binary this
    // process wrote itself can be held open for writing by a child that
    // another test forks meanwhile, and its exec then fails with ETXTBSY.
    // It goes next to the library, or into /var/tmp where that mount
    // ignores setgid (a nosuid target directory).
    let var_tmp = std::format!("/var/tmp/challoc-{TEST}-{}", std::process::id());
    let cleanup = || {
        let _ = std::fs::remove_dir_all(&var_tmp);
    };
    let mut probes = Vec::new();
    let mut secure = None;
    for dir in [d.path(""), var_tmp.clone()] {
        std::fs::create_dir_all(&dir).unwrap();
        let exe = std::format!("{}/secure_conf_setgid", dir.trim_end_matches('/'));
        d.cc(&[
            &std::format!("{}/tests/c/secure_conf.c", root()),
            "-o",
            &exe,
            &ldir,
            &rpath,
            "-lchalloc",
        ]);
        if let Err(e) = std::os::unix::fs::chown(&exe, None, Some(65534)) {
            cleanup();
            d.remove();
            skip!(
                TEST,
                "chown to group 65534 failed ({e}): no CAP_CHOWN; the secure-execution run not made"
            );
        }
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o2755)).unwrap();
        }
        let (st, stdout, stderr) = run(&exe, &["probe"], &[]);
        assert!(
            st.success(),
            "{TEST}: setgid probe {exe} ({st:?})\nstdout: {stdout}\nstderr: {stderr}"
        );
        if stdout.trim() == "AT_SECURE=1" {
            secure = Some(exe);
            break;
        }
        probes.push(std::format!("{exe}: {}", stdout.trim()));
    }
    let Some(secure) = secure else {
        cleanup();
        d.remove();
        skip!(
            TEST,
            "no setgid copy ran with AT_SECURE=1 ({}: a nosuid mount or no_new_privs); the secure-execution run not made",
            probes.join(", ")
        );
    };
    let (st, stdout, stderr) = run(
        &secure,
        &["1", "1"],
        &[("MALLOC_CONF", BAD), ("CHALLOC_CONF", BAD)],
    );
    assert!(
        st.success() && stdout.lines().any(|l| l == "ok secure_conf"),
        "{TEST}: setgid copy under MALLOC_CONF and CHALLOC_CONF={BAD} ({st:?})\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        !stderr.contains("challoc:"),
        "{TEST}: challoc wrote to stderr in a secure-execution process:\n{stderr}"
    );
    std::eprintln!("{TEST}: {secure}: {}", stdout.trim_end());
    cleanup();
    d.remove();
}

// ---------------------------------------------------------------------------
// The release .so itself: symbol tables and the jemalloc-soname stage.
// ---------------------------------------------------------------------------

/// The release `.so` exports the whole design 13.1/13.2 symbol list: the
/// `*allocx` family, `mallctl*`, the reports, the glibc extras and every
/// `je_` alias as global functions; `malloc_message`/`je_malloc_message`
/// and `malloc_conf` as global objects a program can preempt, and
/// `je_malloc_conf` as a weak undefined reference.
#[test]
fn jemalloc_symbols_in_release_so() {
    let so = release_so();
    let dynsym = Command::new("readelf")
        .args(["--dyn-syms", "-W", &so])
        .output()
        .unwrap();
    assert!(dynsym.status.success(), "readelf --dyn-syms failed");
    let dynsym = String::from_utf8_lossy(&dynsym.stdout);
    let line = |sym: &str| {
        dynsym
            .lines()
            .find(|l| l.ends_with(&std::format!(" {sym}")) && !l.contains(" UND "))
    };
    for sym in [
        "mallocx",
        "rallocx",
        "xallocx",
        "sallocx",
        "dallocx",
        "sdallocx",
        "nallocx",
        "mallctl",
        "mallctlnametomib",
        "mallctlbymib",
        "malloc_stats_print",
        "malloc_info",
        "malloc_stats",
        "malloc_trim",
        "mallopt",
        "mallinfo",
        "mallinfo2",
        "je_malloc",
        "je_free",
        "je_calloc",
        "je_realloc",
        "je_aligned_alloc",
        "je_memalign",
        "je_posix_memalign",
        "je_valloc",
        "je_pvalloc",
        "je_malloc_usable_size",
        "challoc_version",
        "challoc_features",
        "challoc_malloc_usable",
        "challoc_calloc_usable",
        "challoc_realloc_usable",
        "challoc_free_usable",
        "challoc_cow_begin",
        "challoc_cow_end",
        "challoc_cow_stat",
        "je_mallocx",
        "je_rallocx",
        "je_xallocx",
        "je_sallocx",
        "je_dallocx",
        "je_sdallocx",
        "je_nallocx",
        "je_mallctl",
        "je_mallctlnametomib",
        "je_mallctlbymib",
        "je_malloc_stats_print",
    ] {
        let l = line(sym).unwrap_or_else(|| panic!("{sym} is not defined in {so}:\n{dynsym}"));
        assert!(
            l.contains(" FUNC ") && l.contains(" GLOBAL "),
            "{sym} must be a global function: {l}"
        );
    }
    for sym in ["malloc_message", "je_malloc_message", "malloc_conf"] {
        let l = line(sym).unwrap_or_else(|| panic!("{sym} is not defined in {so}:\n{dynsym}"));
        assert!(
            l.contains(" OBJECT ") && l.contains(" GLOBAL "),
            "{sym} must be a global object: {l}"
        );
    }
    // `je_malloc_conf` is read from the program, never defined here: a weak
    // undefined reference resolved through the GOT.
    {
        let sym = "je_malloc_conf";
        let l = dynsym
            .lines()
            .find(|l| l.ends_with(&std::format!(" {sym}")));
        let l = l.unwrap_or_else(|| panic!("{sym} not referenced by {so}:\n{dynsym}"));
        assert!(
            l.contains(" WEAK ") && l.contains(" UND "),
            "{sym} must be a weak undefined reference: {l}"
        );
    }
}

/// The release `.so` defines all 20 operator symbols, references
/// libstdc++'s two helpers and the C++ runtime entry points of
/// `cxx_handler.cpp` only weakly (so a C process without libstdc++ still
/// loads it under `BIND_NOW`), has no other strong undefined symbol than
/// glibc's, keeps the shim's function out of the dynamic symbol table, and
/// has `.eh_frame` coverage for the operator that `std::bad_alloc` unwinds
/// through.
#[test]
fn cxx_symbols_in_release_so() {
    let so = release_so();
    let dynsym = Command::new("readelf")
        .args(["--dyn-syms", "-W", &so])
        .output()
        .unwrap();
    assert!(dynsym.status.success(), "readelf --dyn-syms failed");
    let dynsym = String::from_utf8_lossy(&dynsym.stdout);
    let defined = |sym: &str| {
        dynsym.lines().any(|l| {
            l.contains(" FUNC ")
                && l.contains(" GLOBAL ")
                && !l.contains(" UND ")
                && l.ends_with(&std::format!(" {sym}"))
        })
    };
    for sym in [
        "_Znwm",
        "_Znam",
        "_ZnwmRKSt9nothrow_t",
        "_ZnamRKSt9nothrow_t",
        "_ZnwmSt11align_val_t",
        "_ZnamSt11align_val_t",
        "_ZnwmSt11align_val_tRKSt9nothrow_t",
        "_ZnamSt11align_val_tRKSt9nothrow_t",
        "_ZdlPv",
        "_ZdaPv",
        "_ZdlPvRKSt9nothrow_t",
        "_ZdaPvRKSt9nothrow_t",
        "_ZdlPvm",
        "_ZdaPvm",
        "_ZdlPvSt11align_val_t",
        "_ZdaPvSt11align_val_t",
        "_ZdlPvSt11align_val_tRKSt9nothrow_t",
        "_ZdaPvSt11align_val_tRKSt9nothrow_t",
        "_ZdlPvmSt11align_val_t",
        "_ZdaPvmSt11align_val_t",
    ] {
        assert!(
            defined(sym),
            "{sym} is not a defined global function in {so}:\n{dynsym}"
        );
    }
    for sym in [
        "_ZSt15get_new_handlerv",
        "_ZSt17__throw_bad_allocv",
        "__gxx_personality_v0",
        "__cxa_begin_catch",
        "__cxa_end_catch",
    ] {
        let line = dynsym
            .lines()
            .find(|l| l.ends_with(&std::format!(" {sym}")));
        let line = line.unwrap_or_else(|| panic!("{sym} not referenced by {so}"));
        assert!(
            line.contains(" WEAK ") && line.contains(" UND "),
            "{sym} must be a weak undefined reference: {line}"
        );
    }
    for line in dynsym.lines() {
        assert!(
            !(line.contains(" GLOBAL ") && line.contains(" UND ")) || line.contains("@GLIBC_"),
            "strong undefined symbol outside glibc: {line}"
        );
    }
    assert!(
        !dynsym.contains("challoc_call_new_handler"),
        "the shim's function must stay hidden:\n{dynsym}"
    );
    assert!(
        !dynsym.contains("libstdc++"),
        "no DT_NEEDED on libstdc++ expected"
    );
    let needed = Command::new("readelf").args(["-d", &so]).output().unwrap();
    let needed = String::from_utf8_lossy(&needed.stdout);
    assert!(
        !needed.contains("libstdc++"),
        "libchalloc.so must not need libstdc++:\n{needed}"
    );

    // `.eh_frame` must cover `_Znwm` so the unwinder can pass through it.
    let nm = Command::new("nm")
        .args(["-D", "--defined-only", &so])
        .output()
        .unwrap();
    let nm = String::from_utf8_lossy(&nm.stdout);
    let addr = nm
        .lines()
        .find(|l| l.ends_with(" _Znwm"))
        .and_then(|l| l.split(' ').next())
        .expect("_Znwm in nm");
    let addr = usize::from_str_radix(addr, 16).unwrap();
    let frames = Command::new("readelf")
        .args(["--debug-dump=frames", &so])
        .output()
        .unwrap();
    let frames = String::from_utf8_lossy(&frames.stdout);
    let covered = frames.lines().filter(|l| l.contains("FDE")).any(|l| {
        let Some(pc) = l.split("pc=").nth(1) else {
            return false;
        };
        let mut r = pc.split("..");
        let lo = usize::from_str_radix(r.next().unwrap_or("").trim(), 16).unwrap_or(usize::MAX);
        let hi = usize::from_str_radix(r.next().unwrap_or("").trim(), 16).unwrap_or(0);
        lo <= addr && addr < hi
    });
    assert!(covered, "no FDE covers _Znwm at {addr:#x}");
}

/// The `jemalloc-soname` build staged by
/// `scripts/jemalloc-compat.sh` (`make jemalloc-compat`; `make test` runs it
/// after the release build). The staged `libjemalloc.so.2` carries that
/// soname and exactly the export list of `libchalloc.so`, whose own soname
/// is `libchalloc.so.0` (design 13.6); the `libjemalloc.so` link name and `jemalloc.pc` resolve
/// through `pkg-config`; and `tests/c/jemalloc_link.c`, linked with nothing
/// but `$(pkg-config --cflags --libs jemalloc)`, records `libjemalloc.so.2`
/// in `DT_NEEDED`, fails without the staging directory on the library path,
/// and with it has every malloc entry point served from that file.
#[test]
fn jemalloc_compat_stage() {
    let lib = std::format!("{}/jemalloc-compat/stage/lib", target_dir());
    let so2 = std::format!("{lib}/libjemalloc.so.2");
    assert!(
        std::path::Path::new(&so2).exists(),
        "{so2} missing: run `sh scripts/jemalloc-compat.sh` first (`make test` does)"
    );
    let default_so = release_so();

    let dynamic = |path: &str| {
        let out = Command::new("readelf").args(["-d", path]).output().unwrap();
        assert!(out.status.success(), "readelf -d {path} failed");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let compat_dyn = dynamic(&so2);
    assert!(
        compat_dyn.contains("Library soname: [libjemalloc.so.2]"),
        "{so2} lacks the soname:\n{compat_dyn}"
    );
    let default_dyn = dynamic(&default_so);
    assert!(
        default_dyn.contains("Library soname: [libchalloc.so.0]"),
        "the default build must carry the soname libchalloc.so.0:\n{default_dyn}"
    );

    // The feature changes the soname and nothing else that is visible.
    let exports = |path: &str| -> std::collections::BTreeSet<String> {
        let out = Command::new("readelf")
            .args(["--dyn-syms", "-W", path])
            .output()
            .unwrap();
        assert!(out.status.success(), "readelf --dyn-syms {path} failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.contains(" GLOBAL ") && !l.contains(" UND "))
            .filter_map(|l| l.split_whitespace().last().map(String::from))
            .collect()
    };
    let (compat, default) = (exports(&so2), exports(&default_so));
    assert!(
        compat == default,
        "export lists differ\nonly in libjemalloc.so.2: {:?}\nonly in libchalloc.so: {:?}",
        compat.difference(&default).collect::<Vec<_>>(),
        default.difference(&compat).collect::<Vec<_>>()
    );
    for sym in [
        "malloc",
        "free",
        "mallctl",
        "mallocx",
        "je_malloc",
        "je_mallctl",
    ] {
        assert!(compat.contains(sym), "{sym} not exported by {so2}");
    }

    // Link name and pkg-config file.
    let link =
        std::fs::read_link(std::format!("{lib}/libjemalloc.so")).expect("libjemalloc.so symlink");
    assert_eq!(link, std::path::Path::new("libjemalloc.so.2"));
    let pc_dir = std::format!("{lib}/pkgconfig");
    let pkg_config = |args: &[&str]| {
        let out = Command::new("pkg-config")
            .env("PKG_CONFIG_PATH", &pc_dir)
            .args(args)
            .arg("jemalloc")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "pkg-config {args:?} jemalloc failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from(String::from_utf8_lossy(&out.stdout).trim())
    };
    let version = super::mallctl::VERSION_STR.split('-').next().unwrap();
    assert_eq!(pkg_config(&["--modversion"]), version);
    pkg_config(&["--exists", "--atleast-version=5.3"]);
    let libs = pkg_config(&["--libs"]);
    let cflags = pkg_config(&["--cflags"]);
    let libs: Vec<&str> = libs.split_whitespace().collect();
    let cflags: Vec<&str> = cflags.split_whitespace().collect();
    assert!(
        libs.contains(&std::format!("-L{lib}").as_str()) && libs.contains(&"-ljemalloc"),
        "pkg-config --libs: {libs:?}"
    );

    // A link-only consumer: DT_NEEDED names the soname, not the file it was
    // linked against; the loader needs the staging directory to find it.
    let bin = compiled(&CTest {
        prog: "jemalloc_link",
        cflags: &cflags,
        ldflags: &libs,
        ..BASE
    });
    let needed = dynamic(&bin);
    assert!(
        needed.contains("Shared library: [libjemalloc.so.2]"),
        "jemalloc_link DT_NEEDED:\n{needed}"
    );
    assert!(
        !needed.contains("libchalloc"),
        "jemalloc_link must not need libchalloc:\n{needed}"
    );

    let bare = Command::new(&bin).arg(&lib).output().unwrap();
    assert!(
        !bare.status.success(),
        "jemalloc_link passed without the staged library on the path:\n{}",
        String::from_utf8_lossy(&bare.stdout)
    );
    let run = Command::new(&bin)
        .arg(&lib)
        .env("LD_LIBRARY_PATH", &lib)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success(),
        "jemalloc_link failed ({:?})\nstdout: {stdout}\nstderr: {stderr}",
        run.status
    );
    assert!(
        stdout.lines().any(|l| l == "ok jemalloc_link"),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    std::eprintln!("jemalloc_link: {}", stdout.trim_end());
}

/// A few ordinary programs under `LD_PRELOAD`: the library survives real
/// startup sequences (a shell, readelf, the C compiler).
#[test]
fn ordinary_programs_run_under_ld_preload() {
    let so = release_so();
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    for cmd in [
        std::vec!["sh", "-c", "ls /usr/lib >/dev/null && echo preload-ok"],
        std::vec!["readelf", "-h", so.as_str()],
        std::vec![cc.as_str(), "--version"],
    ] {
        let run = std::process::Command::new(cmd[0])
            .args(&cmd[1..])
            .env("LD_PRELOAD", &so)
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{cmd:?} failed under LD_PRELOAD: {}",
            String::from_utf8_lossy(&run.stderr)
        );
    }
}

/// The most stack one function of the shipped library may reserve
/// (design 13.8): what an entry point needs of its caller's stack is a few
/// such frames, and a `PTHREAD_STACK_MIN` thread has about 12 KiB left
/// after glibc's own (`tests/c/small_stack.c`).
#[cfg(target_arch = "x86_64")]
const FRAME_BUDGET: usize = 2048;

/// Frames past [`FRAME_BUDGET`], by exact name, each with the most it may
/// grow to: on cold paths (the tick, the cache flush, initialisation),
/// measured with the rest of their paths in `small_stack`'s 6 KiB of
/// headroom. A new one, or one of these growing, fails; every other
/// frame a `malloc`, a `free`, a `fork`, a tick or a statistics call can
/// reach fits the budget.
#[cfg(target_arch = "x86_64")]
const KNOWN: &[(&str, usize)] = &[
    // The decay pass of one class (the tick, `arena.<i>.decay`).
    ("challoc::purge::decay_one", 2816),
    // A cgroup file read into its path buffer (the tick's sample).
    ("challoc::sys::cgroup::linux::read_in", 2304),
    // A cache flush's grouping of the slots by slab (`free`'s slow path).
    ("challoc::heap::flush::group_by_slab", 2304),
    // Initialisation, once per process, from ld.so's or libc's first
    // allocation before `main`, not on a program's small thread (design
    // 13.8): 6.7 KiB at quantum 16 and 7.3 at quantum 8, whose class
    // tables are longer (`/etc/challoc.conf` is read into a static,
    // `config::conf_buffer`).
    ("challoc::api::init_slow", 7680),
    // The by-value discovery: init's under `thp:always` only (and the
    // tests'; `cgroup:false` returns the untracked record before it); the
    // deferred one builds the record in place. Under `thp:always` init's
    // peak is init_slow's frame plus this one, about 16 KiB, before
    // `main` (design 13.8).
    ("<challoc::sys::cgroup::Cgroup>::discover_scanned", 8704),
];

/// Each function's frame from its prologue (x86_64): its pushes, its
/// `sub $n, %rsp`, a realignment (`and $-a, %rsp`, up to `a - 8` bytes)
/// and a stack-probe loop's target (`sub $n, %r11` or `lea -n(%rsp),
/// %r11`, the loop's own 4 KiB steps not counted twice). A shrink-wrapped
/// function lays an early exit (`ret`, `jmp`) out before its frame, so
/// the largest `sub $n, %rsp` anywhere in it, with the pushes, counts
/// too. (`.eh_frame`'s CFA offsets miss the realigned frames, whose CFA
/// is `%rbp`-based.)
#[cfg(target_arch = "x86_64")]
fn prologue_frames(disasm: &str) -> Vec<(usize, String)> {
    fn hex(s: &str) -> Option<usize> {
        usize::from_str_radix(s.strip_prefix("0x")?, 16).ok()
    }
    let mut out = Vec::new();
    let mut name: Option<String> = None;
    let mut ins: Vec<&str> = Vec::new();
    let mut flush = |name: &Option<String>, ins: &[&str]| {
        let Some(name) = name else { return };
        let (mut total, mut probe) = (0usize, None);
        let (mut pushes, mut deepest) = (0usize, 0usize);
        for i in ins.iter() {
            let mut w = i.split_whitespace();
            match (w.next(), w.next().unwrap_or("")) {
                (Some("push"), _) if pushes < 8 * 6 => pushes += 8,
                (Some("sub"), arg) => {
                    if let Some(("$", n)) = arg.split_once(",%rsp").map(|(src, _)| src.split_at(1))
                    {
                        let n = hex(n).unwrap_or(0);
                        if n != 0x1000 {
                            deepest = deepest.max(n);
                        }
                    }
                }
                _ => {}
            }
        }
        for i in ins.iter().take(40) {
            let mut w = i.split_whitespace();
            let (Some(op), arg) = (w.next(), w.next().unwrap_or("")) else {
                continue;
            };
            match op {
                "call" | "ret" | "jmp" => break,
                "push" => total += 8,
                "sub" | "lea" | "and" => {
                    let (src, dst) = arg.split_once(',').unwrap_or((arg, ""));
                    let imm = src.strip_prefix('$').and_then(hex);
                    match (op, dst) {
                        ("sub", "%r11") => probe = imm,
                        ("lea", "%r11") => {
                            probe = src
                                .strip_prefix('-')
                                .and_then(|s| s.strip_suffix("(%rsp)"))
                                .and_then(hex)
                        }
                        ("sub", "%rsp") if !(probe.is_some() && imm == Some(0x1000)) => {
                            total += imm.unwrap_or(0)
                        }
                        ("and", "%rsp") => {
                            total += imm.map_or(0, |m| (!m).wrapping_add(1).saturating_sub(8))
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        out.push((
            (total + probe.unwrap_or(0)).max(pushes + deepest),
            name.clone(),
        ));
    };
    for line in disasm.lines() {
        if let Some(n) = line
            .strip_suffix(">:")
            .and_then(|l| l.split_once(" <"))
            .map(|(_, n)| n)
        {
            flush(&name, &ins);
            name = Some(n.into());
            ins.clear();
        } else if let Some((_, i)) = line.split_once(":\t") {
            ins.push(i.trim());
        }
    }
    flush(&name, &ins);
    out
}

/// Every function of the shipped library reserves at most
/// [`FRAME_BUDGET`] bytes of stack, or is one of the [`KNOWN`] few within
/// its cap: a large array or a big by-value record (an `ArenaStats`, which
/// the statistics collect into a `stats::Scratch` instead)
/// on a path a `malloc`, a `free`, a `fork` or a tick can reach fails
/// here, before it overflows a small thread's stack. The prologue parser
/// is checked on the largest frame, so it cannot pass by reading nothing.
/// x86_64 only: the code is the same on aarch64, where `small_stack` runs
/// too.
#[cfg(target_arch = "x86_64")]
#[test]
fn every_frame_fits_the_budget() {
    let so = release_so();
    let dis = Command::new("objdump")
        .args(["-d", "--no-show-raw-insn", "-C", "-M", "att", &so])
        .output()
        .unwrap();
    assert!(dis.status.success(), "objdump -d failed");
    let frames = prologue_frames(&String::from_utf8_lossy(&dis.stdout));
    let biggest = frames.iter().map(|(f, _)| *f).max().unwrap_or(0);
    assert!(
        biggest > 8192,
        "the prologue parser read {biggest} bytes at most"
    );
    let over: Vec<String> = frames
        .iter()
        .filter(|(f, n)| *f > FRAME_BUDGET && !KNOWN.iter().any(|(k, cap)| n == k && f <= cap))
        .map(|(f, n)| std::format!("{f:>6} {n}"))
        .collect();
    assert!(
        over.is_empty(),
        "frames past {FRAME_BUDGET} bytes (shrink them: design 13.8):\n{}",
        over.join("\n")
    );
}

/// A scratch directory for the programs that link challoc instead of
/// preloading it, or `dlopen` it by path: the release library under its
/// link name (`libchalloc.so`, for `-lchalloc`) and its soname
/// (`libchalloc.so.0`, what the runtime linker and `dlopen` look for).
/// One per test and process, under `target/ctests/`; [`LinkedDir::remove`]
/// deletes it once the test passed (a failure leaves it to inspect).
struct LinkedDir {
    dir: String,
    so: String,
}

impl LinkedDir {
    fn new(test: &str) -> Self {
        let so = release_so();
        let dir = std::format!("{}/ctests/{test}-{}", target_dir(), std::process::id());
        std::fs::create_dir_all(&dir).unwrap();
        let soname = std::format!("{dir}/libchalloc.so.0");
        let _ = std::fs::remove_file(&soname);
        std::os::unix::fs::symlink(&so, &soname).unwrap();
        std::fs::copy(&so, std::format!("{dir}/libchalloc.so")).unwrap();
        LinkedDir { dir, so }
    }

    /// The path of `name` in the directory.
    fn path(&self, name: &str) -> String {
        std::format!("{}/{name}", self.dir)
    }

    /// `-L<dir>` and `-Wl,-rpath,<dir>`: link against the libraries here
    /// and find them here at run time.
    fn link_flags(&self) -> [String; 2] {
        [
            std::format!("-L{}", self.dir),
            std::format!("-Wl,-rpath,{}", self.dir),
        ]
    }

    /// Compile through `scripts/ctest-cc.sh` (QUANTUM from the release
    /// library).
    fn cc(&self, args: &[&str]) {
        let st = Command::new("sh")
            .arg(std::format!("{}/scripts/ctest-cc.sh", root()))
            .env("CHALLOC_LIB", &self.so)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "ctest-cc.sh {args:?} failed");
    }

    /// Run `exe` with `args`, under `LD_PRELOAD` of the release library or
    /// without any preload, and require exit 0 and a line starting with
    /// `ok`.
    fn run_ok(&self, exe: &str, args: &[&str], preload: bool, ok: &str) {
        let mut cmd = Command::new(exe);
        cmd.args(args);
        if preload {
            cmd.env("LD_PRELOAD", &self.so);
        } else {
            cmd.env_remove("LD_PRELOAD");
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.lines().any(|l| l.starts_with(ok)),
            "{exe} {args:?}: {:?} (want `{ok}`)\nstdout: {stdout}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        std::eprintln!("{exe}: {}", stdout.trim_end());
    }

    fn remove(self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Atfork handlers registered by a library the program links, whose
/// constructor runs before challoc initialises whether challoc is
/// preloaded or linked before or after it: their prepare handler (after
/// challoc's) and their parent and child handlers (before challoc's
/// release) allocate in the fork window, and `fork` returns
/// (`tests/c/atfork_early.c -DLINKED_LIB` over `tests/c/atfork_lib.c`).
#[test]
fn atfork_handlers_of_linked_libraries_may_allocate() {
    let d = LinkedDir::new("atfork-linked");
    let lib = d.path("libatfork_lib.so");
    let lib_src = std::format!("{}/tests/c/atfork_lib.c", root());
    d.cc(&["-shared", "-fPIC", &lib_src, "-o", &lib]);
    let src = std::format!("{}/tests/c/atfork_early.c", root());
    let [ldir, rpath] = d.link_flags();
    let builds: [(&str, &[&str], bool); 3] = [
        ("preloaded", &["-latfork_lib"], true),
        ("challoc-first", &["-lchalloc", "-latfork_lib"], false),
        ("library-first", &["-latfork_lib", "-lchalloc"], false),
    ];
    for (name, libs, preload) in builds {
        let exe = d.path(&std::format!("atfork_linked_{name}"));
        let mut args = std::vec!["-DLINKED_LIB", &src, "-o", &exe, &ldir, &rpath];
        args.extend_from_slice(libs);
        d.cc(&args);
        d.run_ok(&exe, &[], preload, "ok atfork_early (linked library)");
    }
    d.remove();
}

/// `tests/c/atfork_pool.c` with challoc linked rather than preloaded: the
/// thread pool's prepare handler, registered from the program's
/// constructor, stops its allocating workers and every `fork` returns.
#[test]
fn atfork_pool_with_challoc_linked() {
    let d = LinkedDir::new("atfork-pool-linked");
    let exe = d.path("atfork_pool_linked");
    let src = std::format!("{}/tests/c/atfork_pool.c", root());
    let [ldir, rpath] = d.link_flags();
    d.cc(&[&src, "-o", &exe, &ldir, &rpath, "-lchalloc"]);
    d.run_ok(&exe, &[], false, "ok atfork_pool");
    d.remove();
}

/// A `fork` while another thread initialises challoc, loaded late by
/// `dlopen` into a glibc-malloc process, leaves a child whose first call
/// completes (`tests/c/fork_init.c`, run bare).
#[test]
fn fork_during_late_init_completes() {
    let d = LinkedDir::new("fork-init");
    let exe = d.path("fork_init");
    d.cc(&[&std::format!("{}/tests/c/fork_init.c", root()), "-o", &exe]);
    d.run_ok(&exe, &[&d.path("libchalloc.so.0")], false, "ok fork_init");
    d.remove();
}

/// challoc loaded late by `dlopen` into a glibc-malloc process does not
/// initialise, and its `free` of a glibc pointer aborts naming the late
/// load (`tests/c/dlopen_late.c`, run bare).
#[test]
fn dlopen_late_does_not_initialise() {
    let d = LinkedDir::new("dlopen-late");
    let exe = d.path("dlopen_late");
    d.cc(&[
        &std::format!("{}/tests/c/dlopen_late.c", root()),
        "-o",
        &exe,
    ]);
    d.run_ok(&exe, &[&d.path("libchalloc.so.0")], false, "ok dlopen_late");
    d.remove();
}

/// The `staticlib` crate type works: `tests/c/static_link.c`, linked
/// against `libchalloc.a` with no shared challoc, gets every allocation
/// (libc's own included) from challoc, from several threads (#58). Run
/// bare.
#[test]
fn static_link_serves_every_malloc() {
    let archive = std::format!("{}/release/libchalloc.a", target_dir());
    assert!(
        std::path::Path::new(&archive).exists(),
        "{archive} missing: run `cargo build --release` first (`make test` does)"
    );
    let d = LinkedDir::new("static-link");
    let exe = d.path("static_link");
    d.cc(&[
        &std::format!("{}/tests/c/static_link.c", root()),
        &archive,
        "-o",
        &exe,
    ]);
    d.run_ok(&exe, &[], false, "ok static_link");
    d.remove();
}
