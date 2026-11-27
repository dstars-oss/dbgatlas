use serde::{Deserialize, Serialize};
use std::path::Path;
use thiserror::Error;

mod interaction;
pub use interaction::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeVersion {
    pub abi_major: u32,
    pub abi_minor: u32,
    pub abi_patch: u32,
}

#[derive(Debug, Error)]
pub enum DbgEngError {
    #[error("native adapter is only available on Windows")]
    UnsupportedPlatform,
    #[error("execution succeeded; output unavailable: {0}; do not replay")]
    OutputAfterExecution(String),
    #[error("native call failed with status {status}: {message}")]
    Native { status: i32, message: String },
    #[error("native returned a null session handle")]
    NullSessionHandle,
    #[error("native returned a null text pointer")]
    NullText,
    #[error("debug file path must not be empty")]
    EmptyPath,
    #[error("attach pid must be greater than zero")]
    InvalidPid,
    #[error("debug file path must be valid UTF-8")]
    NonUtf8Path,
    #[error("DbgEng runtime directory must be valid UTF-8")]
    NonUtf8RuntimePath,
    #[error("DbgEng runtime candidates failed: {0}")]
    RuntimeCandidatesFailed(String),
    #[error("KDNET key file must contain four dot-separated base-36 numbers")]
    InvalidKdnetKey,
    #[error("could not read KDNET key file: {0}")]
    KdnetKeyFile(#[source] std::io::Error),
    #[error("debug command must not be empty")]
    EmptyCommand,
    #[error("symbol path must not be empty")]
    EmptySymbolPath,
    #[error("memory read length must be greater than zero")]
    EmptyMemoryRead,
    #[error("input contains interior nul byte")]
    InteriorNul(#[from] std::ffi::NulError),
    #[error("artifact I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactCommandOutput {
    pub preview: String,
    pub full_byte_len: u64,
    pub inline_byte_limit: u64,
    pub truncated: bool,
}

#[cfg(windows)]
#[derive(Debug)]
pub struct DbgEngSession {
    handle: *mut dbgatlas_dbgeng_sys::DA_DbgEngSessionHandle,
}

#[cfg(not(windows))]
#[derive(Debug)]
pub struct DbgEngSession {
    _private: (),
}

#[derive(Clone, Debug)]
pub struct EngineState {
    pub target_state: u32,
    pub process_id: u32,
    pub thread_id: Option<u32>,
    pub frame_index: Option<u32>,
}

impl DbgEngSession {
    #[cfg(windows)]
    pub fn open_kdnet(
        port: u16,
        key_file: &Path,
        attach_timeout_ms: u32,
        dbgeng_dirs: &[std::path::PathBuf],
    ) -> Result<Self, DbgEngError> {
        use std::io::Read;

        let mut key = String::new();
        std::fs::File::open(key_file)
            .and_then(|file| file.take(128).read_to_string(&mut key))
            .map_err(DbgEngError::KdnetKeyFile)?;
        let key = key.trim_start_matches('\u{feff}').trim();
        let parts = key.split('.');
        if parts.clone().count() != 4
            || !parts.clone().all(|part| {
                !part.is_empty()
                    && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
                    && u64::from_str_radix(part, 36).is_ok()
            })
        {
            return Err(DbgEngError::InvalidKdnetKey);
        }
        let key = std::ffi::CString::new(key)?;
        if dbgeng_dirs.is_empty() {
            load_runtime(None)?;
        } else {
            let mut errors = Vec::new();
            for dir in dbgeng_dirs {
                match load_runtime(Some(dir)) {
                    Ok(()) => break,
                    Err(error) => errors.push(format!("{}: {error}", dir.display())),
                }
            }
            if errors.len() == dbgeng_dirs.len() {
                return Err(DbgEngError::RuntimeCandidatesFailed(errors.join("; ")));
            }
        }
        let mut handle = std::ptr::null_mut();
        let status = unsafe {
            dbgatlas_dbgeng_sys::da_dbgeng_session_open_kdnet(
                port,
                key.as_ptr(),
                attach_timeout_ms,
                &mut handle,
            )
        };
        session_from_status(handle, status)
    }

    #[cfg(not(windows))]
    pub fn open_kdnet(
        _port: u16,
        _key_file: &Path,
        _attach_timeout_ms: u32,
        _dbgeng_dirs: &[std::path::PathBuf],
    ) -> Result<Self, DbgEngError> {
        Err(DbgEngError::UnsupportedPlatform)
    }

    /// Commit a launch only after the execution owner has durably registered its target.
    pub fn commit_launch(&self) -> Result<(), DbgEngError> {
        #[cfg(windows)]
        {
            status_to_result(unsafe {
                dbgatlas_dbgeng_sys::da_dbgeng_session_commit_launch(self.handle)
            })
        }
        #[cfg(not(windows))]
        {
            Err(DbgEngError::UnsupportedPlatform)
        }
    }

    pub fn state(&self) -> Result<(u32, u32), DbgEngError> {
        let s = self.engine_state()?;
        Ok((s.target_state, s.process_id))
    }

    #[cfg(windows)]
    pub fn matches_input_file(&self, file: &std::fs::File) -> Result<bool, DbgEngError> {
        use std::os::windows::io::AsRawHandle;
        let mut matches = 0;
        status_to_result(unsafe {
            dbgatlas_dbgeng_sys::da_dbgeng_session_matches_input_file(
                self.handle,
                file.as_raw_handle() as usize as u64,
                &mut matches,
            )
        })?;
        Ok(matches != 0)
    }

    pub fn process_instance(&self) -> Result<Option<(u32, u64)>, DbgEngError> {
        #[cfg(windows)]
        {
            let (mut pid, mut created) = (0, 0);
            status_to_result(unsafe {
                dbgatlas_dbgeng_sys::da_dbgeng_session_process_instance(
                    self.handle,
                    &mut pid,
                    &mut created,
                )
            })?;
            Ok((pid != 0 && created != 0).then_some((pid, created)))
        }
        #[cfg(not(windows))]
        Err(DbgEngError::UnsupportedPlatform)
    }
    #[cfg(windows)]
    pub fn engine_state(&self) -> Result<EngineState, DbgEngError> {
        let mut state = dbgatlas_dbgeng_sys::DA_DbgEngState {
            struct_size: size_of::<dbgatlas_dbgeng_sys::DA_DbgEngState>() as u32,
            ..Default::default()
        };
        status_to_result(unsafe {
            dbgatlas_dbgeng_sys::da_dbgeng_session_state(self.handle, &mut state)
        })?;
        Ok(EngineState {
            target_state: state.target_state,
            process_id: state.process_id,
            thread_id: (state.thread_id != u32::MAX).then_some(state.thread_id),
            frame_index: (state.frame_index != u32::MAX).then_some(state.frame_index),
        })
    }
    #[cfg(not(windows))]
    pub fn engine_state(&self) -> Result<EngineState, DbgEngError> {
        Err(DbgEngError::UnsupportedPlatform)
    }

    #[cfg(windows)]
    pub fn close(&mut self) -> Result<(), DbgEngError> {
        if self.handle.is_null() {
            return Ok(());
        }
        status_to_result(unsafe { dbgatlas_dbgeng_sys::da_dbgeng_session_detach(self.handle) })?;
        status_to_result(unsafe { dbgatlas_dbgeng_sys::da_dbgeng_session_close(self.handle) })?;
        self.handle = std::ptr::null_mut();
        Ok(())
    }
    #[cfg(not(windows))]
    pub fn close(&mut self) -> Result<(), DbgEngError> {
        Err(DbgEngError::UnsupportedPlatform)
    }
    #[cfg(windows)]
    pub fn open_file(
        path: impl AsRef<Path>,
        dbgeng_dir: Option<&Path>,
    ) -> Result<Self, DbgEngError> {
        load_runtime(dbgeng_dir)?;
        let path = path_to_cstring(path.as_ref())?;
        let mut handle = std::ptr::null_mut();
        let status =
            unsafe { dbgatlas_dbgeng_sys::da_dbgeng_session_open_file(path.as_ptr(), &mut handle) };
        session_from_status(handle, status)
    }

    #[cfg(windows)]
    pub fn open_file_with_runtimes(
        path: impl AsRef<Path>,
        dbgeng_dirs: &[std::path::PathBuf],
    ) -> Result<Self, DbgEngError> {
        Self::open_input_with_runtimes(path.as_ref(), None, dbgeng_dirs)
    }

    #[cfg(windows)]
    pub fn open_input_with_runtimes(
        path: &Path,
        file: Option<&std::fs::File>,
        dbgeng_dirs: &[std::path::PathBuf],
    ) -> Result<Self, DbgEngError> {
        use std::os::windows::io::AsRawHandle;
        let path = path_to_cstring(path)?;
        let open = || {
            let mut handle = std::ptr::null_mut();
            let status = unsafe {
                match file {
                    Some(file) => dbgatlas_dbgeng_sys::da_dbgeng_session_open_input_handle(
                        path.as_ptr(),
                        file.as_raw_handle() as usize as u64,
                        &mut handle,
                    ),
                    None => {
                        dbgatlas_dbgeng_sys::da_dbgeng_session_open_file(path.as_ptr(), &mut handle)
                    }
                }
            };
            session_from_status(handle, status)
        };
        if dbgeng_dirs.is_empty() {
            load_runtime(None)?;
            return open();
        }

        let mut errors = Vec::new();
        for dbgeng_dir in dbgeng_dirs {
            match load_runtime(Some(dbgeng_dir.as_path())) {
                Ok(()) => {
                    return open().map_err(|error| {
                        DbgEngError::RuntimeCandidatesFailed(format!(
                            "{}: {error}",
                            dbgeng_dir.display()
                        ))
                    });
                }
                Err(error) => errors.push(format!("{}: {error}", dbgeng_dir.display())),
            }
        }
        Err(DbgEngError::RuntimeCandidatesFailed(errors.join("; ")))
    }

    #[cfg(not(windows))]
    pub fn open_file(
        path: impl AsRef<Path>,
        _dbgeng_dir: Option<&Path>,
    ) -> Result<Self, DbgEngError> {
        path_to_cstring(path.as_ref())?;
        Err(DbgEngError::UnsupportedPlatform)
    }

    #[cfg(not(windows))]
    pub fn open_file_with_runtimes(
        path: impl AsRef<Path>,
        _dbgeng_dirs: &[std::path::PathBuf],
    ) -> Result<Self, DbgEngError> {
        path_to_cstring(path.as_ref())?;
        Err(DbgEngError::UnsupportedPlatform)
    }

    #[cfg(windows)]
    pub fn attach(pid: u32) -> Result<Self, DbgEngError> {
        Self::attach_with_runtime(pid, None)
    }

    #[cfg(not(windows))]
    pub fn attach(pid: u32) -> Result<Self, DbgEngError> {
        Self::attach_with_runtime(pid, None)
    }

    #[cfg(windows)]
    pub fn attach_with_runtime(pid: u32, dbgeng_dir: Option<&Path>) -> Result<Self, DbgEngError> {
        if pid == 0 {
            return Err(DbgEngError::InvalidPid);
        }
        load_runtime(dbgeng_dir)?;
        let mut handle = std::ptr::null_mut();
        let status =
            unsafe { dbgatlas_dbgeng_sys::da_dbgeng_session_attach_process(pid, &mut handle) };
        session_from_status(handle, status)
    }

    pub fn attach_with_runtimes(
        pid: u32,
        dbgeng_dirs: &[std::path::PathBuf],
    ) -> Result<Self, DbgEngError> {
        Self::attach_mode_with_runtimes(pid, false, dbgeng_dirs)
    }

    #[cfg(windows)]
    pub fn attach_mode_with_runtimes(
        pid: u32,
        invasive: bool,
        dbgeng_dirs: &[std::path::PathBuf],
    ) -> Result<Self, DbgEngError> {
        if pid == 0 {
            return Err(DbgEngError::InvalidPid);
        }
        if dbgeng_dirs.is_empty() {
            load_runtime(None)?;
            let mut handle = std::ptr::null_mut();
            let status = unsafe {
                dbgatlas_dbgeng_sys::da_dbgeng_session_attach_process_mode(
                    pid,
                    u32::from(invasive),
                    &mut handle,
                )
            };
            return session_from_status(handle, status);
        }

        let mut errors = Vec::new();
        for dbgeng_dir in dbgeng_dirs {
            match load_runtime(Some(dbgeng_dir.as_path())) {
                Ok(()) => {
                    let mut handle = std::ptr::null_mut();
                    let status = unsafe {
                        dbgatlas_dbgeng_sys::da_dbgeng_session_attach_process_mode(
                            pid,
                            u32::from(invasive),
                            &mut handle,
                        )
                    };
                    return session_from_status(handle, status).map_err(|error| {
                        DbgEngError::RuntimeCandidatesFailed(format!(
                            "{}: {error}",
                            dbgeng_dir.display()
                        ))
                    });
                }
                Err(error) => errors.push(format!("{}: {error}", dbgeng_dir.display())),
            }
        }
        Err(DbgEngError::RuntimeCandidatesFailed(errors.join("; ")))
    }

    #[cfg(not(windows))]
    pub fn attach_with_runtime(pid: u32, _dbgeng_dir: Option<&Path>) -> Result<Self, DbgEngError> {
        if pid == 0 {
            return Err(DbgEngError::InvalidPid);
        }
        Err(DbgEngError::UnsupportedPlatform)
    }

    #[cfg(not(windows))]
    pub fn attach_mode_with_runtimes(
        pid: u32,
        _invasive: bool,
        _dbgeng_dirs: &[std::path::PathBuf],
    ) -> Result<Self, DbgEngError> {
        if pid == 0 {
            return Err(DbgEngError::InvalidPid);
        }
        Err(DbgEngError::UnsupportedPlatform)
    }

    #[cfg(windows)]
    pub fn launch(
        executable: impl AsRef<Path>,
        args: &[String],
        dbgeng_dir: Option<&Path>,
    ) -> Result<Self, DbgEngError> {
        load_runtime(dbgeng_dir)?;
        let command_line = launch_command_line(executable.as_ref(), args)?;
        let command_line = std::ffi::CString::new(command_line)?;
        let mut handle = std::ptr::null_mut();
        let status = unsafe {
            dbgatlas_dbgeng_sys::da_dbgeng_session_launch_process(
                command_line.as_ptr(),
                &mut handle,
            )
        };
        session_from_status(handle, status)
    }

    #[cfg(windows)]
    pub fn launch_with_runtimes(
        executable: impl AsRef<Path>,
        args: &[String],
        dbgeng_dirs: &[std::path::PathBuf],
    ) -> Result<Self, DbgEngError> {
        let executable = executable.as_ref();
        let command_line = launch_command_line(executable, args)?;
        let command_line = std::ffi::CString::new(command_line)?;
        if dbgeng_dirs.is_empty() {
            load_runtime(None)?;
            let mut handle = std::ptr::null_mut();
            let status = unsafe {
                dbgatlas_dbgeng_sys::da_dbgeng_session_launch_process(
                    command_line.as_ptr(),
                    &mut handle,
                )
            };
            return session_from_status(handle, status);
        }

        let mut errors = Vec::new();
        for dbgeng_dir in dbgeng_dirs {
            match load_runtime(Some(dbgeng_dir.as_path())) {
                Ok(()) => {
                    let mut handle = std::ptr::null_mut();
                    let status = unsafe {
                        dbgatlas_dbgeng_sys::da_dbgeng_session_launch_process(
                            command_line.as_ptr(),
                            &mut handle,
                        )
                    };
                    return session_from_status(handle, status).map_err(|error| {
                        DbgEngError::RuntimeCandidatesFailed(format!(
                            "{}: {error}",
                            dbgeng_dir.display()
                        ))
                    });
                }
                Err(error) => errors.push(format!("{}: {error}", dbgeng_dir.display())),
            }
        }
        Err(DbgEngError::RuntimeCandidatesFailed(errors.join("; ")))
    }

    #[cfg(not(windows))]
    pub fn launch(
        executable: impl AsRef<Path>,
        args: &[String],
        _dbgeng_dir: Option<&Path>,
    ) -> Result<Self, DbgEngError> {
        launch_command_line(executable.as_ref(), args)?;
        Err(DbgEngError::UnsupportedPlatform)
    }

    #[cfg(not(windows))]
    pub fn launch_with_runtimes(
        executable: impl AsRef<Path>,
        args: &[String],
        _dbgeng_dirs: &[std::path::PathBuf],
    ) -> Result<Self, DbgEngError> {
        launch_command_line(executable.as_ref(), args)?;
        Err(DbgEngError::UnsupportedPlatform)
    }

    #[cfg(windows)]
    pub fn execute(&self, command: &str) -> Result<String, DbgEngError> {
        let command = command_to_cstring(command)?;
        let mut view = dbgatlas_dbgeng_sys::DA_DbgEngTextView::default();
        let status = unsafe {
            dbgatlas_dbgeng_sys::da_dbgeng_session_execute(self.handle, command.as_ptr(), &mut view)
        };
        status_to_result(status)?;
        text_view_to_string(view)
    }

    #[cfg(windows)]
    pub fn execute_to_artifact(
        &self,
        command: &str,
        output_path: &Path,
        inline_byte_limit: usize,
    ) -> Result<ArtifactCommandOutput, DbgEngError> {
        let command = command_to_cstring(command)?;
        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut part_name = output_path.as_os_str().to_os_string();
        part_name.push(".part");
        let part_path = std::path::PathBuf::from(part_name);
        let _ = std::fs::remove_file(&part_path);
        let part_path_c = path_to_cstring(&part_path)?;
        let mut result = dbgatlas_dbgeng_sys::DA_DbgEngArtifactResult {
            struct_size: std::mem::size_of::<dbgatlas_dbgeng_sys::DA_DbgEngArtifactResult>() as u32,
            ..Default::default()
        };
        let status = unsafe {
            dbgatlas_dbgeng_sys::da_dbgeng_session_execute_to_file(
                self.handle,
                command.as_ptr(),
                part_path_c.as_ptr(),
                inline_byte_limit as u64,
                &mut result,
            )
        };
        if let Err(error) = status_to_result(status) {
            // A failed or canceled native command may already have emitted useful
            // output. Keep its .part file for recovery/audit; never imply success.
            return Err(error);
        }
        let preview = match text_view_to_string(result.preview) {
            Ok(preview) => preview,
            Err(error) => {
                let _ = std::fs::remove_file(&part_path);
                return Err(DbgEngError::OutputAfterExecution(error.to_string()));
            }
        };
        let actual_len = std::fs::metadata(&part_path)
            .map_err(|e| DbgEngError::OutputAfterExecution(e.to_string()))?
            .len();
        if actual_len != result.full_byte_len {
            let _ = std::fs::remove_file(&part_path);
            return Err(DbgEngError::OutputAfterExecution(
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "native artifact length mismatch: reported {}, actual {actual_len}",
                        result.full_byte_len
                    ),
                )
                .to_string(),
            ));
        }
        if let Err(error) = std::fs::rename(&part_path, output_path) {
            let _ = std::fs::remove_file(&part_path);
            return Err(DbgEngError::OutputAfterExecution(error.to_string()));
        }
        Ok(ArtifactCommandOutput {
            preview,
            full_byte_len: result.full_byte_len,
            inline_byte_limit: result.inline_byte_limit,
            truncated: result.truncated != 0,
        })
    }

