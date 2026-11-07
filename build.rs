fn main() {
    cxx_build::bridge("src/ffi.rs")
        .std("c++17")
        .include("cxx/include")
        .compile("vac-lp-cxx");

    println!("cargo:rerun-if-changed=src/ffi.rs");
    println!("cargo:rerun-if-env-changed=HIGHS_LIB_DIR");
    if std::env::var_os("CARGO_FEATURE_HIGHS").is_some() {
        let dir = std::env::var("HIGHS_LIB_DIR")
            .expect("feature `highs` needs HIGHS_LIB_DIR, the directory holding libhighs.a");
        println!("cargo:rustc-link-search=native={dir}");
        println!("cargo:rustc-link-lib=static=highs");
        // A static build (crt-static, for nodes with another glibc) needs
        // the C++ library static too.
        let crt_static = std::env::var("CARGO_CFG_TARGET_FEATURE")
            .is_ok_and(|f| f.split(',').any(|f| f == "crt-static"));
        if crt_static {
            let out = std::process::Command::new(std::env::var("CXX").unwrap_or("g++".into()))
                .arg("-print-file-name=libstdc++.a")
                .output()
                .expect("the C++ compiler, to find libstdc++.a");
            let path = std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
            if let Some(dir) = path.parent() {
                println!("cargo:rustc-link-search=native={}", dir.display());
            }
            println!("cargo:rustc-link-lib=static=stdc++");
        } else {
            println!("cargo:rustc-link-lib=dylib=stdc++");
        }
    }
    println!("cargo:rerun-if-changed=cxx/include/vac-lp/proof_tracer.h");
    println!("cargo:rerun-if-changed=cxx/src/test.cc");
    println!("cargo:rerun-if-changed=cxx/src/driver.cc");
    println!("cargo:rerun-if-changed=cxx/src/api_driver.cc");
}
