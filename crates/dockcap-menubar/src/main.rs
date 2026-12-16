//! Native AppKit UI in Rust. Driver lifecycle and USB work belong to manager.
use std::{
    collections::HashSet,
    ffi::OsString,
    path::{Path, PathBuf},
};
#[cfg(target_os = "macos")]
mod native;
const USAGE: &str = r#"usage: dockcap-menubar [--paused] [--driver PATH] [--data-dir PATH]

RustDisplay native macOS menu-bar controller. Starts automatically unless paused.

  --check-access    Print the Screen Recording preflight result and exit (use alone).
  --paused          Open the menu without starting discovery or a driver.
  --driver PATH     Driver executable (bundled RustDisplay-USB or local dockcap).
  --data-dir PATH   Settings and logs (default:
                    ~/Library/Application Support/Dock Capture/manager).

No login item or launch agent is installed.
"#;
#[derive(Debug, PartialEq, Eq)]
struct Args {
    paused: bool,
    driver: PathBuf,
    data_dir: PathBuf,
}
// The packaged app and USB worker share an Activity Monitor search term.
// Resolve by launcher name so a development build never picks up a stale
// bundled driver just because both executables happen to be present.
fn sibling_driver(executable: &Path) -> Result<PathBuf, String> {
    let name = if executable.file_name().is_some_and(|n| n == "RustDisplay") {
        "RustDisplay-USB"
    } else {
        "dockcap"
    };
    Ok(executable
        .parent()
        .ok_or("executable has no parent")?
        .join(name))
}

impl Args {
    fn parse(values: Vec<OsString>) -> Result<Option<Self>, String> {
        if values.len() == 1 && values[0] == "--help" {
            return Ok(None);
        }
        let mut paused = false;
        let mut driver = None;
        let mut data_dir = None;
        let mut seen = HashSet::new();
        let mut index = 0;
        while index < values.len() {
            let flag = values[index]
                .to_str()
                .ok_or("option name is not valid UTF-8")?;
            if !seen.insert(flag) {
                return Err(format!("duplicate option {flag}"));
            }
            match flag {
                "--paused" => {
                    paused = true;
                    index += 1;
                }
                "--driver" | "--data-dir" => {
                    let value = values
                        .get(index + 1)
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| format!("{flag} requires a path"))?;
                    if flag == "--driver" {
                        driver = Some(PathBuf::from(value));
                    } else {
                        data_dir = Some(PathBuf::from(value));
                    }
                    index += 2;
                }
                _ => return Err(format!("unknown option {flag}\n{USAGE}")),
            }
        }
        let driver = match driver {
            Some(path) => path,
            None => sibling_driver(
                &std::env::current_exe().map_err(|e| format!("executable path: {e}"))?,
            )?,
        };
        let data_dir = match data_dir {
            Some(path) => path,
            None => PathBuf::from(
                std::env::var_os("HOME").ok_or("HOME is unavailable; specify --data-dir")?,
            )
            .join("Library/Application Support/Dock Capture/manager"),
        };
        Ok(Some(Self {
            paused,
            driver,
            data_dir,
        }))
    }
}
fn main() {
    let values: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(target_os = "macos")]
    if values.len() == 1 && values[0] == "--check-access" {
        println!(
            "screen_recording_access={}",
            dockcap::capture::has_screen_recording_access()
        );
        return;
    }
    let args = match Args::parse(values) {
        Ok(Some(args)) => args,
        Ok(None) => {
            println!("{USAGE}");
            return;
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
    #[cfg(target_os = "macos")]
    if let Err(error) = native::run(args) {
        eprintln!("RustDisplay: {error}");
        std::process::exit(1);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = args;
        eprintln!("RustDisplay menu bar requires macOS");
        std::process::exit(1);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }
    #[test]
    fn packaged_and_development_launchers_select_their_own_worker() {
        for (menu, worker) in [
            ("RustDisplay", "RustDisplay-USB"),
            ("dockcap-menubar", "dockcap"),
        ] {
            let path = Path::new("/app with spaces/Contents/MacOS");
            assert_eq!(sibling_driver(&path.join(menu)).unwrap(), path.join(worker));
        }
    }

    #[test]
    fn help_is_read_only_and_paths_are_preserved() {
        assert_eq!(Args::parse(args(&["--help"])).unwrap(), None);
        let parsed = Args::parse(args(&[
            "--paused",
            "--driver",
            "/tmp/driver with spaces",
            "--data-dir",
            "/tmp/user data",
        ]))
        .unwrap()
        .unwrap();
        assert!(parsed.paused);
        assert_eq!(parsed.driver, PathBuf::from("/tmp/driver with spaces"));
        assert_eq!(parsed.data_dir, PathBuf::from("/tmp/user data"));
    }
    #[test]
    fn malformed_or_duplicate_options_are_rejected() {
        for values in [
            vec!["--paused", "--paused"],
            vec!["--driver"],
            vec!["--other"],
            vec!["--data-dir", ""],
        ] {
            assert!(Args::parse(args(&values)).is_err());
        }
    }
}
