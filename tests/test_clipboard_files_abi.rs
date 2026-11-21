// The runner extracts this alias verbatim from the production Windows binding.
#![allow(non_camel_case_types)]
include!("clipboard_size_t_alias.rs");

extern "C" {
    fn mdesk_test_clipboard_files_abi(
        callback: extern "C" fn(u32, size_t, *mut *mut u16) -> u32,
    ) -> u32;
}

extern "C" fn check_arguments(conn: u32, count: size_t, files: *mut *mut u16) -> u32 {
    u32::from(conn == 7 && count == 3 && files as usize == 0x12345678)
}

#[test]
fn production_size_t_matches_native_pointer_width() {
    assert_eq!(std::mem::size_of::<size_t>(), std::mem::size_of::<usize>());
}

#[test]
fn c_file_callback_preserves_count_and_path_pointer() {
    assert_eq!(
        unsafe { mdesk_test_clipboard_files_abi(check_arguments) },
        1
    );
}
