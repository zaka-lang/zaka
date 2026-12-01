//! A C lib built from Zaka with each backend, `zakac build --backend c|native
//! --emit lib`, called from a C program and from a Rust program through the
//! static lib.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use zakac_codegen_target_c::driver::host_abi;
use zakac_codegen_target_c::driver::prefix_in;
use zakac_codegen_target_c::driver::runtime_lib;
use zakac_codegen_target_c::toolchain::Dialect;
use zakac_codegen_target_c::toolchain::Tool;
use zakac_codegen_target_c::toolchain::find_cc_for;
use zakac_codegen_target_c::toolchain::separate_runtime_file;
use zakac_codegen_target_c::toolchain::shared_runtime_file;
use zakac_rust_sugars::do_if;
use zakac_rust_sugars::tern;

/// What the C driver prints.
const FROM_C: &str = "\
add 0 42
no result 0
မင်္ဂလာပါ Zaka
greet 0 4
manhattan 0 7
mirror 0 4 3
echo 0 hi!
echo with no out 0
squares 0 2 7 49
older 0 Ann Jr 31
names 0 2 Dr Ann, Dr Bo
count_names 0 2
same_people 0 2 Ann 30 Bo 4
trap before none
divide 1
trap the program stopped: integer division or remainder with zero as divisor (in စား, \
                      at mathlib.zaka:10:1)
trap code 1 1 zero_divisor mathlib
trap at စား mathlib.zaka:10:1, 1 calls, the latest 1
after 0
trap after reset none
reset 0 3
";

/// What the Rust driver prints.
const FROM_RUST: &str = "\
add 0 42
မင်္ဂလာပါ Rust
greet 0 4
divide 1
trap the program stopped: integer division or remainder with zero as divisor (in စား, \
                         at mathlib.zaka:10:1)
trap kind zero_divisor mathlib
after 0
";

/// The folder of the inputs of the C lib tests of the C target.
///
/// # Returns
///
/// The folder.
fn c_inputs() -> PathBuf
{
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../zakac_codegen_target_c/tests/inputs/libs")
}

/// Run a command and assert that it succeeded.
///
/// # Arguments
///
/// * `cmd` - The command.
/// * `what` - What it does, for the failure.
///
/// # Returns
///
/// What it printed.
fn ran(cmd: &mut Command, what: &str) -> String
{
    let out = cmd.output().unwrap();
    let errors = String::from_utf8_lossy(&out.stderr);
    let printed = String::from_utf8_lossy(&out.stdout);
    // The code of a crash tells its kind on Windows, as 0xC0000005 does.
    let code =
        out.status.code().map_or("none".into(), |c| format!("{c} ({:#x})", c as u32));
    assert!(
        out.status.success(),
        "{what} failed with code {code}:\nstdout:\n{printed}\nstderr:\n{errors}"
    );
    // The C of Windows writes a line end as `\r\n`; the runtime writes `\n`.
    String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n")
}

/// What the C program that links two libs prints.
const TWO_LIBS: &str = "\
add 0 42
twice 0 42
half 1 twicelib
မင်္ဂလာပါ Zaka
greet 0 4
divide 1
traps math none
latest mathlib
after 0 0 10
reset 0 3
";

/// Build the lib of `mathlib.zaka` with a backend into a folder of its own.
///
/// # Arguments
///
/// * `dir` - The folder.
/// * `backend` - The backend, `c` or `native`.
fn build_lib(dir: &Path, backend: &str) { build_named(dir, backend, "mathlib", &[]) }

/// Build the lib of `<name>.zaka` of the inputs with a backend into a folder.
///
/// # Arguments
///
/// * `dir` - The folder.
/// * `backend` - The backend, `c` or `native`.
/// * `name` - The name of the lib and of its file.
/// * `flags` - More flags of the build.
fn build_named(dir: &Path, backend: &str, name: &str, flags: &[&str])
{
    let file = format!("{name}.zaka");
    do_if!(!dir.join(&file).exists(), {
        std::fs::copy(c_inputs().join(&file), dir.join(&file)).unwrap();
    });
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zakac"));
    // The trap names the file as the build was given it.
    cmd.current_dir(dir).env("ZAKAC_NO_CONFIG", "1");
    cmd.args(["build", "--backend", backend, "--emit", "lib", "--cache"]);
    cmd.arg(format!("cache_{name}")).args(flags).args(["-o", name, &file]);
    ran(&mut cmd, &format!("the build of {name} with the {backend} backend"));
}

