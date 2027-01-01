#[test]
#[ignore = "requires rustfmt; run explicitly in the windows-bindings CI job"]
fn generate_windows_bindings() {
    let output = concat!(env!("CARGO_MANIFEST_DIR"), "/../tokio/src/windows.rs");

    let changed = windows_bindgen::builder()
        .sys()
        .filters([
            "ACCESS_SYSTEM_SECURITY",
            "CTRL_BREAK_EVENT",
            "CTRL_CLOSE_EVENT",
            "CTRL_C_EVENT",
            "CTRL_LOGOFF_EVENT",
            "CTRL_SHUTDOWN_EVENT",
            "CreateFileW",
            "CreateNamedPipeW",
            "DUPLICATE_SAME_ACCESS",
            "DuplicateHandle",
            "ERROR_PIPE_NOT_CONNECTED",
            "FILE_FLAG_FIRST_PIPE_INSTANCE",
            "FILE_FLAG_OVERLAPPED",
            "GENERIC_READ",
            "GENERIC_WRITE",
            "GetCurrentProcess",
            "GetNamedPipeInfo",
            "INFINITE",
            "INVALID_HANDLE_VALUE",
            "OPEN_EXISTING",
            "PIPE_ACCEPT_REMOTE_CLIENTS",
            "PIPE_ACCESS_INBOUND",
            "PIPE_ACCESS_OUTBOUND",
            "PIPE_READMODE_BYTE",
            "PIPE_READMODE_MESSAGE",
            "PIPE_REJECT_REMOTE_CLIENTS",
            "PIPE_SERVER_END",
            "PIPE_TYPE_BYTE",
            "PIPE_TYPE_MESSAGE",
            "PIPE_UNLIMITED_INSTANCES",
            "RegisterWaitForSingleObject",
            "SECURITY_IDENTIFICATION",
            "SECURITY_SQOS_PRESENT",
            "SetConsoleCtrlHandler",
            "SetNamedPipeHandleState",
            "UnregisterWaitEx",
            "WRITE_DAC",
            "WRITE_OWNER",
            "WT_EXECUTEINWAITTHREAD",
            "WT_EXECUTEONLYONCE",
        ])
        .output(output)
        .write();

    assert!(
        !changed,
        "Windows bindings were outdated and have been updated; commit the changes",
    );
}
