#![cfg(windows)]

use dbgatlas_dbgeng::{DbgEngError, DbgEngSession};
use std::path::PathBuf;

#[test]
fn noninvasive_attach_to_missing_pid_preserves_failure_stage() {
    let missing = tempfile::tempdir().unwrap();
    let directories = [missing.path().to_owned()];
    let error = DbgEngSession::attach_with_runtimes(u32::MAX, &directories).unwrap_err();
    assert!(matches!(error, DbgEngError::RuntimeCandidatesFailed(_)));

    let system32 = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    let directories = [missing.path().to_owned(), system32.clone()];
    let error = DbgEngSession::attach_with_runtimes(u32::MAX, &directories).unwrap_err();
    let DbgEngError::SessionOpen { directory, source } = error else {
        panic!("expected the attach failure from the loaded runtime: {error}");
    };
    assert_eq!(directory, system32);
    let DbgEngError::Native { message, .. } = *source else {
        panic!("expected a native attach error: {source}");
    };
    // DbgEng can reject the PID immediately or while processing the initial event.
    assert!(
        message.contains("IDebugClient::AttachProcess")
            || message.contains("IDebugControl::WaitForEvent(noninvasive attach)"),
        "{message}"
    );
    assert!(message.contains("HRESULT 0x"), "{message}");
}
