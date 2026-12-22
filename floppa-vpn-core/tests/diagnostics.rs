//! Exercise the process boundary with no phone, network or production files.
use floppa_vpn_core::diagnostics::{self, Client, Role, UiEvent};
use std::{io::Read, process::Command};

#[tokio::test]
async fn panic_survives_restart_and_never_exports_the_message() {
    const ROOT: &str = "FLOPPA_DIAG_CHILD_DIR";
    if let Some(dir) = std::env::var_os(ROOT) {
        diagnostics::init(std::path::Path::new(&dir), Role::Ui);
        diagnostics::ui_event(UiEvent::Ready);
        Client::default().mark().await;
        let _ = Client::default().overview().await.unwrap();
        panic!("private-token.invalid");
    }
    let dir = tempfile::tempdir().unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .env(ROOT, dir.path())
        .arg("--exact")
        .arg("panic_survives_restart_and_never_exports_the_message")
        .output()
        .unwrap();
    assert!(!child.status.success());
    diagnostics::init(dir.path(), Role::Cli);
    let client = Client::default();
    let history = client.overview().await.unwrap();
    assert!(
        history
            .events
            .iter()
            .any(|e| e.source == Role::Ui && e.result == "panic")
    );
    assert!(history.events.iter().any(|e| e.name == "mark"));
    assert!(history.events.iter().any(|e| e.name == "webview"));
    let bytes = client.export("test").await.unwrap();
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
    for f in tar.entries().unwrap() {
        let mut body = String::new();
        f.unwrap().read_to_string(&mut body).unwrap();
        assert!(!body.contains("private-token"));
    }
    diagnostics::shutdown();
}
