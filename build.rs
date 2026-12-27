fn main() {
    println!("cargo:rerun-if-changed=assets");
    glib_build_tools::compile_resources(
        &["assets"],
        "assets/resources.gresource.xml",
        "showtime-rust.gresource",
    );
}
