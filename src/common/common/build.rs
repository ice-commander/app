use std::{env, fs};

fn main() {
    let package = "../../../package.json";
    println!("cargo:rerun-if-changed={package}");
    let text = fs::read_to_string(package).unwrap_or_else(|e| panic!("{package}: {e}"));
    let json: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{package}: {e}"));
    let version = json["version"]
        .as_str()
        .unwrap_or_else(|| panic!("{package}: no version"));
    println!("cargo:rustc-env=IC_APP_VERSION={version}");

    for (name, default) in [("IC_APP_TYPE", "gui"), ("IC_BUILD_TYPE", "zst")] {
        println!("cargo:rerun-if-env-changed={name}");
        println!("cargo:rustc-env={name}={}", env::var(name).as_deref().unwrap_or(default));
    }
}
