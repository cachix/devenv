use std::fs;
use std::path::Path;
use std::process::Command;

fn run_hook_should_activate(
    project: &Path,
    home: &Path,
    config_home: &Path,
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_devenv"))
        .arg("hook-should-activate")
        .current_dir(project)
        .env("DEVENV_HOME", home)
        .env("XDG_CONFIG_HOME", config_home)
        .env_remove("DEVENV_USER_CONFIG")
        .output()
        .expect("run devenv hook-should-activate")
}

fn untrusted_project() -> (tempfile::TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path().join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("devenv.nix"), "{ }\n").unwrap();
    (directory, project)
}

#[test]
fn untrusted_project_prints_warning_by_default() {
    let (directory, project) = untrusted_project();
    let home = directory.path().join("home");
    let config_home = directory.path().join("config-home");

    let output = run_hook_should_activate(&project, &home, &config_home);

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("is not allowed. Run 'devenv allow' to trust this directory."),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn untrusted_project_warning_can_be_suppressed_in_user_config() {
    let (directory, project) = untrusted_project();
    let home = directory.path().join("home");
    let config_home = directory.path().join("config-home");
    let config_dir = config_home.join("devenv");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.yaml"),
        "version: 1\nhook:\n  untrusted_warning: false\n",
    )
    .unwrap();

    let output = run_hook_should_activate(&project, &home, &config_home);

    assert_eq!(output.status.code(), Some(2));
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("is not allowed"),
        "warning was not suppressed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