/// The file of a static lib of a folder, as the toolchain of the host names
/// it: `lib<name>.a`, or `<name>.lib` for MSVC.
///
/// # Arguments
///
/// * `name` - The name of the lib.
///
/// # Returns
///
/// The file name.
fn static_file(name: &str) -> String
{
    match Dialect::of(host_abi())
    {
        Dialect::Msvc => format!("{name}.lib"),
        Dialect::Gnu => format!("lib{name}.a"),
    }
}

/// The C compiler of the host, or `None` when the host has none.
///
/// # Returns
///
/// The compiler.
fn host_cc() -> Option<Tool>
{
    let cc = find_cc_for(None, Dialect::of(host_abi())).ok();
    do_if!(cc.is_none(), eprintln!("the C lib tests need a C compiler"));
    cc
}

/// The OS libs the runtime of the host needs.
///
/// # Returns
///
/// The flags.
fn os_libs() -> Vec<&'static str>
{
    let libs = runtime_lib(host_abi()).map(|r| r.native_libs().collect::<Vec<_>>());
    libs.unwrap_or_default()
}

/// Link a C program of the inputs with static libs of a folder, in the form of
/// the toolchain of the host, and run it: GNU flags, or those of MSVC's `cl`,
/// with the options of the linker after `/link`.
///
/// # Arguments
///
/// * `cc` - The C compiler.
/// * `dir` - The folder of the libs and their headers.
/// * `source` - The C file of the inputs.
/// * `libs` - The names of the libs.
///
/// # Returns
///
/// What the program printed.
fn run_c_program(cc: &Tool, dir: &Path, source: &str, libs: &[&str]) -> String
{
    let archives: Vec<PathBuf> =
        libs.iter().map(|l| dir.join(static_file(l))).collect();
    run_c_program_with(cc, dir, source, &archives)
}

/// Build a C program of the inputs with lib files of a folder, and run it: a
/// shared lib among them is found in the folder at run time.
///
/// # Arguments
///
/// * `cc` - The C compiler.
/// * `dir` - The folder of the libs and their headers.
/// * `source` - The C file of the inputs.
/// * `files` - The lib files, in link order.
///
/// # Returns
///
/// What the program printed.
fn run_c_program_with(cc: &Tool, dir: &Path, source: &str, files: &[PathBuf])
-> String
{
    let stem = source.trim_end_matches(".c");
    let exe = dir.join(format!("{stem}{}", std::env::consts::EXE_SUFFIX));
    let archives = files.iter();
    let mut cmd = cc.command();
    cmd.current_dir(dir);
    if Dialect::of(host_abi()) == Dialect::Gnu
    {
        cmd.args(["-std=c11", "-I"]).arg(dir).arg(c_inputs().join(source));
        cmd.args(archives).args(os_libs()).arg("-lm").arg("-o").arg(&exe);
        // A DLL beside the program needs no run path.
        do_if!(!cfg!(windows), _ = cmd.arg(format!("-Wl,-rpath,{}", dir.display())));
        ran(&mut cmd, &format!("the link of {source}"));
        return ran(&mut Command::new(&exe), source);
    }
    let os = os_libs();
    let (options, files): (Vec<&str>, Vec<&str>) =
        os.iter().partition(|l| l.starts_with('/'));
    let mut named = std::ffi::OsString::from("/Fe");
    named.push(&exe);
    cmd.args(["/nologo", "/std:c11", "/I"]).arg(dir).arg(c_inputs().join(source));
    cmd.args(archives).args(files).arg(named).arg("/link").args(options);
    ran(&mut cmd, &format!("the link of {source}"));
    ran(&mut Command::new(&exe), source)
}

