// Gives both programs a Windows manifest (modern button style, sharp text on high-DPI screens).
fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_manifest::embed_manifest(embed_manifest::new_manifest("PlayFromOutside")).expect("manifest");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
