//! Finds Windows tools by their full path.
//!
//! The app runs as administrator. Starting `netstat` by name lets Windows look in the
//! app's own folder first, so a `netstat.exe` dropped into Downloads next to the app
//! would run as administrator.

use std::path::PathBuf;

pub fn path(name: &str) -> PathBuf {
    let directory = system_directory();
    if name == "powershell" {
        return directory
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
    }
    directory.join(format!("{name}.exe"))
}

/// Asked from Windows rather than read from `%SystemRoot%`, which a normal user can
/// change for programs started as administrator.
fn system_directory() -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut buffer = [0u16; 260];
    let length = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if length == 0 || length > buffer.len() {
        return PathBuf::from(r"C:\Windows\System32");
    }
    PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCES: &[(&str, &str)] = &[
        ("main.rs", include_str!("main.rs")),
        ("settings.rs", include_str!("settings.rs")),
        ("app_update.rs", include_str!("app_update.rs")),
    ];

    /// The names given to `hidden_command("...")` anywhere in the app.
    fn tools_in_use() -> Vec<String> {
        SOURCES
            .iter()
            .flat_map(|(_, source)| source.split("hidden_command(\"").skip(1))
            .filter_map(|rest| rest.split('"').next())
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn every_tool_the_app_starts_exists_at_its_full_path() {
        let tools = tools_in_use();
        for expected in [
            "netstat",
            "tasklist",
            "netsh",
            "net",
            "taskkill",
            "powershell",
        ] {
            assert!(tools.iter().any(|t| t == expected), "{expected} not found");
        }
        for tool in tools {
            let path = path(&tool);
            assert!(path.is_absolute() && path.is_file(), "{}", path.display());
        }
    }

    #[test]
    fn no_windows_tool_is_started_by_name() {
        for (file, source) in SOURCES {
            for tool in [
                "netstat",
                "tasklist",
                "netsh",
                "net",
                "taskkill",
                "powershell",
            ] {
                for name in [tool.to_string(), format!("{tool}.exe")] {
                    let call = format!("Command::new({name:?})");
                    assert!(!source.contains(&call), "{file} uses {call}");
                }
            }
        }
    }
}
