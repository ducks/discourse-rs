//! Loading the WebAssembly plugins under plugins/ in tests.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// A plugin's directory, but for its time budget of 500 ms: that is wall
/// clock with the plugin's first database connection in it. Outrun on a busy
/// machine, a route is a 500 and a hook leaves out what it adds, which a
/// test would read as the plugin's answer. Every test that loads the plugin
/// shares the directory.
pub fn wide_budget_dir(plugin: &str) -> PathBuf {
    let plugins = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins");
    let source = plugins.join(plugin);
    let dir = plugins.join("target/wide-budget").join(plugin);
    std::fs::create_dir_all(&dir).unwrap();
    for entry in std::fs::read_dir(&source).unwrap() {
        let name = entry.unwrap().file_name();
        if name == "plugin.toml" {
            continue;
        }
        match std::os::unix::fs::symlink(source.join(&name), dir.join(&name)) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => panic!("{name:?}: {e}"),
            _ => {}
        }
    }
    let manifest = std::fs::read_to_string(source.join("plugin.toml")).unwrap();
    assert!(manifest.contains("\ntime_ms = 500\n"));
    let manifest = manifest.replace("\ntime_ms = 500\n", "\ntime_ms = 4000\n");
    // Renamed into place: another test may be reading it.
    let written = dir.join(format!("plugin.toml.{}", std::process::id()));
    std::fs::write(&written, manifest).unwrap();
    std::fs::rename(&written, dir.join("plugin.toml")).unwrap();
    dir
}
