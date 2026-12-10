fn main() {
    let attributes = tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "setup",
            "choose",
            "force_move_hub_here",
            "check_for_update",
            "install_update",
        ]),
    );
    tauri_build::try_build(attributes).expect("failed to run tauri-build");
}
