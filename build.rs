fn main() {
    cxx_build::bridge("src/ffi.rs")
        .std("c++17")
        .compile("vac-lp-cxx");

    println!("cargo:rerun-if-changed=src/ffi.rs");
    println!("cargo:rerun-if-changed=cxx/src/test.cc");
    println!("cargo:rerun-if-changed=cxx/src/driver.cc");
    println!("cargo:rerun-if-changed=cxx/src/api_driver.cc");
}
