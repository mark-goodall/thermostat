use std::{env, fs, path::PathBuf};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    // bootloader.x is the ESP32's layout, bootloader-esp32s3.x the ESP32-S3's.
    let script = if env::var_os("CARGO_FEATURE_ESP32S3").is_some() {
        "bootloader-esp32s3.x"
    } else {
        "bootloader.x"
    };
    fs::copy(script, out.join("bootloader.x")).unwrap();
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rerun-if-changed=bootloader.x");
    println!("cargo:rerun-if-changed=bootloader-esp32s3.x");
    println!("cargo:rustc-link-arg-bins=-nostartfiles");
    println!("cargo:rustc-link-arg-bins=-Tbootloader.x");
    println!("cargo:rerun-if-env-changed=THERMOSTAT_FLASH_SIZE");
}
