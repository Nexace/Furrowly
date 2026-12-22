// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::OsStr;
use std::time::Instant;

fn main() {
    let start = Instant::now();
    if std::env::var_os("FURROWLY_MEASURE_STARTUP").as_deref() == Some(OsStr::new("1")) {
        println!("startup_ms={}", start.elapsed().as_millis());
        return;
    }
    furrowly_desktop_lib::run()
}
