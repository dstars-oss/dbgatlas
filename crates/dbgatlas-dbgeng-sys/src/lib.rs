use std::ffi::{c_char, c_void};

pub const DA_DBGENG_OK: i32 = 0;
pub const DA_DBGENG_ERR_INVALID_ARGUMENT: i32 = 1;
pub const DA_DBGENG_ERR_BUFFER_TOO_SMALL: i32 = 2;
pub const DA_DBGENG_ERR_STALE_ACTIVITY: i32 = 3;
pub const DA_DBGENG_ERR_INTERNAL: i32 = 500;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DA_DbgEngState {
    pub struct_size: u32,
    pub target_state: u32,
    pub process_id: u32,
    pub thread_id: u32,
    pub frame_index: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DA_DbgEngVersion {
    pub struct_size: u32,
    pub flags: u32,
    pub abi_major: u32,
    pub abi_minor: u32,
    pub abi_patch: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DA_DbgEngTextView {
    pub struct_size: u32,
    pub flags: u32,
    pub data: *const c_char,
    pub len: usize,
    pub owner: *mut c_void,
}

impl Default for DA_DbgEngTextView {
    fn default() -> Self {
        Self {
            struct_size: size_of::<Self>() as u32,
            flags: 0,
            data: std::ptr::null(),
            len: 0,
            owner: std::ptr::null_mut(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DA_DbgEngArtifactResult {
    pub struct_size: u32,
    pub flags: u32,
    pub preview: DA_DbgEngTextView,
    pub full_byte_len: u64,
    pub inline_byte_limit: u64,
    pub truncated: i32,
}

#[repr(C)]
pub struct DA_DbgEngSessionHandle {
    _private: [u8; 0],
}

#[repr(C)]
pub struct DA_DbgEngControlHandle {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DA_DbgEngEvent {
    pub sequence: u64,
    pub epoch: u64,
    pub argument: u64,
    pub kind: u32,
    pub code: u32,
}

#[repr(C)]
#[derive(Debug)]
pub struct DA_DbgEngEvents {
    pub struct_size: u32,
    pub output_error: u32,
    pub data: *const DA_DbgEngEvent,
    pub len: usize,
    pub owner: *mut c_void,
    pub output_byte_len: u64,
}

#[cfg(windows)]
#[link(name = "dbgatlas_dbgeng")]
unsafe extern "C" {
    pub fn da_dbgeng_session_enable_interaction(
        handle: *mut DA_DbgEngSessionHandle,
        path: *const c_char,
        out: *mut *mut DA_DbgEngControlHandle,
    ) -> i32;
    pub fn da_dbgeng_control_release(handle: *mut DA_DbgEngControlHandle) -> i32;
    pub fn da_dbgeng_control_interrupt(
        handle: *mut DA_DbgEngControlHandle,
        epoch: u64,
        kind: u32,
        native_hresult: *mut i32,
    ) -> i32;
    pub fn da_dbgeng_control_read_events(
        handle: *mut DA_DbgEngControlHandle,
        out: *mut DA_DbgEngEvents,
    ) -> i32;
    pub fn da_dbgeng_session_begin_activity(
        handle: *mut DA_DbgEngSessionHandle,
        kind: u32,
        epoch: *mut u64,
    ) -> i32;
    pub fn da_dbgeng_session_end_activity(
        handle: *mut DA_DbgEngSessionHandle,
        epoch: u64,
        native_hresult: *mut i32,
    ) -> i32;
    pub fn da_dbgeng_session_activity_observed_stop(
        handle: *mut DA_DbgEngSessionHandle,
        epoch: u64,
        observed_at_ms: *mut u64,
    ) -> i32;
    pub fn da_dbgeng_session_has_enabled_breakpoints(
        handle: *mut DA_DbgEngSessionHandle,
        enabled: *mut u32,
        revision: *mut u64,
    ) -> i32;
    pub fn da_dbgeng_control_kdnet_close_ready(
        handle: *mut DA_DbgEngControlHandle,
        epoch: u64,
        breakpoint_revision: u64,
        ready: *mut u32,
    ) -> i32;
    pub fn da_dbgeng_session_wait_event(
        handle: *mut DA_DbgEngSessionHandle,
        epoch: u64,
        native_hresult: *mut i32,
    ) -> i32;
    pub fn da_dbgeng_session_state(
        handle: *mut DA_DbgEngSessionHandle,
        out: *mut DA_DbgEngState,
    ) -> i32;
    pub fn da_dbgeng_session_commit_launch(handle: *mut DA_DbgEngSessionHandle) -> i32;
    pub fn da_dbgeng_session_detach(handle: *mut DA_DbgEngSessionHandle) -> i32;
    pub fn da_dbgeng_abi_version(out: *mut DA_DbgEngVersion) -> i32;
    pub fn da_dbgeng_load_runtime(dbgeng_dir_utf8: *const c_char) -> i32;
    pub fn da_dbgeng_local_kernel_info(
        dbgeng_dir_utf8: *const c_char,
        out: *mut DA_DbgEngTextView,
    ) -> i32;
    pub fn da_dbgeng_session_open_kdnet(
        port: u16,
        key: *const c_char,
        attach_timeout_ms: u32,
        out_handle: *mut *mut DA_DbgEngSessionHandle,
    ) -> i32;
    pub fn da_dbgeng_release_view(owner: *mut c_void);
    pub fn da_dbgeng_last_error(
        buffer: *mut c_char,
        buffer_len: usize,
        required_len: *mut usize,
    ) -> i32;
    pub fn da_dbgeng_session_open_file(
        path_utf8: *const c_char,
        out_handle: *mut *mut DA_DbgEngSessionHandle,
    ) -> i32;
    pub fn da_dbgeng_session_open_input_handle(
        path_utf8: *const c_char,
        input_file: u64,
        out_handle: *mut *mut DA_DbgEngSessionHandle,
    ) -> i32;
    pub fn da_dbgeng_session_matches_input_file(
        handle: *mut DA_DbgEngSessionHandle,
        input_file: u64,
        matches: *mut u32,
    ) -> i32;
    pub fn da_dbgeng_session_process_instance(
        handle: *mut DA_DbgEngSessionHandle,
        pid: *mut u32,
        creation_time: *mut u64,
    ) -> i32;
    pub fn da_dbgeng_session_attach_process_mode(
        pid: u32,
        invasive: u32,
        out_handle: *mut *mut DA_DbgEngSessionHandle,
    ) -> i32;
    pub fn da_dbgeng_session_attach_process(
        pid: u32,
        out_handle: *mut *mut DA_DbgEngSessionHandle,
    ) -> i32;
    pub fn da_dbgeng_session_launch_process(
        command_line_utf8: *const c_char,
        out_handle: *mut *mut DA_DbgEngSessionHandle,
    ) -> i32;
    pub fn da_dbgeng_session_execute(
        handle: *mut DA_DbgEngSessionHandle,
        command_utf8: *const c_char,
        out: *mut DA_DbgEngTextView,
    ) -> i32;
    pub fn da_dbgeng_session_execute_to_file(
        handle: *mut DA_DbgEngSessionHandle,
        command_utf8: *const c_char,
        output_path_utf8: *const c_char,
        inline_byte_limit: u64,
        out: *mut DA_DbgEngArtifactResult,
    ) -> i32;
    pub fn da_dbgeng_session_add_symbols(
        handle: *mut DA_DbgEngSessionHandle,
        symbol_path_utf8: *const c_char,
        reload: i32,
        out: *mut DA_DbgEngTextView,
    ) -> i32;
    pub fn da_dbgeng_session_add_symbols_to_file(
        handle: *mut DA_DbgEngSessionHandle,
        symbol_path_utf8: *const c_char,
        reload: i32,
        output_path_utf8: *const c_char,
        inline_byte_limit: u64,
        out: *mut DA_DbgEngArtifactResult,
    ) -> i32;
    pub fn da_dbgeng_session_read_virtual(
        handle: *mut DA_DbgEngSessionHandle,
        address: u64,
        length: u32,
        out: *mut DA_DbgEngTextView,
    ) -> i32;
    pub fn da_dbgeng_session_close(handle: *mut DA_DbgEngSessionHandle) -> i32;
}

#[cfg(all(test, windows))]
#[test]
fn local_kernel_info_requires_an_absolute_runtime_directory() {
    for directory in [std::ptr::null(), c".".as_ptr()] {
        let mut view = DA_DbgEngTextView::default();
        let status = unsafe { da_dbgeng_local_kernel_info(directory, &mut view) };
        assert_eq!(status, DA_DBGENG_ERR_INVALID_ARGUMENT);
        assert!(view.owner.is_null());
    }
}
