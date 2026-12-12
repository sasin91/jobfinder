use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Status {
    Installed(PathBuf),
    Available,
    Unavailable,
}

#[cfg(target_os = "linux")]
mod linux {
    use serde_json::json;
    use std::fs;
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    const ID: &str = "jobfinder.scan";
    const FILES: &[(&str, &[u8])] = &[
        (
            "ScanActivity.qml",
            include_bytes!("../../../integrations/omarchy/scan-status/ScanActivity.qml"),
        ),
        (
            "JobFinderIcon.qml",
            include_bytes!("../../../integrations/omarchy/scan-status/JobFinderIcon.qml"),
        ),
        (
            "i18n/en.json",
            include_bytes!("../../../integrations/omarchy/scan-status/i18n/en.json"),
        ),
        (
            "i18n/da.json",
            include_bytes!("../../../integrations/omarchy/scan-status/i18n/da.json"),
        ),
        (
            "manifest.json",
            include_bytes!("../../../integrations/omarchy/scan-status/manifest.json"),
        ),
    ];

    fn destination() -> Option<PathBuf> {
        Some(dirs::config_dir()?.join("omarchy/plugins").join(ID))
    }

    pub(super) fn hold_session() -> Option<fs::File> {
        let path = dirs::runtime_dir()?.join("jobfinder-widget.lock");
        let held = (|| -> io::Result<_> {
            let file = fs::OpenOptions::new().create(true).append(true).open(path)?;
            file.lock_shared()?;
            Ok(file)
        })();
        match held {
            Ok(file) => Some(file),
            Err(error) => {
                jobfinder::log_line!("Could not track the Omarchy widget session: {error}");
                None
            }
        }
    }

    fn shell(args: &[&str]) -> Result<String, String> {
        let output = Command::new("omarchy-shell")
            .arg("shell")
            .args(args)
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }

    pub(super) fn status() -> super::Status {
        if let Some(path) = destination()
            && path.symlink_metadata().is_ok()
        {
            return super::Status::Installed(path);
        }
        if available() {
            super::Status::Available
        } else {
            super::Status::Unavailable
        }
    }

    pub(super) fn available() -> bool {
        destination().is_some_and(|path| {
            path.symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        }) && shell(&["listPlugins"]).is_ok_and(|plugins| {
            serde_json::from_str::<Vec<serde_json::Value>>(&plugins)
                .is_ok_and(|entries| !entries.iter().any(|entry| entry["id"] == ID))
        })
    }

    pub(super) fn refresh() -> io::Result<()> {
        let Some(target) = destination() else {
            return Ok(());
        };
        // A linked checkout or a manually copied plugin is maintained by its user.
        if !target.symlink_metadata().is_ok_and(|entry| entry.is_dir())
            || !target
                .join("install.json")
                .symlink_metadata()
                .is_ok_and(|entry| entry.is_file())
        {
            return Ok(());
        }

        let mut changed = false;
        for (name, bytes) in FILES {
            let path = target.join(name);
            let parent = path.parent().expect("widget asset has a parent directory");
            if parent != target {
                match parent.symlink_metadata() {
                    Ok(entry) if !entry.is_dir() => continue,
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => fs::create_dir_all(parent)?,
                    Err(error) => return Err(error),
                }
            }
            if fs::read(&path).is_ok_and(|current| current == *bytes) {
                continue;
            }
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            file.write_all(bytes)?;
            file.persist(path).map_err(|error| error.error)?;
            changed = true;
        }
        if changed {
            let _ = shell(&["reloadPlugins"]);
        }
        Ok(())
    }

    pub(super) fn install(database: &Path, port: Option<u16>) -> Result<(), String> {
        let target = destination().ok_or("The Omarchy configuration directory could not be found.")?;
        let directory = target.parent().expect("widget has a plugins directory");
        let binary = jobfinder::scan_schedule::running_program().map_err(|e| e.to_string())?;
        let database = std::path::absolute(database).map_err(|e| e.to_string())?;
        let binary = std::path::absolute(binary).map_err(|e| e.to_string())?;
        let binary = binary.to_str().ok_or("The executable path must be valid UTF-8.")?;
        let database = database.to_str().ok_or("The database path must be valid UTF-8.")?;
        let config = json!({
            "executable": binary,
            "database": database,
            "port": port,
            "extractAppImage": jobfinder::scan_schedule::extracted_appimage(),
        });

        fs::create_dir_all(directory).map_err(|e| e.to_string())?;
        fs::create_dir(&target).map_err(|e| format!("Could not create {}: {e}", target.display()))?;
        let write = (|| -> std::io::Result<()> {
            fs::create_dir(target.join("i18n"))?;
            fs::write(target.join("install.json"), config.to_string())?;
            for (name, bytes) in FILES {
                fs::write(target.join(name), bytes)?;
            }
            Ok(())
        })();
        if let Err(e) = write {
            remove_failed_install(&target)?;
            return Err(e.to_string());
        }

        // Plugin discovery is asynchronous. Once the registry sees the manifest,
        // put the configured widget on the right without replacing any bar entries.
        let _ = shell(&["reloadPlugins"]);
        let deadline = Instant::now() + Duration::from_secs(5);
        let placement = r#"{"section":"right"}"#;
        loop {
            match shell(&["putBarWidget", ID, placement]) {
                Ok(reply) if reply == "ok" => return Ok(()),
                Ok(reply) if matches!(reply.as_str(), "unknown" | "not ready") && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(reply) => {
                    remove_failed_install(&target)?;
                    let _ = shell(&["reloadPlugins"]);
                    return Err(format!("Omarchy could not add the widget: {reply}"));
                }
                // IPC may have timed out after applying the placement. Keep the
                // installed files so Omarchy can use them if the call succeeded.
                Err(error) => {
                    return Err(format!(
                        "The widget files were installed, but Omarchy could not confirm placement. Add JobFinder from the bar settings if needed. {error}"
                    ));
                }
            }
        }
    }

    fn remove_failed_install(target: &Path) -> Result<(), String> {
        fs::remove_dir_all(target)
            .map_err(|e| format!("Could not remove the incomplete widget at {}: {e}", target.display()))
    }
}

pub(super) fn status() -> Status {
    #[cfg(target_os = "linux")]
    return linux::status();
    #[cfg(not(target_os = "linux"))]
    Status::Unavailable
}

pub(super) fn available() -> bool {
    #[cfg(target_os = "linux")]
    return linux::available();
    #[cfg(not(target_os = "linux"))]
    false
}

pub(super) fn refresh() {
    #[cfg(target_os = "linux")]
    if let Err(error) = linux::refresh() {
        jobfinder::log_line!("Could not update the Omarchy widget: {error}");
    }
}

pub(super) fn hold_session() -> Option<std::fs::File> {
    #[cfg(target_os = "linux")]
    return linux::hold_session();
    #[cfg(not(target_os = "linux"))]
    None
}

pub(super) fn install(database: &Path, port: Option<u16>) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    return linux::install(database, port);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (database, port);
        Err("The Omarchy widget is only available on Linux.".into())
    }
}
