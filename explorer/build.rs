fn main() {
    // Loads DLLs from System32 only, and keeps the path of the build folder out, as in the
    // programs.
    println!("cargo:rustc-cdylib-link-arg=/DEPENDENTLOADFLAG:0x800");
    println!("cargo:rustc-cdylib-link-arg=/PDBALTPATH:%_PDB%");
    // The windows of issai in the examples look as they do in the program.
    let controls = "type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
        processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'";
    println!("cargo:rustc-link-arg-examples=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-examples=/MANIFESTDEPENDENCY:{controls}");
    println!("cargo:rerun-if-changed=build.rs");
}
