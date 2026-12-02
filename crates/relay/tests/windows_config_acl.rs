#![cfg(windows)]

#[test]
fn init_creates_an_owner_only_file_under_a_readable_parent() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/windows_config_acl.ps1");
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_lampodesk-relay"))
        .status()
        .expect("start Windows PowerShell");
    assert!(status.success(), "relay configuration ACL regression test failed");
}
