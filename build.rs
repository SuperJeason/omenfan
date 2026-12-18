fn main() {
    println!("cargo:rerun-if-changed=omenfan.rc");
    println!("cargo:rerun-if-changed=omenfan.ico");
    let _ = embed_resource::compile("omenfan.rc", embed_resource::NONE);
}