    #[cfg(not(windows))]
    pub fn execute(&self, command: &str) -> Result<String, DbgEngError> {
        command_to_cstring(command)?;
        Err(DbgEngError::UnsupportedPlatform)
    }

    #[cfg(not(windows))]
    pub fn execute_to_artifact(
        &self,
        command: &str,
        _output_path: &Path,
        _inline_byte_limit: usize,
    ) -> Result<ArtifactCommandOutput, DbgEngError> {
        command_to_cstring(command)?;
        Err(DbgEngError::UnsupportedPlatform)
    }

    #[cfg(windows)]
    pub fn add_symbols(&self, symbol_path: &str, reload: bool) -> Result<String, DbgEngError> {
        let symbol_path = symbol_path_to_cstring(symbol_path)?;
        let mut view = dbgatlas_dbgeng_sys::DA_DbgEngTextView::default();
        let status = unsafe {
            dbgatlas_dbgeng_sys::da_dbgeng_session_add_symbols(
                self.handle,
                symbol_path.as_ptr(),
                i32::from(reload),
                &mut view,
            )
        };
        status_to_result(status)?;
        text_view_to_string(view)
    }

    #[cfg(windows)]
    pub fn add_symbols_to_artifact(
        &self,
        symbol_path: &str,
        reload: bool,
        output_path: &Path,
        inline_byte_limit: usize,
    ) -> Result<ArtifactCommandOutput, DbgEngError> {
        let symbol_path = symbol_path_to_cstring(symbol_path)?;
        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut part_name = output_path.as_os_str().to_os_string();
        part_name.push(".part");
        let part_path = std::path::PathBuf::from(part_name);
        let _ = std::fs::remove_file(&part_path);
        let part_path_c = path_to_cstring(&part_path)?;
        let mut result = dbgatlas_dbgeng_sys::DA_DbgEngArtifactResult {
            struct_size: std::mem::size_of::<dbgatlas_dbgeng_sys::DA_DbgEngArtifactResult>() as u32,
            ..Default::default()
        };
        let status = unsafe {
            dbgatlas_dbgeng_sys::da_dbgeng_session_add_symbols_to_file(
                self.handle,
                symbol_path.as_ptr(),
                i32::from(reload),
                part_path_c.as_ptr(),
                inline_byte_limit as u64,
                &mut result,
            )
        };
        if let Err(error) = status_to_result(status) {
            let _ = std::fs::remove_file(&part_path);
            return Err(error);
        }
        let preview = match text_view_to_string(result.preview) {
            Ok(preview) => preview,
            Err(error) => {
                let _ = std::fs::remove_file(&part_path);
                return Err(DbgEngError::OutputAfterExecution(error.to_string()));
            }
        };
        let actual_len = std::fs::metadata(&part_path)
            .map_err(|e| DbgEngError::OutputAfterExecution(e.to_string()))?
            .len();
        if actual_len != result.full_byte_len {
            let _ = std::fs::remove_file(&part_path);
            return Err(DbgEngError::OutputAfterExecution(
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "native artifact length mismatch: reported {}, actual {actual_len}",
                        result.full_byte_len
                    ),
                )
                .to_string(),
            ));
        }
        if let Err(error) = std::fs::rename(&part_path, output_path) {
            let _ = std::fs::remove_file(&part_path);
            return Err(DbgEngError::OutputAfterExecution(error.to_string()));
        }
        Ok(ArtifactCommandOutput {
            preview,
            full_byte_len: result.full_byte_len,
            inline_byte_limit: result.inline_byte_limit,
            truncated: result.truncated != 0,
        })
    }

    #[cfg(not(windows))]
    pub fn add_symbols(&self, symbol_path: &str, _reload: bool) -> Result<String, DbgEngError> {
        symbol_path_to_cstring(symbol_path)?;
        Err(DbgEngError::UnsupportedPlatform)
    }

    #[cfg(not(windows))]
    pub fn add_symbols_to_artifact(
        &self,
        symbol_path: &str,
        _reload: bool,
        _output_path: &Path,
        _inline_byte_limit: usize,
    ) -> Result<ArtifactCommandOutput, DbgEngError> {
        symbol_path_to_cstring(symbol_path)?;
        Err(DbgEngError::UnsupportedPlatform)
    }

    #[cfg(windows)]
    pub fn read_memory(&self, address: u64, length: u32) -> Result<Vec<u8>, DbgEngError> {
        if length == 0 {
            return Err(DbgEngError::EmptyMemoryRead);
        }
        let mut view = dbgatlas_dbgeng_sys::DA_DbgEngTextView::default();
        let status = unsafe {
            dbgatlas_dbgeng_sys::da_dbgeng_session_read_virtual(
                self.handle,
                address,
                length,
                &mut view,
            )
        };
        status_to_result(status)?;
        text_view_to_bytes(view)
    }

    #[cfg(not(windows))]
    pub fn read_memory(&self, _address: u64, length: u32) -> Result<Vec<u8>, DbgEngError> {
        if length == 0 {
            return Err(DbgEngError::EmptyMemoryRead);
        }
        Err(DbgEngError::UnsupportedPlatform)
    }
}

