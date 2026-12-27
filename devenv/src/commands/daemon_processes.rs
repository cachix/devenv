//! `devenv daemon-processes`: re-exec target that runs the native process
//! manager as a detached daemon.
//!
//! Invoked by `devenv up -d` via re-exec to avoid fork-safety issues in
//! multithreaded programs. The parent serializes the task config to a JSON
//! file and spawns it in a separate process group. The daemon waits for the
//! launcher to transfer secret files and reserved sockets before starting its tasks.

use std::path::Path;
use std::sync::Arc;

use devenv::tasks;
use miette::{IntoDiagnostic, Result, WrapErr};
use tokio_shutdown::Shutdown;

pub fn run(config_file: &Path) -> Result<()> {
    let config_json = std::fs::read_to_string(config_file)
        .into_diagnostic()
        .wrap_err("Failed to read daemon config")?;
    let config: tasks::Config = serde_json::from_str(&config_json).into_diagnostic()?;
    let _ = std::fs::remove_file(config_file);

    // EOF means the launcher exited before authorizing startup.
    let reservations =
        devenv_core::ports::PortReservations::receive_from_launcher(std::io::stdin())
            .into_diagnostic()
            .wrap_err("Launcher exited before authorizing daemon startup")?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .into_diagnostic()?;

    runtime.block_on(async {
        let shutdown = Shutdown::new();
        shutdown.install_signals().await;

        let mut tasks_runner = tasks::Tasks::builder(
            config,
            devenv_core::VerbosityLevel::Normal,
            shutdown.clone(),
        )
        .build()
        .await
        .map_err(|e| miette::miette!("Failed to build task runner: {}", e))?;
        tasks_runner.set_port_reservations(reservations);
        let tasks_runner = Arc::new(tasks_runner);

        let phase = devenv_activity::start!(
            devenv_activity::Activity::operation("Running processes").parent(None)
        );

        let manager = Arc::new(tasks::NativeProcessManager::new(
            Arc::clone(&tasks_runner),
            devenv::processes::ManagerResidence::Daemon,
        ));

        let (scheduled_tx, scheduled_rx) = tokio::sync::oneshot::channel();
        let initial_tasks = {
            let tasks_runner = Arc::clone(&tasks_runner);
            tokio::spawn(async move {
                tasks_runner
                    .run_with_parent_activity_and_signal_scheduled(Arc::new(phase), scheduled_tx)
                    .await
            })
        };

        scheduled_rx
            .await
            .into_diagnostic()
            .wrap_err("Initial process scheduling stopped before the manager was available")?;

        let api_server = tasks::NativeApiServer::start(manager)?;

        let pid_file = api_server.manager().manager_pid_file();
        devenv::processes::write_pid(&pid_file, std::process::id())
            .await
            .map_err(|e| miette::miette!("Failed to write PID: {}", e))?;

        let result = api_server
            .manager()
            .run_event_loop(
                shutdown.cancellation_token(),
                None,
                devenv::processes::OnIdle::Linger,
            )
            .await
            .map_err(|e| miette::miette!("Process manager error: {}", e));

        // Shutdown cancels the task runner's remaining work. Finish its
        // cancellation sweep before removing the manager's PID file.
        let _ = initial_tasks.await;

        let _ = tokio::fs::remove_file(&pid_file).await;
        result
    })
}
