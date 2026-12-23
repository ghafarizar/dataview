//! Puts the icon into the Windows program.

fn main() {
    println!("cargo:rerun-if-changed=assets/logo.rc");
    println!("cargo:rerun-if-changed=assets/logo.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows") {
        embed_resource::compile("assets/logo.rc", embed_resource::NONE).manifest_required().unwrap();
    }
}
