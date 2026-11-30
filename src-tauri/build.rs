fn main() {
    // TaskDialogIndirect (rfd, through the dialog plugin) exists only in
    // comctl32 6, which the app's manifest asks for. Some Windows installs
    // still hand out version 5, and the static import then stops the app
    // before it starts ("entry point not found"). Loaded on first use, it
    // can only fail if a task dialog is shown, and the app never shows one
    // (the plugin is used for the folder picker alone).
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:comctl32.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
    tauri_build::build()
}
