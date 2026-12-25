use super::*;
use arboard::SetExtWindows;
use std::sync::LazyLock;

#[link(name = "user32")]
unsafe extern "system" {
    fn GetClipboardSequenceNumber() -> u32;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn RegisterClipboardFormatW(name: *const u16) -> u32;
    fn CountClipboardFormats() -> i32;
}

fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

fn protected() -> bool {
    [
        "ExcludeClipboardContentFromMonitorProcessing",
        "CanIncludeInClipboardHistory",
        "CanUploadToCloudClipboard",
        "Clipboard Viewer Ignore",
        "Clipboard History Ignore",
        "org.nspasteboard.ConcealedType",
        "application/x-kde-passwordManagerHint",
    ]
    .iter()
    .any(|name| {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let id = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
        id == 0 || unsafe { IsClipboardFormatAvailable(id) } != 0
    })
}

fn sensitive(text: &str) -> bool {
    static SECRET: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r"(?ix)password|passwd|passphrase|mật\s*khẩu|mã\s*xác\s*thực|authorization|bearer|private\s*key|secret|token|api[_\s-]*key|session[_-]?id|cookie|otp|pin\b|sk-|gh[pousr]_|eyJ[A-Za-z0-9_-]+\.|(?:[0-9][\s-]*){4,}|[a-z0-9_+/=-]{24,}|://[^/\s]+@"
    ).unwrap()
    });
    text.contains('\0') || SECRET.is_match(text)
}

fn denied() -> ToolError {
    ToolError::new(
        "CLIPBOARD_PROTECTED",
        "Protected or potentially sensitive clipboard content",
    )
}

fn check_sequence(expected: Option<u32>) -> ToolResult<()> {
    let now = sequence();
    if now == 0 || expected != Some(now) {
        return Err(ToolError::new(
            "CLIPBOARD_CHANGED",
            "Refresh clipboard metadata first",
        ));
    }
    Ok(())
}

pub(super) fn execute(command: &str, input: Value) -> ToolResult {
    shell::require_input_desktop(&[])?;
    transfer(command, input)
}

fn transfer(command: &str, input: Value) -> ToolResult {
    let write = command == "ClipboardWriteCommand";
    let seq = sequence();
    let has_text = unsafe { IsClipboardFormatAvailable(13) } != 0;
    if !write && input["includeText"] != true {
        return Ok(json!({"sequence":seq,"hasText":has_text,"protected": protected()}));
    }
    let expected = input["expectedSequence"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok());
    check_sequence(expected)?;
    if protected() {
        return Err(denied());
    }
    let mut cb = clipboard()?;
    if write {
        let text = input["text"]
            .as_str()
            .ok_or_else(|| ToolError::invalid("Missing text"))?;
        let count = text.encode_utf16().count();
        if count > 16384 || count == 0 {
            return Err(ToolError::invalid("Use 1 to 16384 UTF-16 units"));
        }
        if sensitive(text) {
            return Err(denied());
        }
        if has_text {
            let current = cb.get_text().map_err(|_| denied())?;
            if current.len() > 65536 || sensitive(&current) {
                return Err(denied());
            }
        }
        // arboard opens the clipboard when creating the Windows setter.
        let setter = cb.set().exclude_from_monitoring();
        check_sequence(expected)?;
        if protected() || (!has_text && unsafe { CountClipboardFormats() } != 0) {
            return Err(denied());
        }
        setter.text(text).map_err(|_| {
            ToolError::new("CLIPBOARD_WRITE_FAILED", "Unable to set clipboard text")
        })?;
        return Ok(json!({"sequence":sequence(),"characterCount":count,"written":true}));
    }
    let args: ClipboardArgs = parse(input)?;
    let limit = within(
        args.max_characters.unwrap_or(2048),
        1,
        16384,
        "maxCharacters",
    )? as usize;
    if !has_text {
        return Err(ToolError::new("NO_TEXT", "No clipboard text"));
    }
    let text = cb
        .get_text()
        .map_err(|_| ToolError::new("CLIPBOARD_READ_FAILED", "Unable to read clipboard text"))?;
    check_sequence(expected)?;
    if protected() || text.len() > 65536 || sensitive(&text) {
        return Err(denied());
    }
    let count = text.encode_utf16().count();
    Ok(json!({"sequence":seq,"text":truncate_utf16(&text,limit),"truncated":count>limit}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "Manual Windows test, only when the clipboard is empty"]
    fn empty_clipboard_roundtrip() {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn OpenClipboard(hwnd: *mut c_void) -> i32;
            fn EmptyClipboard() -> i32;
            fn CloseClipboard() -> i32;
        }
        struct Cleanup(u32);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                unsafe {
                    if self.0 != 0 && OpenClipboard(std::ptr::null_mut()) != 0 {
                        if sequence() == self.0 {
                            EmptyClipboard();
                        }
                        CloseClipboard();
                    }
                }
            }
        }
        shell::require_input_desktop(&[]).unwrap();
        let mut cb = clipboard().unwrap();
        let seed = cb.set();
        assert_eq!(
            unsafe { CountClipboardFormats() },
            0,
            "Refusing to replace existing clipboard data"
        );
        seed.text("AgentBridge fixture").unwrap();
        let mut cleanup = Cleanup(sequence());
        let meta = execute("ClipboardReadCommand", json!({})).unwrap();
        assert!(meta.get("text").is_none());
        let read = json!({"expectedSequence":cleanup.0,"includeText":true});
        assert_eq!(
            execute("ClipboardReadCommand", read.clone()).unwrap()["text"],
            "AgentBridge fixture"
        );
        let secret = json!({"expectedSequence":cleanup.0,"text":"test OTP 123456"});
        assert_eq!(
            execute("ClipboardWriteCommand", secret).unwrap_err().code(),
            "CLIPBOARD_PROTECTED"
        );
        let write = json!({"expectedSequence":cleanup.0,"text":"AgentBridge kiểm thử"});
        let reply = execute("ClipboardWriteCommand", write).unwrap();
        assert_eq!(reply["written"], true);
        let latest = sequence();
        assert!(cb.get_text().unwrap() == "AgentBridge kiểm thử");
        cleanup.0 = latest;
        assert_eq!(
            execute("ClipboardReadCommand", read).unwrap_err().code(),
            "CLIPBOARD_CHANGED"
        );
        assert!(protected());
        drop(cleanup);
        assert_eq!(unsafe { CountClipboardFormats() }, 0);
    }

    #[test]
    fn clipboard_policy_checks_entire_text() {
        for s in [
            "12345678",
            "PIN 123",
            "Authorization: Bearer abc",
            "api_key=test",
            "Mật khẩu: xyz",
            "https://user:pass@example.test",
            "sk-sample",
            "-----BEGIN PRIVATE KEY-----",
            "first line\nsessionid=x",
            "1111 2222 3333 4444",
            "abcdefghijklmnopqrstuvwx",
        ] {
            assert!(sensitive(s));
        }
        assert!(!sensitive("Xin chào, kiểm thử UI."));
        assert!(check_sequence(None).is_err());
    }
}