/// Build the Rust driver with the static lib in a folder, and run it.
///
/// # Arguments
///
/// * `dir` - The folder of the lib.
///
/// # Returns
///
/// What it printed.
fn run_rust_driver(dir: &Path) -> String
{
    let rustc = std::env::var_os("RUSTC").unwrap_or("rustc".into());
    let source =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/inputs/c_libs/driver.rs");
    let mut cmd = Command::new(rustc);
    // The static lib goes in a folder of its own: beside the shared lib, the
    // linker of macOS would take the shared one for `-l mathlib`.
    let alone = dir.join("static");
    std::fs::create_dir_all(&alone).unwrap();
    let file = static_file("mathlib");
    std::fs::copy(dir.join(&file), alone.join(&file)).unwrap();
    cmd.args(["--edition", "2024"]).arg(source).arg("-L").arg(&alone);
    cmd.args(["-l", "static=mathlib"]);
    let flag = |f: &&str| match f.strip_prefix("-l")
    {
        Some(name) => ["-l".to_string(), name.to_string()],
        None => ["-C".to_string(), format!("link-arg={f}")],
    };
    cmd.args(os_libs().iter().flat_map(flag));
    let exe = dir.join(format!("rust_driver{}", std::env::consts::EXE_SUFFIX));
    cmd.arg("-o").arg(&exe);
    ran(&mut cmd, "the build of the Rust driver");
    ran(&mut Command::new(&exe), "the Rust driver")
}

#[test]
fn c_and_rust_call_a_zaka_lib_of_each_backend()
{
    let Some(cc) = host_cc()
    else
    {
        return;
    };
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        build_lib(dir.path(), backend);
        let from_c = run_c_program(&cc, dir.path(), "driver.c", &["mathlib"]);
        assert_eq!(from_c, FROM_C, "the {backend} lib from C");
        let from_rust = run_rust_driver(dir.path());
        assert_eq!(from_rust, FROM_RUST, "the {backend} lib from Rust");
    }
}

#[test]
fn two_zaka_libs_link_into_one_c_program()
{
    let Some(cc) = host_cc()
    else
    {
        return;
    };
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        build_named(dir, backend, "mathlib", &[]);
        build_named(dir, backend, "twicelib", &[]);
        let printed = run_c_program(&cc, dir, "two_libs.c", &["mathlib", "twicelib"]);
        assert_eq!(printed, TWO_LIBS, "two libs of the {backend} backend");
    }
}

/// What the C program that links two libs with a heap cap each prints.
const HEAP_LIBS: &str = "\
a 0 65536
b 0 65536
a again 1 out_of_mem
";

#[test]
fn each_lib_counts_its_heap_under_its_own_cap()
{
    let Some(cc) = host_cc()
    else
    {
        return;
    };
    let template = std::fs::read_to_string(c_inputs().join("heaplib.zaka")).unwrap();
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        for name in ["heapa", "heapb"]
        {
            let source = template.replace("fill_NAME", &format!("fill_{}", &name[4..]));
            std::fs::write(dir.join(format!("{name}.zaka")), source).unwrap();
            build_named(dir, backend, name, &["--max-heap", "800000"]);
        }
        let printed = run_c_program(&cc, dir, "heap_libs.c", &["heapa", "heapb"]);
        assert_eq!(printed, HEAP_LIBS, "two capped libs of the {backend} backend");
    }
}

/// The triple of the host, as rustc names it.
///
/// # Returns
///
/// The triple.
fn host_triple() -> String
{
    let rustc = std::env::var_os("RUSTC").unwrap_or("rustc".into());
    let told = ran(Command::new(rustc).arg("-vV"), "rustc -vV");
    let host = told.lines().find_map(|l| l.strip_prefix("host: "));
    host.expect("rustc names its host").trim().to_string()
}

