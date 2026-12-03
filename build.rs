fn main() {
    println!("cargo:rustc-check-cfg=cfg(native_sampling)");
    println!("cargo:rerun-if-changed=src/runtime/native_samples.cpp");
    if std::env::var_os("CARGO_FEATURE_NATIVE_SAMPLING").is_some()
        && std::env::var("TARGET").as_deref() == Ok("x86_64-pc-windows-msvc")
    {
        cc::Build::new().cpp(true).flag("/std:c++17").file("src/runtime/native_samples.cpp").compile("native_samples");
        println!("cargo:rustc-cfg=native_sampling");
    }
}
