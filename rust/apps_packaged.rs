use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, RPC_E_CHANGED_MODE},
        Storage::{
            EnhancedStorage::PKEY_AppUserModel_ID,
            Packaging::Appx::{GetApplicationUserModelId, GetPackagesByPackageFamily},
        },
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
            },
            Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
        UI::Shell::{
            AO_NOERRORUI, ApplicationActivationManager, BHID_EnumItems, FOLDERID_AppsFolder,
            IApplicationActivationManager, IEnumShellItems, IShellItem, IShellItem2,
            KNOWN_FOLDER_FLAG, SHGetKnownFolderItem, SIGDN_NORMALDISPLAY,
            SIGDN_PARENTRELATIVEPARSING,
        },
    },
    core::{HSTRING, Interface, PCWSTR, PWSTR},
};

use super::normalize;
use crate::{desktop, tools::ToolResult};

struct Com(bool);

impl Com {
    fn new() -> windows::core::Result<Self> {
        let status = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if status == RPC_E_CHANGED_MODE {
            return Ok(Self(false));
        }
        status.ok()?;
        Ok(Self(true))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

pub(super) struct Application {
    pub(super) id: String,
    pub(super) name: String,
}

fn owned_string(ptr: PWSTR) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let result = unsafe { ptr.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(ptr.0.cast())) };
    result
}

fn registered(id: &str) -> bool {
    let Some((family, app)) = id.split_once('!') else {
        return false;
    };
    let Some((name, publisher)) = family.rsplit_once('_') else {
        return false;
    };
    if name.is_empty()
        || publisher.len() != 13
        || app.is_empty()
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_' | b'!'))
        || app.contains('!')
    {
        return false;
    }
    let mut count = 0;
    let mut size = 0;
    let result = unsafe {
        GetPackagesByPackageFamily(&HSTRING::from(family), &mut count, None, &mut size, None)
    };
    result == ERROR_INSUFFICIENT_BUFFER && count > 0
}

pub(super) fn resolve(name_or_id: &str) -> Option<Application> {
    let _com = Com::new().ok()?;
    let folder: IShellItem =
        unsafe { SHGetKnownFolderItem(&FOLDERID_AppsFolder, KNOWN_FOLDER_FLAG(0), None) }.ok()?;
    let items: IEnumShellItems = unsafe { folder.BindToHandler(None, &BHID_EnumItems) }.ok()?;
    let mut found: Option<Application> = None;
    loop {
        let mut item = [None];
        unsafe { items.Next(&mut item, None) }.ok()?;
        let Some(item) = item.into_iter().next().flatten() else {
            break;
        };
        let Some(name) = unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY) }
            .ok()
            .and_then(owned_string)
        else {
            continue;
        };
        let Some(id) = item
            .cast::<IShellItem2>()
            .ok()
            .and_then(|properties| unsafe { properties.GetString(&PKEY_AppUserModel_ID) }.ok())
            .and_then(owned_string)
            .filter(|id| id.contains('!'))
            .or_else(|| {
                unsafe { item.GetDisplayName(SIGDN_PARENTRELATIVEPARSING) }
                    .ok()
                    .and_then(owned_string)
            })
        else {
            continue;
        };
        if !matches_name(name_or_id, &name, &id) || !registered(&id) {
            continue;
        }
        if found
            .as_ref()
            .is_some_and(|old| !old.id.eq_ignore_ascii_case(&id))
        {
            return None;
        }
        found = Some(Application { id, name });
    }
    found
}

fn matches_name(query: &str, display: &str, id: &str) -> bool {
    if query.contains('!') {
        return id.eq_ignore_ascii_case(query);
    }
    normalize(display).is_ok_and(|name| name == query)
        || id
            .split_once('!')
            .and_then(|(family, _)| family.rsplit_once('_'))
            .is_some_and(|(package, _)| {
                package.eq_ignore_ascii_case(query)
                    || package
                        .rsplit('.')
                        .next()
                        .is_some_and(|name| name.eq_ignore_ascii_case(query))
            })
}

pub(super) fn process_matches(pid: u32, id: &str) -> bool {
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return false;
    };
    // PACKAGE_FAMILY_NAME_MAX_LENGTH + delimiter + PACKAGE_RELATIVE_APPLICATION_ID_MAX_LENGTH.
    let mut buffer = [0u16; 256];
    let mut len = buffer.len() as u32;
    let result =
        unsafe { GetApplicationUserModelId(process, &mut len, Some(PWSTR(buffer.as_mut_ptr()))) };
    let _ = unsafe { CloseHandle(process) };
    result == ERROR_SUCCESS
        && len > 0
        && len as usize <= buffer.len()
        && String::from_utf16_lossy(&buffer[..len as usize - 1]).eq_ignore_ascii_case(id)
}

pub(super) fn activate(app: &Application) -> ToolResult<u32> {
    let fail = |error| desktop::os("APP_LAUNCH_FAILED", error);
    let _com = Com::new().map_err(fail)?;
    let manager: IApplicationActivationManager = unsafe {
        CoCreateInstance(
            &ApplicationActivationManager,
            None,
            CLSCTX_LOCAL_SERVER | CLSCTX_INPROC_SERVER,
        )
    }
    .map_err(fail)?;
    let id = HSTRING::from(&app.id);
    unsafe { manager.ActivateApplication(&id, PCWSTR::null(), AO_NOERRORUI) }.map_err(fail)
}