/// A runtime lib built from the sources of the one `zakac` carries as another
/// build of `zakac` builds it: with other private names, through its metadata,
/// and with a salt, names of another ABI. Built once into
/// `target/zaka-salted-runtime/<metadata>`, then reused, and put with its
/// `native-libs.txt` into a folder of the same name.
///
/// # Arguments
///
/// * `dir` - The folder.
/// * `salt` - The salt, or `None` for the ABI of the runtime `zakac` carries.
/// * `metadata` - The metadata of each crate of the lib.
///
/// # Returns
///
/// The lib.
fn salted_runtime(dir: &Path, salt: Option<&str>, metadata: &str) -> PathBuf
{
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target = root.join("target/zaka-salted-runtime").join(metadata);
    let triple = host_triple();
    let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or("cargo".into()));
    cmd.current_dir(&root).env_remove("ZAKA_RUNTIME_SALT");
    do_if!(let Some(salt) = salt, _ = cmd.env("ZAKA_RUNTIME_SALT", salt));
    // Rust derives the private names of each crate from its metadata, as the
    // build of `zakac` sets it for its own runtime.
    cmd.env("RUSTFLAGS", format!("-C metadata={metadata}"));
    cmd.args(["rustc", "-p", "zaka_runtime", "--lib", "--crate-type", "staticlib"]);
    cmd.args(["--profile", "zaka-runtime", "--target", &triple, "--target-dir"]);
    cmd.arg(&target).args(["--", "--print", "native-static-libs"]);
    // The flags of the outer build are not the lib's.
    let outer = |name: &String| name.starts_with("CARGO_") && name != "CARGO_HOME";
    let names = std::env::vars().map(|(name, _)| name).filter(outer);
    names.for_each(|name| _ = cmd.env_remove(name));
    do_if!(triple.contains("apple"), _ = cmd.env("MACOSX_DEPLOYMENT_TARGET", "11.0"));
    let out = cmd.output().unwrap();
    let told = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "the salted runtime did not build:\n{told}");
    let line = told.lines().find_map(|l| l.split("native-static-libs: ").nth(1));
    let libs: String =
        line.unwrap_or("").split_whitespace().map(|f| format!("{f}\n")).collect();
    let salted = dir.join(metadata);
    std::fs::create_dir_all(&salted).unwrap();
    std::fs::write(salted.join("native-libs.txt"), libs).unwrap();
    let file =
        tern!(triple.ends_with("-msvc"), "zaka_runtime.lib", "libzaka_runtime.a");
    let lib = salted.join(file);
    std::fs::copy(target.join(&triple).join("zaka-runtime").join(file), &lib).unwrap();
    lib
}

/// The prefix of the runtime names a static lib of a folder links with.
///
/// # Arguments
///
/// * `dir` - The folder.
/// * `name` - The name of the lib.
///
/// # Returns
///
/// The prefix.
fn runtime_of(dir: &Path, name: &str) -> String
{
    let octets = std::fs::read(dir.join(static_file(name))).unwrap();
    prefix_in(&octets).expect("the lib holds the runtime")
}

