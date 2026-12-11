use super::{load_application_icon, to_wide};
use std::mem::size_of;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontIndirectW, DeleteObject, GetObjectW, FW_BOLD, HFONT, HGDIOBJ, LOGFONTW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

const DIALOG_ID: usize = 102;
const COMPANY_ID: i32 = 1010;

struct ConsentDialog {
    name: Vec<u16>,
    heading_font: HFONT,
}

impl ConsentDialog {
    fn new(company: &str) -> Self {
        Self {
            name: to_wide(&format!("\"{company}\"")),
            heading_font: HFONT::default(),
        }
    }
}

impl Drop for ConsentDialog {
    fn drop(&mut self) {
        if !self.heading_font.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.heading_font.into());
            }
        }
    }
}

pub(super) fn show(company: &str) -> bool {
    let mut dialog = ConsentDialog::new(company);
    let result = unsafe {
        DialogBoxParamW(
            None,
            PCWSTR(DIALOG_ID as *const u16),
            None,
            Some(dialog_proc),
            LPARAM(&mut dialog as *mut ConsentDialog as isize),
        )
    };
    result == IDYES.0 as isize
}

unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    match msg {
        WM_INITDIALOG => {
            let dialog = &mut *(lp.0 as *mut ConsentDialog);
            let Ok(heading) = GetDlgItem(Some(hwnd), COMPANY_ID) else {
                let _ = EndDialog(hwnd, IDNO.0 as isize);
                return 0;
            };
            if SetDlgItemTextW(hwnd, COMPANY_ID, PCWSTR(dialog.name.as_ptr())).is_err() {
                let _ = EndDialog(hwnd, IDNO.0 as isize);
                return 0;
            }
            // Scale the actual dialog font so the heading follows system DPI.
            let base = SendMessageW(heading, WM_GETFONT, None, None);
            let mut font = LOGFONTW::default();
            if GetObjectW(
                HGDIOBJ(base.0 as _),
                size_of::<LOGFONTW>() as i32,
                Some((&mut font as *mut LOGFONTW).cast()),
            ) > 0
            {
                font.lfHeight = font.lfHeight * 5 / 3;
                font.lfWeight = FW_BOLD.0 as i32;
                dialog.heading_font = CreateFontIndirectW(&font);
                if !dialog.heading_font.is_invalid() {
                    SendMessageW(
                        heading,
                        WM_SETFONT,
                        Some(WPARAM(dialog.heading_font.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
            }
            if let Ok(icon) = load_application_icon() {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(icon.0 as isize)),
                );
            }
            1
        }
        WM_COMMAND => {
            let id = (wp.0 & 0xffff) as i32;
            if id == IDYES.0 || id == IDNO.0 || id == IDCANCEL.0 {
                let _ = EndDialog(hwnd, id as isize);
                return 1;
            }
            0
        }
        WM_CLOSE => {
            let _ = EndDialog(hwnd, IDNO.0 as isize);
            1
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Probe {
        dialog: ConsentDialog,
        action: i32,
        labels: Vec<String>,
        heading: LOGFONTW,
        body: LOGFONTW,
        default_button: i32,
    }

    unsafe fn control_font(hwnd: HWND, id: i32) -> LOGFONTW {
        let control = GetDlgItem(Some(hwnd), id).unwrap_or_default();
        let handle = SendMessageW(control, WM_GETFONT, None, None);
        let mut font = LOGFONTW::default();
        GetObjectW(
            HGDIOBJ(handle.0 as _),
            size_of::<LOGFONTW>() as i32,
            Some((&mut font as *mut LOGFONTW).cast()),
        );
        font
    }

    unsafe extern "system" fn inspect_dialog(
        hwnd: HWND,
        msg: u32,
        wp: WPARAM,
        lp: LPARAM,
    ) -> isize {
        if msg != WM_INITDIALOG {
            return dialog_proc(hwnd, msg, wp, lp);
        }
        let probe = &mut *(lp.0 as *mut Probe);
        let initialized = dialog_proc(hwnd, msg, wp, LPARAM(&mut probe.dialog as *mut _ as isize));
        for id in [COMPANY_ID, 1011, 1012] {
            let mut text = [0u16; 256];
            let len = GetDlgItemTextW(hwnd, id, &mut text) as usize;
            probe.labels.push(String::from_utf16_lossy(&text[..len]));
        }
        probe.heading = control_font(hwnd, COMPANY_ID);
        probe.body = control_font(hwnd, 1011);
        // DM_GETDEFID returns the resource ID in the low word.
        probe.default_button = (SendMessageW(hwnd, WM_USER, None, None).0 & 0xffff) as i32;
        if probe.action == 0 {
            SendMessageW(hwnd, WM_CLOSE, None, None);
        } else {
            SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(probe.action as usize)), None);
        }
        initialized
    }

    #[test]
    fn displays_company_and_consent_choices_and_requires_explicit_yes() {
        for (action, expected) in [
            (IDYES.0, IDYES.0),
            (IDNO.0, IDNO.0),
            (IDCANCEL.0, IDCANCEL.0),
            (0, IDNO.0),
        ] {
            let mut probe = Probe {
                dialog: ConsentDialog::new("아이메딕스"),
                action,
                labels: Vec::new(),
                heading: LOGFONTW::default(),
                body: LOGFONTW::default(),
                default_button: 0,
            };
            let result = unsafe {
                DialogBoxParamW(
                    None,
                    PCWSTR(DIALOG_ID as *const u16),
                    None,
                    Some(inspect_dialog),
                    LPARAM(&mut probe as *mut Probe as isize),
                )
            };
            assert_eq!(result, expected as isize);
            assert_eq!(
                probe.labels,
                [
                    r#""아이메딕스""#,
                    r#"승인하시려면 "예"를 눌러주세요."#,
                    r#"원격지원을 요청하신 회사가 아니면 "아니요"를 눌러주세요."#
                ]
            );
            assert_eq!(probe.default_button, IDNO.0);
            assert_eq!(probe.heading.lfWeight, FW_BOLD.0 as i32);
            assert!(probe.heading.lfHeight.abs() > probe.body.lfHeight.abs());
        }
    }
}
