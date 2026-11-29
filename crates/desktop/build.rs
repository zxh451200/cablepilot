fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=assets/cablepilot.ico");
    println!("cargo:rerun-if-changed=assets/cablepilot.rc");

    #[cfg(target_os = "windows")]
    embed_windows_resources();
}

#[cfg(target_os = "windows")]
fn embed_windows_resources() {
    use std::ffi::OsString;

    let version = std::env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION is missing");
    let mut parts = version.split('.');
    let major = parts.next().expect("missing major version");
    let minor = parts.next().expect("missing minor version");
    let patch = parts.next().expect("missing patch version");

    let parameters = [
        OsString::from(format!("CABLEPILOT_VERSION={major},{minor},{patch},0")),
        OsString::from(format!("CABLEPILOT_VERSION_STRING=\"{version}\"")),
    ];

    embed_resource::compile("assets/cablepilot.rc", parameters)
        .manifest_optional()
        .expect("failed to compile CablePilot Windows resources");
}
