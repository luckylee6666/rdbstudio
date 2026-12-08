#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if rdbstudio_lib::db::ssh::maybe_run_askpass() {
        return;
    }
    rdbstudio_lib::run()
}