#[cfg(windows)]
impl Drop for DbgEngSession {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                let _ = dbgatlas_dbgeng_sys::da_dbgeng_session_close(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Read the local live kernel's native target description and release the debugger.
#[cfg(windows)]
pub fn local_kernel_info(dbgeng_dir: &Path) -> Result<String, DbgEngError> {
    let dir = runtime_path_to_cstring(&dbgeng_dir.canonicalize()?)?;
    let mut view = dbgatlas_dbgeng_sys::DA_DbgEngTextView::default();
    status_to_result(unsafe {
        dbgatlas_dbgeng_sys::da_dbgeng_local_kernel_info(dir.as_ptr(), &mut view)
    })?;
    text_view_to_string(view)
}

#[cfg(windows)]
pub fn native_version() -> Result<NativeVersion, DbgEngError> {
    let mut version = dbgatlas_dbgeng_sys::DA_DbgEngVersion {
        struct_size: size_of::<dbgatlas_dbgeng_sys::DA_DbgEngVersion>() as u32,
        ..Default::default()
    };
    let status = unsafe { dbgatlas_dbgeng_sys::da_dbgeng_abi_version(&mut version) };
    status_to_result(status)?;
    Ok(NativeVersion {
        abi_major: version.abi_major,
        abi_minor: version.abi_minor,
        abi_patch: version.abi_patch,
    })
}

#[cfg(not(windows))]
pub fn native_version() -> Result<NativeVersion, DbgEngError> {
    Err(DbgEngError::UnsupportedPlatform)
}

#[cfg(windows)]
fn status_to_result(status: i32) -> Result<(), DbgEngError> {
    if status == dbgatlas_dbgeng_sys::DA_DBGENG_OK {
        return Ok(());
    }
    Err(DbgEngError::Native {
        status,
        message: last_error(),
    })
}

#[cfg(windows)]
fn session_from_status(
    handle: *mut dbgatlas_dbgeng_sys::DA_DbgEngSessionHandle,
    status: i32,
) -> Result<DbgEngSession, DbgEngError> {
    status_to_result(status)?;
    if handle.is_null() {
        return Err(DbgEngError::NullSessionHandle);
    }
    Ok(DbgEngSession { handle })
}

#[cfg(windows)]
fn text_view_to_string(
    view: dbgatlas_dbgeng_sys::DA_DbgEngTextView,
) -> Result<String, DbgEngError> {
    Ok(String::from_utf8_lossy(&text_view_to_bytes(view)?).into_owned())
}

#[cfg(windows)]
fn text_view_to_bytes(
    view: dbgatlas_dbgeng_sys::DA_DbgEngTextView,
) -> Result<Vec<u8>, DbgEngError> {
    use std::slice;

    if view.data.is_null() && view.len > 0 {
        release_view(view.owner);
        return Err(DbgEngError::NullText);
    }

    let bytes = if view.len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(view.data.cast::<u8>(), view.len) }
    };
    let bytes = bytes.to_vec();
    release_view(view.owner);
    Ok(bytes)
}

