use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Preference {
    #[default]
    Ask,
    Dismissed,
    Always,
}

pub fn preference_path() -> Option<PathBuf> {
    let base = PathBuf::from(env::var_os("LOCALAPPDATA")?);
    base.is_absolute()
        .then(|| base.join("DiskFold").join("permissions"))
}

impl Preference {
    pub fn load(path: Option<&Path>) -> Self {
        match path.and_then(|p| fs::read_to_string(p).ok()).as_deref() {
            Some("always") => Self::Always,
            Some("dismissed") => Self::Dismissed,
            _ => Self::Ask,
        }
    }

    pub fn save(self, path: Option<&Path>) -> io::Result<()> {
        let path = path.ok_or(io::ErrorKind::NotFound)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            path,
            match self {
                Self::Always => "always",
                Self::Dismissed => "dismissed",
                Self::Ask => "ask",
            },
        )
    }
}

const RESTART: &str = "--diskfold-restarted";

pub struct Startup {
    pub target: Option<PathBuf>,
    pub request: bool,
}

impl Startup {
    pub fn new(
        mut args: impl Iterator<Item = std::ffi::OsString>,
        elevated: bool,
        pref: Preference,
    ) -> Self {
        let first = args.next();
        // Even if the OS launches a child without elevation, never prompt recursively.
        let restarted = first.as_deref() == Some(std::ffi::OsStr::new(RESTART));
        let target = if restarted { args.next() } else { first }
            .map(PathBuf::from)
            .map(|path| std::path::absolute(&path).unwrap_or(path));
        Self {
            target,
            request: !elevated && !restarted && pref == Preference::Always,
        }
    }
}

#[cfg(windows)]
pub fn elevated() -> bool {
    // SAFETY: shell32 checks the current token, no caller-owned memory.
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

#[cfg(windows)]
fn parameters(target: Option<&Path>) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut params: Vec<_> = RESTART.encode_utf16().collect();
    if let Some(path) = target {
        // The only forwarded argument is a literal Windows path. Double the
        // final backslashes before the closing quote, including a drive root.
        let path: Vec<_> = path.as_os_str().encode_wide().collect();
        if path.contains(&0) || path.contains(&34) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        params.extend([32, 34]);
        params.extend_from_slice(&path);
        params.extend(path.iter().rev().take_while(|&&c| c == 92));
        params.push(34);
    }
    params.push(0);
    Ok(params)
}

#[cfg(windows)]
pub fn restart(target: Option<&Path>) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::{
        core::w,
        Win32::UI::{
            Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW},
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    };
    let exe: Vec<_> = env::current_exe()?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let params = parameters(target)?;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("runas"),
        lpFile: exe.as_ptr(),
        lpParameters: params.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: both NUL-terminated strings live through the synchronous shell call.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn elevated() -> bool {
    false
}

#[cfg(not(windows))]
pub fn restart(_: Option<&Path>) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opt_in_is_explicit_and_restarts_do_not_loop() {
        let dir = env::temp_dir().join(format!("diskfold-permissions-{}", std::process::id()));
        let file = dir.join("permissions");
        let path = Some(file.as_path());
        assert_eq!(Preference::load(path), Preference::Ask);
        for pref in [Preference::Always, Preference::Dismissed, Preference::Ask] {
            pref.save(path).unwrap();
            assert_eq!(Preference::load(path), pref);
            assert_eq!(
                Startup::new(std::iter::empty(), false, pref).request,
                pref == Preference::Always
            );
            assert!(!Startup::new(std::iter::empty(), true, pref).request);
        }
        fs::write(&file, "invalid").unwrap();
        assert_eq!(Preference::load(path), Preference::Ask);
        fs::remove_file(file).unwrap();
        fs::remove_dir(dir).unwrap();
        let args = [RESTART.into(), "测试 1".into()];
        let startup = Startup::new(args.into_iter(), false, Preference::Always);
        assert!(!startup.request);
        assert!(startup.target.unwrap().ends_with("测试 1"));
    }

    #[test]
    #[cfg(windows)]
    fn quoted_paths_are_single_arguments() {
        let params = |p| String::from_utf16(&parameters(Some(Path::new(p))).unwrap()).unwrap();
        assert_eq!(params("C:\\"), "--diskfold-restarted \"C:\\\\\"\0");
        assert_eq!(
            params("D:\\资料 & 1"),
            "--diskfold-restarted \"D:\\资料 & 1\"\0"
        );
        assert!(parameters(Some(Path::new("C:\\\"bad"))).is_err());
    }
}
