fn main() {
    println!("cargo:rustc-link-arg=-nostartfiles");
    // esp-hal's linker scripts; linkall.x must come last.
    println!("cargo:rustc-link-arg=-Tlinkall.x");
    println!("cargo:rerun-if-env-changed=DASHBOARD_VERSION");
}
