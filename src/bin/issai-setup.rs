#![windows_subsystem = "windows"]

use issai::service::Program;

fn main() -> std::process::ExitCode {
    let console = Program::Bytes(include_bytes!(env!("ISSAI_EXE")));
    let window = Program::Bytes(include_bytes!(env!("ISSAI_GUI_EXE")));
    let library = Program::Bytes(include_bytes!(env!("ISSAI_EXPLORER_DLL")));
    issai::setup::run(&console, &window, &library)
}
