use super::Drive;
use slint::{ComponentHandle, ModelRc, VecModel};

pub fn load(ui: &super::AppWindow) {
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let drives = enumerate();
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_drives(ModelRc::new(VecModel::from(drives)));
        });
    });
}

#[cfg(windows)]
fn enumerate() -> Vec<Drive> {
    use super::size;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives,
    };
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = vec![];
    for i in 0..26 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let path = format!("{}:\\", char::from(b'A' + i));
        let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
        // Avoid waking optical media and disconnected network shares on startup.
        let kind = match unsafe { GetDriveTypeW(wide.as_ptr()) } {
            2 => "可移动磁盘",
            3 => "本地磁盘",
            6 => "内存盘",
            _ => continue,
        };
        let (mut free, mut total) = (0u64, 0u64);
        if unsafe {
            GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, std::ptr::null_mut())
        } == 0
            || total == 0
        {
            continue;
        }
        drives.push(Drive {
            label: format!("{kind}  {}", &path[..2]).into(),
            path: path.into(),
            summary: format!("可用 {}    /    共 {}", size(free), size(total)).into(),
            used: total.saturating_sub(free) as f32 / total as f32,
        });
    }
    drives
}

#[cfg(not(windows))]
fn enumerate() -> Vec<Drive> {
    vec![]
}