#[test]
fn libs_of_two_runtime_builds_link_into_one_program()
{
    let Some(cc) = host_cc()
    else
    {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let salted = salted_runtime(dir, Some("a second build"), "zk-rt-a-second-build");
    let salted = salted.to_string_lossy().into_owned();
    for backend in ["c", "native"]
    {
        build_named(dir, backend, "mathlib", &[]);
        build_named(dir, backend, "twicelib", &["--runtime-lib", &salted]);
        let (math, twice) = (runtime_of(dir, "mathlib"), runtime_of(dir, "twicelib"));
        assert_ne!(math, twice, "two builds of the runtime name their functions apart");
        let printed = run_c_program(&cc, dir, "two_libs.c", &["mathlib", "twicelib"]);
        assert_eq!(printed, TWO_LIBS, "two runtimes with the {backend} backend");
    }
}

#[test]
fn libs_of_two_builds_of_one_abi_share_one_runtime()
{
    let Some(cc) = host_cc()
    else
    {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let other = salted_runtime(dir, None, "zk-rt-other-internals");
    let other = other.to_string_lossy().into_owned();
    for backend in ["c", "native"]
    {
        build_named(dir, backend, "mathlib", &[]);
        build_named(dir, backend, "twicelib", &["--runtime-lib", &other]);
        let (math, twice) = (runtime_of(dir, "mathlib"), runtime_of(dir, "twicelib"));
        assert_eq!(math, twice, "two builds of one ABI name their functions alike");
        let printed = run_c_program(&cc, dir, "two_libs.c", &["mathlib", "twicelib"]);
        assert_eq!(printed, TWO_LIBS, "one runtime with the {backend} backend");
    }
}

/// The file of the shared lib of a lib, as the host names it.
///
/// # Arguments
///
/// * `name` - The name of the lib.
///
/// # Returns
///
/// The file name.
fn shared_file(name: &str) -> String
{
    match std::env::consts::OS
    {
        "macos" => format!("lib{name}.dylib"),
        "windows" => format!("{name}.dll"),
        _ => format!("lib{name}.so"),
    }
}

/// The file a program links to reach the shared runtime of the libs of a
/// folder: the shared runtime, or its import lib for MSVC.
///
/// # Arguments
///
/// * `dir` - The folder.
///
/// # Returns
///
/// The file.
fn shared_runtime_in(dir: &Path) -> PathBuf
{
    let file = shared_runtime_file(&dir.join(shared_file("mathlib")));
    let msvc = Dialect::of(host_abi()) == Dialect::Msvc;
    dir.join(tern!(msvc, format!("{file}.lib"), file))
}

#[test]
fn libs_with_a_shared_runtime_link_into_one_program()
{
    let Some(cc) = host_cc()
    else
    {
        return;
    };
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        build_named(dir, backend, "mathlib", &["--runtime", "shared"]);
        build_named(dir, backend, "twicelib", &["--runtime", "shared"]);
        let runtime = shared_runtime_in(dir);
        assert!(runtime.is_file(), "the shared runtime with the {backend} backend");
        let statics = ["mathlib", "twicelib"].map(|l| dir.join(static_file(l)));
        let files: Vec<PathBuf> =
            statics.into_iter().chain([runtime.clone()]).collect();
        let printed = run_c_program_with(&cc, dir, "two_libs.c", &files);
        assert_eq!(printed, TWO_LIBS, "static libs with the {backend} backend");
        // Shared libs that link the shared runtime: an import lib of MSVC
        // stands for a DLL.
        let shared = |l: &str| {
            let file = dir.join(shared_file(l));
            let msvc = Dialect::of(host_abi()) == Dialect::Msvc;
            tern!(msvc, file.with_extension("dll.lib"), file)
        };
        let files = [shared("mathlib"), shared("twicelib"), runtime];
        let printed = run_c_program_with(&cc, dir, "two_libs.c", &files);
        assert_eq!(printed, TWO_LIBS, "shared libs with the {backend} backend");
    }
}

#[test]
fn libs_with_a_separate_runtime_link_it_once()
{
    let Some(cc) = host_cc()
    else
    {
        return;
    };
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        build_named(dir, backend, "mathlib", &["--runtime", "separate"]);
        build_named(dir, backend, "twicelib", &["--runtime", "separate"]);
        let runtime = dir.join(separate_runtime_file(host_abi()));
        assert!(runtime.is_file(), "the separate runtime with the {backend} backend");
        let math = std::fs::metadata(dir.join(static_file("mathlib"))).unwrap().len();
        let whole = std::fs::metadata(&runtime).unwrap().len();
        assert!(math < whole, "the static lib holds its program alone");
        let statics = ["mathlib", "twicelib"].map(|l| dir.join(static_file(l)));
        let files: Vec<PathBuf> = statics.into_iter().chain([runtime]).collect();
        let printed = run_c_program_with(&cc, dir, "two_libs.c", &files);
        assert_eq!(printed, TWO_LIBS, "a separate runtime with the {backend} backend");
        let gnu = Dialect::of(host_abi()) == Dialect::Gnu;
        do_if!(
            gnu,
            assert!(dir.join("zaka-mathlib.pc").is_file(), "the pkg-config file")
        );
    }
}

