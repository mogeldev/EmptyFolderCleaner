fn main() {
    // Version info comes from Cargo.toml.
    winresource::WindowsResource::new()
        .set_manifest_file("app.manifest")
        .set("LegalCopyright", "Copyright (c) 2026 mogeldev")
        .compile()
        .expect("embedding resources failed");
}
