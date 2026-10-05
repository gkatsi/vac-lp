fn main() {
    cxx_build::bridge("src/ffi.rs")
        .std("c++17")
        .include("cxx/include")
        .compile("vac-lp-cxx");

    println!("cargo:rerun-if-changed=src/ffi.rs");
    println!("cargo:rerun-if-changed=cxx/include/vac-lp/proof_tracer.h");
    println!("cargo:rerun-if-changed=cxx/src/test.cc");
    println!("cargo:rerun-if-changed=cxx/src/driver.cc");
    println!("cargo:rerun-if-changed=cxx/src/api_driver.cc");
}