/// With the libffi of the host, a separate runtime carries no libffi of its
/// own: its pkg-config file and the comment of the lib's header name `-lffi`,
/// and a program that links it with the host's libffi runs.
#[test]
fn a_separate_runtime_with_the_host_libffi_names_it()
{
    let gnu = Dialect::of(host_abi()) == Dialect::Gnu;
    let Some(cc) = host_cc().filter(|_| gnu)
    else
    {
        return;
    };
    // The link list of `os_libs` is then the one of the host's libffi.
    if zakac_codegen_target_c::driver::take_host_ffi().is_err()
    {
        eprintln!("this zakac carries no runtime lib for --libffi host");
        return;
    }
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let flags = ["--runtime", "separate", "--libffi", "host"];
        build_named(dir, backend, "mathlib", &flags);
        let pc = std::fs::read_to_string(dir.join("zaka-mathlib.pc")).unwrap();
        assert!(pc.contains("-lffi"), "{backend}: {pc}");
        let header = std::fs::read_to_string(dir.join("mathlib.h")).unwrap();
        assert!(header.contains("-lffi"), "{backend}: {header}");
        let runtime = dir.join(separate_runtime_file(host_abi()));
        let files = [dir.join(static_file("mathlib")), runtime];
        let printed = run_c_program_with(&cc, dir, "driver.c", &files);
        assert_eq!(printed, FROM_C, "the {backend} lib with the host's libffi");
    }
}

#[test]
fn a_runtime_mode_needs_a_lib()
{
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(c_inputs().join("mathlib.zaka"), dir.path().join("mathlib.zaka"))
        .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zakac"));
    cmd.current_dir(dir.path()).env("ZAKAC_NO_CONFIG", "1");
    cmd.args(["build", "--backend", "c", "--runtime", "shared", "mathlib.zaka"]);
    let out = cmd.output().unwrap();
    let told = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{told}");
    assert!(told.contains("--runtime shared"), "{told}");
}

/// What the C program that calls threadlib.zaka prints.
#[cfg(unix)]
const THREAD_CALLS: &str = "\
thread 0 1
thread 0 20
fail 0 2
trap zero_divisor in ပျက်
after -1
reset 0 1
";

/// Run a program, and fail when it runs past a deadline: a lib that keeps
/// its lock while it waits in C would hang.
///
/// # Arguments
///
/// * `exe` - The program.
///
/// # Returns
///
/// What it printed.
#[cfg(unix)]
fn ran_in_time(exe: &Path) -> String
{
    use std::time::Duration;
    use std::time::Instant;

    let mut child =
        Command::new(exe).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none()
    {
        do_if!(Instant::now() > deadline, {
            _ = child.kill();
            panic!("{} ran past its deadline", exe.display());
        });
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{} failed", exe.display());
    String::from_utf8(out.stdout).unwrap()
}

#[cfg(unix)]
#[test]
fn a_call_that_waits_in_c_lets_another_thread_into_the_lib()
{
    let Some(cc) = host_cc()
    else
    {
        return;
    };
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        build_named(dir, backend, "threadlib", &["--allow-ffi"]);
        let exe = dir.join("thread_calls");
        let mut cmd = cc.command();
        cmd.args(["-std=c11", "-I"]).arg(dir).arg(c_inputs().join("thread_calls.c"));
        cmd.arg(dir.join(static_file("threadlib")))
            .args(os_libs())
            .args(["-lm", "-pthread"]);
        ran(cmd.arg("-o").arg(&exe), "the link of thread_calls.c");
        assert_eq!(
            ran_in_time(&exe),
            THREAD_CALLS,
            "threads with the {backend} backend"
        );
    }
}

/// What the C program that calls isolatedlib.zaka prints: each of four
/// threads counts from the start value to 1100 on globals of its own, and the
/// main thread keeps its own count.
#[cfg(unix)]
const ISOLATED_CALLS: &str = "\
thread 1100
thread 1100
thread 1100
thread 1100
main 110
";

#[cfg(unix)]
#[test]
fn isolated_threads_each_hold_globals_of_their_own()
{
    let Some(cc) = host_cc()
    else
    {
        return;
    };
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        build_named(dir, backend, "isolatedlib", &["--threads", "isolated"]);
        let exe = dir.join("isolated_calls");
        let mut cmd = cc.command();
        cmd.args(["-std=c11", "-I"]).arg(dir).arg(c_inputs().join("isolated_calls.c"));
        cmd.arg(dir.join(static_file("isolatedlib")))
            .args(os_libs())
            .args(["-lm", "-pthread"]);
        ran(cmd.arg("-o").arg(&exe), "the link of isolated_calls.c");
        let printed = ran_in_time(&exe);
        assert_eq!(
            printed, ISOLATED_CALLS,
            "isolated threads with the {backend} backend"
        );
    }
}

