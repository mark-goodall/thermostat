fn main() {
    // Fonts and images are pre-rendered for the software renderer, on the desktop too, so both builds
    // draw the same pixels and the firmware needs no font files.
    let config = slint_build::CompilerConfiguration::new()
        .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer);
    slint_build::compile_with_config("ui/dashboard.slint", config).expect("Slint build failed");
}