#[cfg(windows)]
fn release_view(owner: *mut std::ffi::c_void) {
    if !owner.is_null() {
        unsafe { dbgatlas_dbgeng_sys::da_dbgeng_release_view(owner) };
    }
}

#[cfg(windows)]
fn load_runtime(dbgeng_dir: Option<&Path>) -> Result<(), DbgEngError> {
    let runtime = match dbgeng_dir {
        Some(path) => Some(runtime_path_to_cstring(path)?),
        None => None,
    };
    let ptr = runtime
        .as_ref()
        .map(|path| path.as_ptr())
        .unwrap_or(std::ptr::null());
    let status = unsafe { dbgatlas_dbgeng_sys::da_dbgeng_load_runtime(ptr) };
    status_to_result(status)
}

#[cfg(windows)]
fn last_error() -> String {
    let mut required = 0usize;
    let _ = unsafe {
        dbgatlas_dbgeng_sys::da_dbgeng_last_error(std::ptr::null_mut(), 0, &mut required)
    };
    let len = required.max(1);
    let mut buffer = vec![0u8; len];
    let mut second_required = 0usize;
    let status = unsafe {
        dbgatlas_dbgeng_sys::da_dbgeng_last_error(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut second_required,
        )
    };
    if status != dbgatlas_dbgeng_sys::DA_DBGENG_OK {
        return format!("da_dbgeng_last_error failed with status {status}");
    }
    let nul = buffer
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..nul]).into_owned()
}

