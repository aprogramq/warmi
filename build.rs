fn main() {
    println!("cargo:rerun-if-changed=assets/warmi.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");

    embed_resource::compile("assets/warmi.rc", embed_resource::NONE)
        .manifest_optional()
        .expect("failed to embed the Warmi icon");
}
