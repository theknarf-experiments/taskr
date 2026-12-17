//! Builds the bundled clingo 5.8.2 (`clingo/`) with CMake and links it statically.
//!
//! Cricket's changes to the upstream clingo-sys 0.7.2 build script (see VENDORED.md):
//! - always a static Release build of the bundled sources (no `CLINGO_LIBRARY_PATH` mode);
//! - `CMAKE_DISABLE_FIND_PACKAGE_{BISON,RE2C}=ON`, so a host bison/re2c never regenerates the
//!   checked-in parsers (the same flags the clingo-wasm build uses, so both parse identically);
//! - `CMAKE_POLICY_VERSION_MINIMUM=3.5`, so bundled third-party CMake files keep configuring on
//!   CMake 4;
//! - `c++` is linked on every Apple target (iOS, tvOS and visionOS too, not only macOS);
//! - a CMake cache left in `OUT_DIR` by a different source tree, configuration, compiler, `cmake`
//!   binary or generator is wiped first. CMake otherwise keeps cached options and stale objects
//!   across a clingo upgrade, keeps building with whichever `cmake` configured it, and refuses a
//!   changed generator.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// CMake definitions. Part of the configuration hash, so changing one forces a clean configure.
const DEFINES: &[(&str, &str)] = &[
    ("CMAKE_DISABLE_FIND_PACKAGE_BISON", "ON"),
    ("CMAKE_DISABLE_FIND_PACKAGE_RE2C", "ON"),
    ("CMAKE_POLICY_VERSION_MINIMUM", "3.5"),
    ("CMAKE_INSTALL_LIBDIR", "lib"),
    ("CLINGO_BUILD_SHARED", "OFF"),
    ("CLINGO_BUILD_STATIC", "ON"),
    ("CLINGO_MANAGE_RPATH", "OFF"),
    ("CLINGO_BUILD_WITH_PYTHON", "OFF"),
    ("CLINGO_BUILD_WITH_LUA", "OFF"),
    ("CLINGO_INSTALL_LIB", "ON"),
    ("CLINGO_BUILD_APPS", "OFF"),
    ("CLINGO_BUILD_TESTS", "OFF"),
    ("CLINGO_BUILD_EXAMPLES", "OFF"),
    ("CLASP_BUILD_APP", "OFF"),
];

/// Static libraries installed by the build, in link order (dependents first).
const LIBS: &[&str] = &["clingo", "reify", "gringo", "clasp", "potassco"];

fn main() {
    if env::var_os("DOCS_RS").is_some() {
        return;
    }
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let source = manifest.join("clingo");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=clingo");

    let apple = env::var("CARGO_CFG_TARGET_VENDOR").as_deref() == Ok("apple");
    let (c_cfg, mut cxx_cfg) = if apple {
        (apple_cc("CC", "clang"), apple_cc("CXX", "clang++"))
    } else {
        (cc::Build::new(), cc::Build::new())
    };
    cxx_cfg.cpp(true);
    // The compilers, the `cmake` binary and the generator are part of the configuration: CMake
    // bakes them into its cache. `cmake` is found the way the `cmake` crate finds it.
    for var in ["CMAKE", "CMAKE_GENERATOR", "PATH"] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    let cmake = env::var_os("CMAKE").map_or_else(|| find_on_path("cmake"), PathBuf::from);
    let tools = [
        c_cfg.get_compiler().path().display().to_string(),
        cxx_cfg.get_compiler().path().display().to_string(),
        cmake.display().to_string(),
        env::var("CMAKE_GENERATOR").unwrap_or_default(),
    ];
    wipe_if_stale(&source, &out, &tools);

    let mut config = cmake::Config::new(&source);
    config.profile("Release");
    config.init_c_cfg(c_cfg);
    config.init_cxx_cfg(cxx_cfg);
    for (key, value) in DEFINES {
        config.define(key, value);
    }
    let dst = config.build();

    println!("cargo:rustc-link-search=native={}", dst.join("lib").display());
    for lib in LIBS {
        println!("cargo:rustc-link-lib=static={lib}");
    }
    if apple {
        println!("cargo:rustc-link-lib=dylib=c++");
    } else if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        println!("cargo:rustc-link-lib=dylib=stdc++");
    }
}