#[test]
fn isolated_threads_need_a_lib()
{
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(c_inputs().join("mathlib.zaka"), dir.path().join("mathlib.zaka"))
        .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zakac"));
    cmd.current_dir(dir.path()).env("ZAKAC_NO_CONFIG", "1");
    cmd.args(["build", "--backend", "c", "--threads", "isolated", "mathlib.zaka"]);
    let out = cmd.output().unwrap();
    let told = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{told}");
    assert!(told.contains("--threads isolated"), "{told}");
}

/// What the C program that calls freelib.zaka prints.
#[cfg(unix)]
const FREE_CALLS: &str = "\
wrong 0
fail trap zero_divisor
after 0 2
count 0 401
";

#[cfg(unix)]
#[test]
fn exports_that_reach_no_global_run_on_threads_at_once()
{
    let Some(cc) = host_cc()
    else
    {
        return;
    };
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        build_named(dir, backend, "freelib", &[]);
        let exe = dir.join("free_calls");
        let mut cmd = cc.command();
        cmd.args(["-std=c11", "-I"]).arg(dir).arg(c_inputs().join("free_calls.c"));
        cmd.arg(dir.join(static_file("freelib")))
            .args(os_libs())
            .args(["-lm", "-pthread"]);
        ran(cmd.arg("-o").arg(&exe), "the link of free_calls.c");
        let printed = ran_in_time(&exe);
        assert_eq!(printed, FREE_CALLS, "free calls with the {backend} backend");
    }
}

#[cfg(unix)]
#[test]
fn calls_of_two_libs_under_their_locks_run_at_once()
{
    let Some(cc) = host_cc()
    else
    {
        return;
    };
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        build_named(dir, backend, "spinlib", &[]);
        build_named(dir, backend, "flaglib", &[]);
        let exe = dir.join("lib_locks");
        let mut cmd = cc.command();
        cmd.args(["-std=c11", "-I"]).arg(dir).arg(c_inputs().join("lib_locks.c"));
        cmd.arg(dir.join(static_file("spinlib")))
            .arg(dir.join(static_file("flaglib")))
            .args(os_libs())
            .args(["-lm", "-pthread"]);
        ran(cmd.arg("-o").arg(&exe), "the link of lib_locks.c");
        let printed = ran_in_time(&exe);
        assert_eq!(printed, "seen 1 set 0 1\n", "two locks with the {backend} backend");
    }
}

/// The folder of the programs of these tests that call C.
///
/// # Returns
///
/// The folder.
fn program_inputs() -> PathBuf
{
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/inputs/c_libs")
}

/// Build a program of [`program_inputs`] into an executable, run it, and
/// give back its status, its output and its errors. The file the threads of
/// C come from, `threads.zaka`, goes beside it. A run past 30 seconds fails.
///
/// # Arguments
///
/// * `dir` - The folder to build in.
/// * `backend` - The backend.
/// * `name` - The name of the program, with no `.zaka`.
///
/// # Returns
///
/// Whether it ended well, what it printed, and its errors.
fn built_and_ran(dir: &Path, backend: &str, name: &str) -> (bool, String, String)
{
    let file = format!("{name}.zaka");
    for f in [file.as_str(), "threads.zaka"]
    {
        std::fs::copy(program_inputs().join(f), dir.join(f)).unwrap();
    }
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zakac"));
    cmd.current_dir(dir).env("ZAKAC_NO_CONFIG", "1");
    cmd.args(["build", "--backend", backend, "--allow-ffi", "-o", name, &file]);
    ran(&mut cmd, "the build of a program");
    let exe = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let out = within_deadline(Command::new(exe), name);
    let text = |o: &[u8]| String::from_utf8_lossy(o).replace("\r\n", "\n");
    (out.status.success(), text(&out.stdout), text(&out.stderr))
}

