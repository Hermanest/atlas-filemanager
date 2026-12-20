// Build script for the `atlas` package only. The library crates share
// winfsp-build.rs directly; this one adds the resources that belong to the
// atlas.exe binary itself.
#[path = "winfsp-build.rs"]
mod winfsp;

fn main() {
    winfsp::main();
    embed_windows_resources();
}

fn embed_windows_resources() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // gpui registers its window class with icon resource 1 of the running
    // module, so atlas.exe must carry the app icon under that id. The same
    // resource also gives the .exe its icon in Explorer.
    if let Err(err) = embed_resource::compile("packaging/windows/atlas.rc", embed_resource::NONE)
        .manifest_optional()
    {
        panic!("failed to embed Windows resources: {err}");
    }
}
