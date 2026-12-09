fn main() {
    println!("cargo::rustc-check-cfg=cfg(has_libopus)");
    println!("cargo:rerun-if-env-changed=ECHOPROTO_DISABLE_LIBOPUS");
    if std::env::var_os("ECHOPROTO_DISABLE_LIBOPUS").is_some() {
        return;
    }
    // Only link system libopus on native Linux builds (Android uses MediaCodec MIMETYPE_AUDIO_OPUS).
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" && pkg_config::Config::new().atleast_version("1.3").probe("opus").is_ok() {
        println!("cargo:rustc-cfg=has_libopus");
    }
}