fn path_to_cstring(path: &Path) -> Result<std::ffi::CString, DbgEngError> {
    if path.as_os_str().is_empty() {
        return Err(DbgEngError::EmptyPath);
    }
    let path = path.as_os_str().to_str().ok_or(DbgEngError::NonUtf8Path)?;
    std::ffi::CString::new(path).map_err(Into::into)
}

fn runtime_path_to_cstring(path: &Path) -> Result<std::ffi::CString, DbgEngError> {
    if path.as_os_str().is_empty() {
        return Err(DbgEngError::EmptyPath);
    }
    let path = path
        .as_os_str()
        .to_str()
        .ok_or(DbgEngError::NonUtf8RuntimePath)?;
    std::ffi::CString::new(path).map_err(Into::into)
}

fn command_to_cstring(command: &str) -> Result<std::ffi::CString, DbgEngError> {
    if command.trim().is_empty() {
        return Err(DbgEngError::EmptyCommand);
    }
    std::ffi::CString::new(command).map_err(Into::into)
}

fn symbol_path_to_cstring(symbol_path: &str) -> Result<std::ffi::CString, DbgEngError> {
    if symbol_path.trim().is_empty() {
        return Err(DbgEngError::EmptySymbolPath);
    }
    std::ffi::CString::new(symbol_path).map_err(Into::into)
}

