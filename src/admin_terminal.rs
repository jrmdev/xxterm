//! Windows administrator profiles, adapted from xxterm's admin_terminal.rs.
use std::ffi::{OsStr, OsString};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::ptr::null_mut;
use xxterm::profiles::Profile;

use windows_sys::core::w;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, MAX_PATH};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const CMD_ARGUMENT: &str = "--admin-terminal=cmd";
const POWERSHELL_ARGUMENT: &str = "--admin-terminal=powershell";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminShell {
    Cmd,
    PowerShell,
}

impl AdminShell {
    pub const ALL: [Self; 2] = [Self::Cmd, Self::PowerShell];

    pub fn parse(arg: &OsStr) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|shell| arg == shell.launch_argument())
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Cmd => "Command Prompt (Admin)",
            Self::PowerShell => "PowerShell (Admin)",
        }
    }

    fn launch_argument(self) -> &'static str {
        match self {
            Self::Cmd => CMD_ARGUMENT,
            Self::PowerShell => POWERSHELL_ARGUMENT,
        }
    }

    fn profile(self) -> io::Result<Profile> {
        let (id, file) = match self {
            Self::Cmd => ("cmd", "cmd.exe"),
            Self::PowerShell => ("powershell", r"WindowsPowerShell\v1.0\powershell.exe"),
        };
        let program = system_directory()?.join(file);
        Ok(Profile {
            id: format!("windows:admin:{id}"),
            name: self.name().into(),
            program: program
                .to_str()
                .ok_or_else(|| io::Error::other("Invalid system path"))?
                .into(),
            platform: "windows".into(),
            args: String::new(),
            cwd: String::new(),
        })
    }

    pub fn startup(self) -> io::Result<Profile> {
        if !is_elevated()? {
            return Err(io::Error::other("Administrator privileges required"));
        }
        self.profile()
    }

    pub fn open(self) -> io::Result<Option<Profile>> {
        if is_elevated()? {
            return self.profile().map(Some);
        }
        let executable = std::env::current_exe()?;
        let executable: Vec<u16> = executable.as_os_str().encode_wide().chain([0]).collect();
        let parameters: Vec<u16> = self.launch_argument().encode_utf16().chain([0]).collect();
        let directory = system_directory()?;
        let directory: Vec<u16> = directory.as_os_str().encode_wide().chain([0]).collect();
        let mut launch = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpVerb: w!("runas"),
            lpFile: executable.as_ptr(),
            lpParameters: parameters.as_ptr(),
            lpDirectory: directory.as_ptr(),
            nShow: SW_SHOWNORMAL,
            ..Default::default()
        };
        // Request elevation through the normal Windows consent dialog.
        // The strings stay alive through the call and the shell manages the child process.
        if unsafe { ShellExecuteExW(&mut launch) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_CANCELLED as i32) {
                return Err(error);
            }
        }
        Ok(None)
    }
}
fn is_elevated() -> io::Result<bool> {
    let mut token = null_mut();
    // The token is opened for query only and closed after reading its elevation status.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut info = TOKEN_ELEVATION::default();
        let mut returned_size = 0;
        let result = GetTokenInformation(
            token,
            TokenElevation,
            (&mut info as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned_size,
        );
        let elevation = if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(info.TokenIsElevated != 0)
        };
        CloseHandle(token);
        elevation
    }
}

fn system_directory() -> io::Result<PathBuf> {
    let mut buffer = [0u16; MAX_PATH as usize];
    // The API writes at most the supplied number of UTF-16 code units.
    let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length >= buffer.len() {
        return Err(io::Error::other(
            "Windows system directory path is too long",
        ));
    }
    Ok(OsString::from_wide(&buffer[..length]).into())
}

#[test]
fn admin_profiles_are_fixed_system_programs() {
    for shell in AdminShell::ALL {
        assert_eq!(
            AdminShell::parse(OsStr::new(shell.launch_argument())),
            Some(shell)
        );
        let profile = shell.profile().unwrap();
        let path = std::path::Path::new(&profile.program);
        assert!(path.starts_with(system_directory().unwrap()));
        assert!(profile.args.is_empty());
    }
    assert_eq!(
        AdminShell::parse(OsStr::new("--admin-terminal=other")),
        None
    );
}
