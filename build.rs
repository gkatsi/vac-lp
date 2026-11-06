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
        println!("cargo:rustc-link-lib=dylib=stdc++");
    }
    println!("cargo:rerun-if-changed=cxx/include/vac-lp/proof_tracer.h");
    println!("cargo:rerun-if-changed=cxx/src/test.cc");
    println!("cargo:rerun-if-changed=cxx/src/driver.cc");
    println!("cargo:rerun-if-changed=cxx/src/api_driver.cc");
}