/// A `cc` configuration using Xcode's `clang` for Apple targets, unless the environment names a
/// compiler (`CC`, `CC_<target>`, `TARGET_CC`, likewise for `CXX`). A bare `clang` on `PATH` may
/// be another toolchain's (mise's emsdk ships one with no default target), which would build
/// the iOS libraries with the wrong compiler.
fn apple_cc(var: &str, tool: &str) -> cc::Build {
    let mut build = cc::Build::new();
    let target = env::var("TARGET").unwrap();
    let overridden = [
        format!("{var}_{target}"),
        format!("{var}_{}", target.replace('-', "_")),
        format!("TARGET_{var}"),
        var.to_string(),
    ]
    .iter()
    .any(|name| {
        println!("cargo:rerun-if-env-changed={name}");
        env::var_os(name).is_some()
    });
    if !overridden {
        let found = std::process::Command::new("xcrun")
            .args(["--find", tool])
            .output()
            .unwrap_or_else(|e| panic!("running xcrun --find {tool}: {e}"));
        assert!(found.status.success(), "xcrun --find {tool} failed");
        build.compiler(String::from_utf8(found.stdout).unwrap().trim());
    }
    build
}

/// The first `name` on `PATH`, or `name` itself when none is (CMake's own lookup then fails).
fn find_on_path(name: &str) -> PathBuf {
    env::var_os("PATH")
        .and_then(|path| {
            env::split_paths(&path)
                .map(|dir| dir.join(name))
                .find(|candidate| candidate.is_file())
        })
        .unwrap_or_else(|| PathBuf::from(name))
}

/// Removes CMake's cache, objects and install tree from `out` when the stamp written by the
/// previous build differs from the current source, tool and definition hash, then records the
/// new one.
fn wipe_if_stale(source: &Path, out: &Path, tools: &[String]) {
    let stamp_path = out.join("clingo-config.stamp");
    let stamp = format!("{:016x}", config_hash(source, tools));
    if fs::read_to_string(&stamp_path).ok().as_deref() == Some(stamp.as_str()) {
        return;
    }
    for dir in ["build", "lib", "lib64", "include", "share", "bin"] {
        let path = out.join(dir);
        if path.exists() {
            fs::remove_dir_all(&path)
                .unwrap_or_else(|e| panic!("removing stale {}: {e}", path.display()));
        }
    }
    fs::write(&stamp_path, stamp).expect("writing clingo-config.stamp");
}

/// FNV-1a over the tools, the CMake definitions and every source file (sorted relative path and
/// contents). Stable across Rust versions, unlike `DefaultHasher`.
fn config_hash(source: &Path, tools: &[String]) -> u64 {
    let mut hash = Fnv(0xcbf2_9ce4_8422_2325);
    for tool in tools {
        hash.write(tool.as_bytes());
        hash.write(b"\n");
    }
    for (key, value) in DEFINES {
        hash.write(key.as_bytes());
        hash.write(b"=");
        hash.write(value.as_bytes());
        hash.write(b"\n");
    }
    let mut files = Vec::new();
    collect_files(source, &mut files);
    files.sort();
    for file in files {
        hash.write(file.strip_prefix(source).unwrap().to_string_lossy().as_bytes());
        hash.write(b"\0");
        hash.write(&fs::read(&file).unwrap_or_else(|e| panic!("reading {}: {e}", file.display())));
    }
    hash.0
}

fn collect_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("reading {}: {e}", dir.display())) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_files(&path, files);
        } else {
            files.push(path);
        }
    }
}

struct Fnv(u64);

impl Fnv {
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}
