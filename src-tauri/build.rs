fn main() {
    println!("cargo:rustc-check-cfg=cfg(xxterm_private_port_forward_tests)");
    let tests_dir = std::path::Path::new("tests");
    if tests_dir.is_dir() {
        println!("cargo:rerun-if-changed=tests");
        if tests_dir.join("unit/port_forward_tests.rs").is_file() {
            println!("cargo:rustc-cfg=xxterm_private_port_forward_tests");
        }
    }
    tauri_build::build()
}
