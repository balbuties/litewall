fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg={}/litewall_res.o", dir);
    println!("cargo:rerun-if-changed=litewall_res.o");
}
