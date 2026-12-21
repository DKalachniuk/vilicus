#![cfg(windows)]

use std::ptr::null_mut;
use windows_sys::Win32::UI::{Shell::ExtractIconExW, WindowsAndMessaging::DestroyIcon};

#[test]
fn explorer_can_extract_both_icon_sizes_from_the_executable() {
    let exe: Vec<u16> = env!("CARGO_BIN_EXE_vilicus")
        .encode_utf16()
        .chain([0])
        .collect();
    let (mut large, mut small) = (null_mut(), null_mut());
    // SAFETY: the path is terminated and both output pointers hold one HICON.
    let count = unsafe { ExtractIconExW(exe.as_ptr(), 0, &mut large, &mut small, 1) };
    assert_eq!(count, 2);
    for icon in [large, small] {
        assert!(!icon.is_null());
        // SAFETY: ExtractIconExW gives ownership of each returned icon to the caller.
        unsafe { DestroyIcon(icon) };
    }
}