/// Run a program and wait for it, at most 30 seconds.
///
/// # Arguments
///
/// * `cmd` - The command.
/// * `name` - The name of the program, for the failure.
///
/// # Returns
///
/// What it gave back.
///
/// # Panics
///
/// When it runs past the deadline, which ends it first.
fn within_deadline(mut cmd: Command, name: &str) -> std::process::Output
{
    use std::process::Stdio;
    let piped = cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = piped.spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while child.try_wait().unwrap().is_none()
    {
        if std::time::Instant::now() > deadline
        {
            let _ = child.kill();
            panic!("{name} ran past 30 seconds");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn c_calls_a_function_that_uses_no_global_from_a_thread_of_its_own()
{
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let (ok, printed, _) = built_and_ran(dir.path(), backend, "c_thread");
        assert!(ok, "the program ends well with the {backend} backend");
        assert_eq!(printed, "၁၀\nပြီး\n", "C threads with the {backend} backend");
    }
}

#[test]
fn a_call_from_a_c_thread_of_a_function_that_uses_a_global_ends_the_run()
{
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let (ok, _, errors) = built_and_ran(dir.path(), backend, "c_thread_global");
        assert!(!ok, "the run ends with the {backend} backend");
        assert!(errors.contains("uses a mutable global"), "{backend}: {errors}");
    }
}

#[test]
fn c_calls_a_closure_of_copied_captures_from_a_thread_of_its_own()
{
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let (ok, printed, _) = built_and_ran(dir.path(), backend, "c_thread_closure");
        assert!(ok, "the program ends well with the {backend} backend");
        assert_eq!(printed, "၄၂\nzaka\nပြီး\n", "a closure with the {backend} backend");
    }
}

#[test]
fn c_threads_and_the_main_thread_share_a_locked_object_through_a_closure()
{
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let (ok, printed, errors) =
            built_and_ran(dir.path(), backend, "c_thread_locked");
        assert!(ok, "the program ends well with the {backend} backend: {errors}");
        // Each of the five threads adds 1000 under the lock, and none passes
        // a lock another holds.
        assert_eq!(printed, "၅၀၀၀\n", "a locked object with the {backend} backend");
    }
}

#[test]
fn a_wait_stops_as_a_deadlock_once_the_thread_of_c_that_could_act_leaves()
{
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let (ok, printed, errors) =
            built_and_ran(dir.path(), backend, "c_thread_deadlock");
        assert!(!ok, "the run stops with the {backend} backend");
        assert_eq!(printed, "", "{backend}: no value came");
        assert!(errors.contains("none can go on"), "{backend}: {errors}");
    }
}

#[test]
fn a_call_from_a_c_thread_of_a_closure_whose_capture_is_written_ends_the_run()
{
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let name = "c_thread_closure_written";
        let (ok, _, errors) = built_and_ran(dir.path(), backend, name);
        assert!(!ok, "the run ends with the {backend} backend");
        assert!(
            errors.contains("a variable a statement writes"),
            "{backend}: {errors}"
        );
    }
}

/// Build a program of [`program_inputs`] with run-time checks and run it.
///
/// # Arguments
///
/// * `dir` - The folder to build in.
/// * `backend` - The backend.
/// * `checks` - The value of `--checks`.
///
/// # Returns
///
/// What the run wrote to its standard error.
#[cfg(unix)]
fn zero_step_errors(dir: &Path, backend: &str, checks: &str) -> String
{
    let file = "par_zero_step.zaka";
    std::fs::copy(program_inputs().join(file), dir.join(file)).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zakac"));
    cmd.current_dir(dir).env("ZAKAC_NO_CONFIG", "1");
    cmd.args(["build", "--backend", backend, "--checks", checks, "-o", "zero", file]);
    ran(&mut cmd, "the build of a program");
    let out = Command::new(dir.join("zero")).output().unwrap();
    assert!(!out.status.success(), "a step of zero stops with {checks}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[cfg(unix)]
#[test]
fn the_step_check_of_a_parallel_loop_follows_the_checks_flag()
{
    for backend in ["c", "native"]
    {
        let dir = tempfile::tempdir().unwrap();
        let on = zero_step_errors(dir.path(), backend, "default");
        assert!(on.contains("step is not positive"), "{backend}: {on}");
        // With the step check off, the count of rounds divides by the step.
        let off = zero_step_errors(dir.path(), backend, "default,-step");
        assert!(off.contains("zero as divisor"), "{backend}: {off}");
    }
}