fn launch_command_line(executable: &Path, args: &[String]) -> Result<String, DbgEngError> {
    if executable.as_os_str().is_empty() {
        return Err(DbgEngError::EmptyPath);
    }
    let executable = executable
        .as_os_str()
        .to_str()
        .ok_or(DbgEngError::NonUtf8Path)?;
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(quote_windows_arg(executable));
    for arg in args {
        parts.push(quote_windows_arg(arg));
    }
    Ok(parts.join(" "))
}

fn quote_windows_arg(arg: &str) -> String {
    if arg.is_empty() || arg.chars().any(|ch| matches!(ch, ' ' | '\t' | '"')) {
        let mut quoted = String::with_capacity(arg.len() + 2);
        quoted.push('"');
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            if ch == '\\' {
                backslashes += 1;
            } else if ch == '"' {
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            } else {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                quoted.push(ch);
                backslashes = 0;
            }
        }
        quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
        quoted.push('"');
        quoted
    } else {
        arg.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    fn dbgeng_session_test_guard() -> std::sync::MutexGuard<'static, ()> {
        static DBGENG_SESSION_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        DBGENG_SESSION_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(windows)]
    #[test]
    fn native_version_is_readable() {
        let version = native_version().unwrap();
        assert_eq!(version.abi_major, 0);
    }

    #[cfg(not(windows))]
    #[test]
    fn native_version_reports_unsupported_platform() {
        assert!(matches!(
            native_version(),
            Err(DbgEngError::UnsupportedPlatform)
        ));
    }

    #[test]
    fn rejects_empty_file_path() {
        assert!(matches!(
            DbgEngSession::open_file(std::path::PathBuf::new(), None),
            Err(DbgEngError::EmptyPath)
        ));
    }

    #[test]
    fn rejects_file_path_with_nul() {
        assert!(matches!(
            DbgEngSession::open_file(std::path::PathBuf::from("bad\0path"), None),
            Err(DbgEngError::InteriorNul(_))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn rejects_non_utf8_file_path() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        let path = std::path::PathBuf::from(OsString::from_wide(&[0xD800]));
        assert!(matches!(
            DbgEngSession::open_file(path, None),
            Err(DbgEngError::NonUtf8Path)
        ));
    }

    #[test]
    fn rejects_empty_debug_command() {
        assert!(matches!(
            command_to_cstring("  "),
            Err(DbgEngError::EmptyCommand)
        ));
    }

    #[test]
    fn rejects_empty_symbol_path() {
        assert!(matches!(
            symbol_path_to_cstring("  "),
            Err(DbgEngError::EmptySymbolPath)
        ));
    }

    #[test]
    fn rejects_zero_attach_pid() {
        assert!(matches!(
            DbgEngSession::attach(0),
            Err(DbgEngError::InvalidPid)
        ));
    }

    #[test]
    fn launch_command_line_quotes_windows_args() {
        let args = vec![
            "--plain".to_string(),
            "two words".to_string(),
            r#"quoted"value"#.to_string(),
            r#"trail\"#.to_string(),
        ];
        let command_line =
            launch_command_line(Path::new(r"C:\Program Files\App\app.exe"), &args).unwrap();
        assert_eq!(
            command_line,
            r#""C:\Program Files\App\app.exe" --plain "two words" "quoted\"value" trail\"#
        );
    }

    #[test]
    fn rejects_zero_memory_read_length() {
        #[cfg(windows)]
        let session = DbgEngSession {
            handle: std::ptr::NonNull::dangling().as_ptr(),
        };
        #[cfg(not(windows))]
        let session = DbgEngSession { _private: () };

        assert!(matches!(
            session.read_memory(0x1000, 0),
            Err(DbgEngError::EmptyMemoryRead)
        ));
        std::mem::forget(session);
    }

    #[test]
    fn rejects_debug_command_with_nul() {
        assert!(matches!(
            command_to_cstring(".echo bad\0command"),
            Err(DbgEngError::InteriorNul(_))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn opening_missing_file_reports_native_failure() {
        let _guard = dbgeng_session_test_guard();
        let error = DbgEngSession::open_file("dbgatlas-missing-sample.dmp", None).unwrap_err();
        assert!(matches!(error, DbgEngError::Native { .. }));
    }

    #[cfg(windows)]
    #[test]
    fn opens_minidump_executes_command_adds_symbols_and_reads_memory() {
        let _guard = dbgeng_session_test_guard();
        let marker = Box::new(0x1122_3344_5566_7788u64);
        let marker_address = (&*marker as *const u64) as u64;
        let temp = tempfile::tempdir().unwrap();
        let dump_path = temp.path().join("self.dmp");
        write_current_process_minidump(&dump_path);

        let session = DbgEngSession::open_file(&dump_path, None).unwrap();
        let output = session.execute(".echo dbgatlas-probe").unwrap();
        assert!(output.contains("dbgatlas-probe"));
        let artifact_path = temp.path().join("command.txt");
        let captured = session
            .execute_to_artifact(".echo dbgatlas-artifact-probe", &artifact_path, 8)
            .unwrap();
        assert!(captured.truncated);
        assert!(captured.preview.len() <= 8);
        let full = std::fs::read_to_string(artifact_path).unwrap();
        assert!(full.contains("dbgatlas-artifact-probe"));
        assert_eq!(captured.full_byte_len, full.len() as u64);

        let symbol_output = session.add_symbols(r"cache*C:\symbols", false).unwrap();
        assert!(symbol_output.contains("symbol path appended"));
        let symbol_artifact_path = temp.path().join("symbols.txt");
        let symbol_artifact = session
            .add_symbols_to_artifact(r"cache*C:\symbols", false, &symbol_artifact_path, 8)
            .unwrap();
        assert!(symbol_artifact.truncated);
        assert_eq!(symbol_artifact.preview, "symbol p");
        assert_eq!(
            std::fs::read_to_string(symbol_artifact_path).unwrap(),
            "symbol path appended\n"
        );

        let bytes = session
            .read_memory(marker_address, size_of::<u64>() as u32)
            .unwrap();
        assert_eq!(bytes, (*marker).to_le_bytes());

        let control = session
            .enable_interaction(&temp.path().join("events.log"))
            .unwrap();
        let first = session.begin_activity(ActivityKind::Command).unwrap();
        assert!(session.begin_activity(ActivityKind::Command).is_err());
        session.execute(".echo first-epoch").unwrap();
        assert_eq!(session.end_activity(first).unwrap(), 0);
        let second = session.begin_activity(ActivityKind::Command).unwrap();
        assert!(second > first);
        let late = control.clone();
        std::thread::spawn(move || {
            assert!(late.interrupt(first, InterruptKind::Passive).is_err());
            assert!(late.interrupt(second, InterruptKind::Active).is_err());
        })
        .join()
        .unwrap();
        assert!(
            session
                .execute(".echo successor-unaffected")
                .unwrap()
                .contains("successor-unaffected")
        );
        assert_eq!(session.end_activity(second).unwrap(), 0);
        // Closing the COM owner must invalidate borrowed control pointers even if
        // another thread retains the safe interrupt handle.
        let racing = control.clone();
        let reader = std::thread::spawn(move || {
            for _ in 0..100 {
                assert!(racing.interrupt(first, InterruptKind::Passive).is_err());
                racing.read_events().unwrap();
            }
        });
        drop(session);
        reader.join().unwrap();
        assert!(control.interrupt(second, InterruptKind::Passive).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn attach_close_does_not_terminate_target_process() {
        let _guard = dbgeng_session_test_guard();
        let mut child = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .spawn()
            .unwrap();

        let session = DbgEngSession::attach(child.id()).unwrap();
        let output = session.execute(".echo attached").unwrap();
        assert!(output.contains("attached"));
        drop(session);

        assert!(child.try_wait().unwrap().is_none());
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(windows)]
    #[test]
    fn launch_process_waits_for_initial_event() {
        let _guard = dbgeng_session_test_guard();
        let comspec = std::env::var_os("ComSpec")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        let args = vec!["/C".to_string(), "exit 0".to_string()];

        let session = DbgEngSession::launch(comspec, &args, None).unwrap();
        let output = session.execute("|").unwrap();
        assert!(
            !output.contains("does not have a current process or thread"),
            "{output}"
        );
    }

    #[cfg(windows)]
    fn write_current_process_minidump(path: &std::path::Path) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Diagnostics::Debug::{
            MiniDumpWithFullMemory, MiniDumpWriteDump,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId};

        let file = std::fs::File::create(path).unwrap();
        let ok = unsafe {
            MiniDumpWriteDump(
                GetCurrentProcess(),
                GetCurrentProcessId(),
                file.as_raw_handle(),
                MiniDumpWithFullMemory,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_ne!(ok, 0, "MiniDumpWriteDump failed");
    }
}
