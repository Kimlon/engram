fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // In debug builds clap's generated command tree alone needs nearly 1 MiB.
    // Reserve 4 MiB for the MSVC executable's main stack without committing it up front.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg-bin=engram=/STACK:4194304");
    }
}
