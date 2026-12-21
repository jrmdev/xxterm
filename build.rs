use std::{env, path::PathBuf, process::Command};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=assets/windows.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    let target = env::var("TARGET").expect("Cargo target");
    let (mut compiler, resource) = if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let resource = output.join("xxterm.res");
        let mut compiler =
            find_msvc_tools::find(&target, "rc.exe").unwrap_or_else(|| Command::new("rc.exe"));
        compiler
            .arg("/nologo")
            .arg("/fo")
            .arg(&resource)
            .arg("assets/windows.rc");
        (compiler, resource)
    } else {
        let resource = output.join("xxterm-icon.o");
        let program = env::var_os("WINDRES").unwrap_or_else(|| "windres".into());
        let mut compiler = Command::new(program);
        compiler
            .args(["-i", "assets/windows.rc", "-O", "coff", "-o"])
            .arg(&resource);
        (compiler, resource)
    };
    println!("cargo:rerun-if-env-changed=WINDRES");
    let status = compiler.status().expect("launch Windows resource compiler");
    assert!(status.success(), "failed to compile the xxterm app icon");
    println!("cargo:rustc-link-arg-bin=xxterm={}", resource.display());
}
