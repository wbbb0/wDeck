fn main() {
    println!("cargo:rerun-if-changed=ui");
    slint_build::compile("ui/deck.slint").unwrap();
}
