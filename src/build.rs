fn main() {
    println!("cargo:rustc-check-cfg=cfg(transform_capture_tests)");
    let tests = std::path::Path::new("../SwQol-WorkDir/tests.rs");
    if tests.is_file() {
        println!("cargo:rerun-if-changed=../SwQol-WorkDir/tests.rs");
        println!("cargo:rustc-cfg=transform_capture_tests");
    } else {
        println!("cargo:rerun-if-changed=../SwQol-WorkDir");
    }
}
