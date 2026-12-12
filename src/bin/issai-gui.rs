#![windows_subsystem = "windows"]

/// The Task Manager in it has to work when there is no memory left.
#[global_allocator]
static MEMORY: issai::reserve::Allocator = issai::reserve::Allocator;

fn main() {
    issai::gui::run()
}
