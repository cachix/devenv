#![cfg(target_os = "linux")]

use devenv_processes::{CapabilityRequest, start_capability_broker};
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

/// Kept as a single test because it replaces `PATH` for the whole process.
#[tokio::test]
async fn capability_broker_uses_doas_when_sudo_is_absent() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("doas.log");
    let doas = dir.path().join("doas");
    // Authenticates like a `nopass` rule, then refuses to run the broker.
    std::fs::write(
        &doas,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n[ \"$*\" = \"-n true\" ]\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&doas, std::fs::Permissions::from_mode(0o755)).unwrap();
    unsafe { std::env::set_var("PATH", dir.path()) };

    let requests = [CapabilityRequest::new(
        "web",
        vec!["net_bind_service".to_string()],
    )];
    let error = start_capability_broker(&requests, true, dir.path(), None, Stdio::null())
        .await
        .unwrap_err()
        .to_string();

    assert!(error.contains("exited during startup"), "{error}");
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        calls
            .lines()
            .any(|call| call.starts_with("-n -- ") && call.contains("--devenv-capability-broker")),
        "{calls}"
    );
}
