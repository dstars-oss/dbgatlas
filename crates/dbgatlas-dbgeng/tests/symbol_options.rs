#![cfg(windows)]

use dbgatlas_dbgeng::DbgEngSession;
use std::path::PathBuf;

#[test]
fn new_session_enables_symopt_no_prompts() {
    let system_root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
    let cmd_exe = system_root.join("System32").join("cmd.exe");
    let system32 = system_root.join("System32");
    let mut session = DbgEngSession::launch_with_runtimes(
        &cmd_exe,
        &["/c".to_string(), "exit".to_string(), "0".to_string()],
        &[system32],
    )
    .expect("launch cmd.exe under DbgEng");

    let output = session.execute(".symopt").expect("query .symopt");
    let _ = session.close();

    assert!(
        output.contains("SYMOPT_NO_PROMPTS") || output.contains("0x80000"),
        "expected SYMOPT_NO_PROMPTS in .symopt output, got:\n{output}"
    );
}
