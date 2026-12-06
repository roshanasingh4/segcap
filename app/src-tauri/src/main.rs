//! `segcap-app`: the recorder executable. Everything is in the library
//! crate (`src/lib.rs`, [`segcap_app_lib::run`]); see app/README.md.

// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    segcap_app_lib::run()
}
