use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

pub fn preference_path() -> Option<PathBuf> {
    let base = PathBuf::from(env::var_os("LOCALAPPDATA")?);
    base.is_absolute()
        .then(|| base.join("DiskFold").join("theme"))
}

pub fn load(path: &Path) -> Option<bool> {
    match fs::read_to_string(path).ok()?.trim() {
        "dark" => Some(true),
        "light" => Some(false),
        _ => None,
    }
}

pub fn save(path: &Path, dark: bool) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, if dark { "dark" } else { "light" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_valid_choices_override_system_theme() {
        let dir = env::temp_dir().join(format!("diskfold-theme-{}", std::process::id()));
        let path = dir.join("theme");
        assert_eq!(load(&path), None);
        assert!(!dir.exists());
        save(&path, true).unwrap();
        assert_eq!(load(&path), Some(true));
        save(&path, false).unwrap();
        assert_eq!(load(&path), Some(false));
        fs::write(&path, "unknown").unwrap();
        assert_eq!(load(&path), None);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
