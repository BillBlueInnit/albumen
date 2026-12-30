//! Non-blocking mount snapshot. Don't probe unrelated network shares.
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

pub fn local_drives() -> (Vec<PathBuf>, Vec<PathBuf>) {
    // SAFETY: null plus zero queries the required record count.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if !(1..=4096).contains(&count) {
        return Default::default();
    }
    let capacity = count as usize + 16;
    // SAFETY: statfs consists of integers and integer arrays, zero is valid.
    let mut table = vec![unsafe { std::mem::zeroed::<libc::statfs>() }; capacity];
    // SAFETY: the byte count covers exactly the owned writable records.
    let n = unsafe {
        libc::getfsstat(
            table.as_mut_ptr(),
            (capacity * size_of::<libc::statfs>()) as i32,
            libc::MNT_NOWAIT,
        )
    };
    if n <= 0 || n as usize >= capacity {
        return Default::default();
    }
    let mut roots = Vec::new();
    let mut boundaries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for m in &table[..n as usize] {
        let text = |s: &[std::ffi::c_char]| {
            s.iter()
                .take_while(|&&c| c != 0)
                .map(|&c| c as u8)
                .collect::<Vec<_>>()
        };
        let mount = PathBuf::from(OsString::from_vec(text(&m.f_mntonname)));
        let source = text(&m.f_mntfromname);
        if m.f_flags & libc::MNT_LOCAL as u32 != 0
            && source.starts_with(b"/dev/disk")
            && (mount == std::path::Path::new("/") || mount.starts_with("/Volumes"))
            && seen.insert(source)
        {
            roots.push(mount.clone());
        }
        boundaries.push(mount);
    }
    (roots, boundaries)
}
