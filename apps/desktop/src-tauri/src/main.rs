//! Thin desktop binary entrypoint setting startup working directory to `$HOME` and running Tauri.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn resolve_startup_dir(home: Option<&OsStr>) -> Option<PathBuf> {
    let raw = home?;
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    if path.is_dir() { Some(path) } else { None }
}

fn apply_startup_dir_with<F>(home: Option<&OsStr>, set_dir: F) -> Option<PathBuf>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    let dir = resolve_startup_dir(home)?;
    match set_dir(&dir) {
        Ok(()) => Some(dir),
        Err(_) => None,
    }
}

fn main() -> ExitCode {
    drop(apply_startup_dir_with(
        std::env::var_os("HOME").as_deref(),
        |dir| std::env::set_current_dir(dir),
    ));
    voice_agent_desktop::run()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn startup_dir_sets_cwd_only_when_home_is_an_existing_directory() {
        let dir = tempdir().expect("create tempdir");
        let recorded = Cell::new(false);
        let applied = apply_startup_dir_with(Some(dir.path().as_os_str()), |target| {
            assert_eq!(target, dir.path(), "set_dir receives $HOME path");
            recorded.set(true);
            Ok(())
        });
        assert!(recorded.get(), "set_dir must be called for existing dir");
        assert_eq!(applied.as_deref(), Some(dir.path()), "returns applied dir");

        let file_path = dir.path().join("not-a-dir.txt");
        fs::write(&file_path, "x").expect("write file");
        let missing_path = dir.path().join("missing-dir");

        for candidate in [
            None,
            Some(OsStr::new("")),
            Some(file_path.as_os_str()),
            Some(missing_path.as_os_str()),
        ] {
            let called = Cell::new(false);
            let res = apply_startup_dir_with(candidate, |_target| {
                called.set(true);
                Ok(())
            });
            assert!(
                !called.get(),
                "set_dir must not be called for invalid HOME {candidate:?}"
            );
            assert!(res.is_none(), "returns None for invalid HOME {candidate:?}");
        }

        let err_res = apply_startup_dir_with(Some(dir.path().as_os_str()), |_target| {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
        });
        assert!(
            err_res.is_none(),
            "returns None without panicking when set_dir fails"
        );
    }
}
