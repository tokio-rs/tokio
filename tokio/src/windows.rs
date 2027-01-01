windows_link::link!("kernel32.dll" "system" fn CreateFileW(lpfilename : PCWSTR, dwdesiredaccess : DWORD, dwsharemode : DWORD, lpsecurityattributes : LPSECURITY_ATTRIBUTES, dwcreationdisposition : DWORD, dwflagsandattributes : DWORD, htemplatefile : HANDLE) -> HANDLE);
windows_link::link!("kernel32.dll" "system" fn CreateNamedPipeW(lpname : PCWSTR, dwopenmode : DWORD, dwpipemode : DWORD, nmaxinstances : DWORD, noutbuffersize : DWORD, ninbuffersize : DWORD, ndefaulttimeout : DWORD, lpsecurityattributes : LPSECURITY_ATTRIBUTES) -> HANDLE);
windows_link::link!("kernel32.dll" "system" fn DuplicateHandle(hsourceprocesshandle : HANDLE, hsourcehandle : HANDLE, htargetprocesshandle : HANDLE, lptargethandle : LPHANDLE, dwdesiredaccess : DWORD, binherithandle : BOOL, dwoptions : DWORD) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn GetCurrentProcess() -> HANDLE);
windows_link::link!("kernel32.dll" "system" fn GetNamedPipeInfo(hnamedpipe : HANDLE, lpflags : LPDWORD, lpoutbuffersize : LPDWORD, lpinbuffersize : LPDWORD, lpmaxinstances : LPDWORD) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn RegisterWaitForSingleObject(phnewwaitobject : PHANDLE, hobject : HANDLE, callback : WAITORTIMERCALLBACK, context : PVOID, dwmilliseconds : ULONG, dwflags : ULONG) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn SetConsoleCtrlHandler(handlerroutine : PHANDLER_ROUTINE, add : BOOL) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn SetNamedPipeHandleState(hnamedpipe : HANDLE, lpmode : LPDWORD, lpmaxcollectioncount : LPDWORD, lpcollectdatatimeout : LPDWORD) -> BOOL);
windows_link::link!("kernel32.dll" "system" fn UnregisterWaitEx(waithandle : HANDLE, completionevent : HANDLE) -> BOOL);
pub const ACCESS_SYSTEM_SECURITY: i32 = 16777216;
pub type BOOL = i32;
pub type BOOLEAN = u8;
pub const CTRL_BREAK_EVENT: i32 = 1;
pub const CTRL_CLOSE_EVENT: i32 = 2;
pub const CTRL_C_EVENT: i32 = 0;
pub const CTRL_LOGOFF_EVENT: i32 = 5;
pub const CTRL_SHUTDOWN_EVENT: i32 = 6;
pub const DUPLICATE_SAME_ACCESS: i32 = 2;
pub type DWORD = u32;
pub const ERROR_PIPE_NOT_CONNECTED: i32 = 233;
pub const FILE_FLAG_FIRST_PIPE_INSTANCE: i32 = 524288;
pub const FILE_FLAG_OVERLAPPED: i32 = 1073741824;
pub const GENERIC_READ: u32 = 2147483648;
pub const GENERIC_WRITE: i32 = 1073741824;
pub type HANDLE = *mut core::ffi::c_void;
pub const INFINITE: u32 = 4294967295;
pub const INVALID_HANDLE_VALUE: HANDLE = -1 as _;
pub type LPDWORD = *mut u32;
pub type LPHANDLE = *mut *mut core::ffi::c_void;
pub type LPSECURITY_ATTRIBUTES = *mut SECURITY_ATTRIBUTES;
pub type LPVOID = *mut core::ffi::c_void;
pub const OPEN_EXISTING: i32 = 3;
pub type PCWSTR = *const u16;
pub type PHANDLE = *mut *mut core::ffi::c_void;
pub type PHANDLER_ROUTINE = Option<unsafe extern "system" fn(ctrltype: DWORD) -> BOOL>;
pub const PIPE_ACCEPT_REMOTE_CLIENTS: i32 = 0;
pub const PIPE_ACCESS_INBOUND: i32 = 1;
pub const PIPE_ACCESS_OUTBOUND: i32 = 2;
pub const PIPE_READMODE_BYTE: i32 = 0;
pub const PIPE_READMODE_MESSAGE: i32 = 2;
pub const PIPE_REJECT_REMOTE_CLIENTS: i32 = 8;
pub const PIPE_SERVER_END: i32 = 1;
pub const PIPE_TYPE_BYTE: i32 = 0;
pub const PIPE_TYPE_MESSAGE: i32 = 4;
pub const PIPE_UNLIMITED_INSTANCES: i32 = 255;
pub type PVOID = *mut core::ffi::c_void;
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SECURITY_ATTRIBUTES {
    pub nLength: DWORD,
    pub lpSecurityDescriptor: LPVOID,
    pub bInheritHandle: BOOL,
}
impl Default for SECURITY_ATTRIBUTES {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}
pub const SECURITY_IDENTIFICATION: i32 = 65536;
pub const SECURITY_SQOS_PRESENT: i32 = 1048576;
pub type ULONG = u32;
pub type WAITORTIMERCALLBACK = Option<unsafe extern "system" fn(param0: PVOID, param1: BOOLEAN)>;
pub const WRITE_DAC: i32 = 262144;
pub const WRITE_OWNER: i32 = 524288;
pub const WT_EXECUTEINWAITTHREAD: i32 = 4;
pub const WT_EXECUTEONLYONCE: i32 = 8;
