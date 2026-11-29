fn main() {
    // Tell the runner how it was built, so every CSV row records it.
    let build = if native_cpu() { "native" } else { "generic" };
    println!("cargo:rustc-env=BENCH_BUILD={build}");

    #[cfg(feature = "cpp")]
    build_cpp();
}

/// Whether the Rust code is being compiled with `-C target-cpu=native`.
fn native_cpu() -> bool {
    std::env::var("CARGO_ENCODED_RUSTFLAGS")
        .unwrap_or_default()
        .split('\x1f')
        .any(|flag| flag.contains("target-cpu=native"))
}

/// Compiles the C++ shim. Uses `-march=native` (or `-mcpu=native` on aarch64)
/// exactly when the Rust code is built with `-C target-cpu=native`, so both
/// sides get the same treatment.
#[cfg(feature = "cpp")]
fn build_cpp() {
    use std::path::Path;

    let include = Path::new("third_party/ips4o/include");
    if !include.join("ips4o.hpp").exists() {
        panic!("C++ IPS4o not found; run `git submodule update --init`");
    }

    let native = native_cpu();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .file("cpp/shim.cpp")
        .include(include)
        .define("NDEBUG", None)
        // IPS4o gates its parallel code on `_REENTRANT`; Apple Clang does not
        // define it under `-pthread`, so set it explicitly everywhere.
        .define("_REENTRANT", None)
        .flag("-pthread")
        .opt_level(3)
        .warnings(false);
    if native {
        if target_arch == "aarch64" {
            // Both Apple Clang and GCC accept `-mcpu=native` on ARM64
            // (Apple Clang rejects `-march=native`).
            build.flag("-mcpu=native");
        } else {
            build.flag("-march=native");
        }
    }

    let macos_tbb = if target_os == "macos" {
        find_macos_tbb()
    } else {
        None
    };
    if let Some(ref prefix) = macos_tbb {
        build.include(prefix.join("include"));
    }

    build.compile("ips4o_shim");

    if let Some(prefix) = macos_tbb {
        let lib_dir = prefix.join("lib");
        println!("cargo:rustc-link-search=native={}", lib_dir.display());
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
    }

    // The parallel C++ IPS4o uses TBB's concurrent queue and C++ threads.
    println!("cargo:rustc-link-lib=tbb");
    println!("cargo:rustc-link-lib=pthread");
    if target_os == "linux" {
        // GCC/libstdc++ needs libatomic for wide (128-bit) atomics in C++ IPS4o;
        // macOS/Apple Clang has no separate libatomic.
        println!("cargo:rustc-link-lib=atomic");
    }

    println!("cargo:rerun-if-changed=cpp/shim.cpp");
    println!("cargo:rerun-if-changed=third_party/ips4o/include");
}

#[cfg(feature = "cpp")]
fn find_macos_tbb() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    use std::process::Command;

    println!("cargo:rerun-if-env-changed=TBB_PREFIX");
    if let Ok(prefix) = std::env::var("TBB_PREFIX") {
        if !prefix.is_empty() {
            return Some(PathBuf::from(prefix));
        }
    }
    if let Ok(out) = Command::new("brew").args(["--prefix", "tbb"]).output() {
        if out.status.success() {
            let prefix = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !prefix.is_empty() {
                return Some(PathBuf::from(prefix));
            }
        }
    }
    ["/opt/homebrew/opt/tbb", "/usr/local/opt/tbb"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.join("include").is_dir())
}
