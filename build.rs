use std::path::Path;

/// Rendered from `icon.svg`, and from `icon-small.svg` below 32 pixels.
const ICON_FILE: &str = "assets/issai.ico";

fn main() {
    // Themed controls need version 6 of the common controls, which a program must ask for.
    let common_controls = "type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
        processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'";
    for program in ["issai-gui", "issai-setup"] {
        println!("cargo:rustc-link-arg-bin={program}=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin={program}=/MANIFESTDEPENDENCY:{common_controls}");
    }
    if std::env::var_os("CARGO_FEATURE_SETUP").is_some() {
        find_programs();
    }

    let file = Path::new(&std::env::var("OUT_DIR").unwrap()).join("issai.res");
    std::fs::write(&file, resources(&std::fs::read(ICON_FILE).unwrap())).unwrap();
    println!("cargo:rustc-link-arg-bins={}", file.display());
    // Loads DLLs from System32 only, not from wherever the program was downloaded to.
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    // Keeps the path of the build folder out of the programs.
    println!("cargo:rustc-link-arg-bins=/PDBALTPATH:%_PDB%");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={ICON_FILE}");
}

/// Tells issai-setup where the other programs were built.
fn find_programs() {
    let out_dir = std::env::var("OUT_DIR").unwrap();
    // From target/release/build/issai-.../out.
    let built = Path::new(&out_dir).ancestors().nth(3).unwrap();
    // That one has a profile of its own.
    let library = built.with_file_name("explorer").join("issai_explorer.dll");
    for (program, variable) in [
        (built.join("issai.exe"), "ISSAI_EXE"),
        (built.join("issai-gui.exe"), "ISSAI_GUI_EXE"),
        (library, "ISSAI_EXPLORER_DLL"),
    ] {
        assert!(program.exists(), "{} must be built before issai-setup", program.display());
        println!("cargo:rustc-env={variable}={}", program.display());
        println!("cargo:rerun-if-changed={}", program.display());
    }
}

/// A compiled resource file holding the program icon as group 1, and the version.
fn resources(ico: &[u8]) -> Vec<u8> {
    const ICON: u16 = 3;
    const GROUP_ICON: u16 = 14;
    const VERSION: u16 = 16;
    const HEADER: usize = 6;
    const ENTRY: usize = 16;
    let number = |at: usize| u32::from_le_bytes(ico[at..at + 4].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    let mut out = Vec::new();
    // Every resource file starts with an empty entry.
    resource(&mut out, 0, 0, &[]);
    let mut group = ico[..HEADER].to_vec();
    for (id, entry) in (1..=count).zip((HEADER..).step_by(ENTRY)) {
        let (len, offset) = (number(entry + 8), number(entry + 12));
        // The same as in the file, but with the resource's number instead of an offset.
        group.extend(&ico[entry..entry + 12]);
        group.extend(id.to_le_bytes());
        resource(&mut out, ICON, id, &ico[offset..offset + len]);
    }
    resource(&mut out, GROUP_ICON, 1, &group);
    resource(&mut out, VERSION, 1, &version_info());
    out
}

/// What Explorer shows under Properties, Details.
fn version_info() -> Vec<u8> {
    let version = env!("CARGO_PKG_VERSION");
    let number = |name: &str| std::env::var(name).unwrap().parse::<u32>().unwrap();
    let high = number("CARGO_PKG_VERSION_MAJOR") << 16 | number("CARGO_PKG_VERSION_MINOR");
    let low = number("CARGO_PKG_VERSION_PATCH") << 16;
    // Signature, structure version, file version, product version, flags mask and flags,
    // system (Windows NT), type (program), subtype, date.
    let fixed = [0xFEEF_04BDu32, 0x1_0000, high, low, high, low, 0x3F, 0, 0x4_0004, 1, 0, 0, 0];
    let fixed: Vec<u8> = fixed.iter().flat_map(|v| v.to_le_bytes()).collect();

    let strings = [
        ("FileDescription", "issai file search"),
        ("FileVersion", version),
        ("ProductName", "issai"),
        ("ProductVersion", version),
        ("LegalCopyright", "MIT License"),
    ];
    let strings = strings.map(|(name, value)| {
        let text: Vec<u16> = value.encode_utf16().chain([0]).collect();
        let bytes: Vec<u8> = text.iter().flat_map(|u| u.to_le_bytes()).collect();
        block(name, true, text.len(), &bytes, &[])
    });
    // US English, Unicode.
    let table = block("040904B0", true, 0, &[], &strings);
    let translation = block("Translation", false, 4, &[0x09, 0x04, 0xB0, 0x04], &[]);
    let parts = [block("StringFileInfo", true, 0, &[], &[table]), block("VarFileInfo", true, 0, &[], &[translation])];
    block("VS_VERSION_INFO", false, fixed.len(), &fixed, &parts)
}

fn block(name: &str, is_text: bool, value_len: usize, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![0; 2];
    out.extend((value_len as u16).to_le_bytes());
    out.extend((is_text as u16).to_le_bytes());
    out.extend(name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    for part in std::iter::once(value).chain(children.iter().map(Vec::as_slice)) {
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend_from_slice(part);
    }
    let len = (out.len() as u16).to_le_bytes();
    out[..2].copy_from_slice(&len);
    out
}

fn resource(out: &mut Vec<u8>, kind: u16, name: u16, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes());
    for v in [0xFFFF, kind, 0xFFFF, name] {
        out.extend(v.to_le_bytes());
    }
    out.extend([0; 4]);
    out.extend(if kind == 0 { [0; 2] } else { 0x1030u16.to_le_bytes() });
    out.extend([0; 10]);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
}
