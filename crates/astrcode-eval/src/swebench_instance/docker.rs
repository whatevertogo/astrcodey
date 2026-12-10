//! Docker execution and owned container/network cleanup for one evaluation case.

use std::{
    process::{Output, Stdio},
    time::Duration,
};

use tokio::process::Command;

use crate::EvalError;

pub(super) async fn docker_checked<const N: usize>(args: [&str; N]) -> Result<(), EvalError> {
    let output = docker_output(args).await?;
    stdout(&output).map(|_| ())
}

pub(super) async fn docker_output<I, S>(args: I) -> Result<Output, EvalError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(docker_io_error)
}

pub(super) async fn docker_output_with_timeout<I, S>(
    args: I,
    timeout: Duration,
) -> Result<Output, EvalError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut command = Command::new("docker");
    command.args(args).stdin(Stdio::null()).kill_on_drop(true);
    tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| EvalError::Setup(format!("Docker command exceeded {timeout:?}")))?
        .map_err(docker_io_error)
}

pub(super) fn stdout(output: &Output) -> Result<&str, EvalError> {
    if !output.status.success() {
        return Err(EvalError::Setup(format!(
            "Docker command failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    std::str::from_utf8(&output.stdout)
        .map_err(|error| EvalError::Other(format!("Docker output is not UTF-8: {error}")))
}

pub(super) fn docker_io_error(error: std::io::Error) -> EvalError {
    EvalError::Setup(format!("start Docker CLI: {error}"))
}

pub(super) struct ContainerGuard {
    solver_name: String,
    pub(super) names: Vec<String>,
    network_name: String,
    provider_gateway_container: String,
    removed: bool,
}

impl ContainerGuard {
    pub(super) fn new(
        solver_name: &str,
        network_name: &str,
        provider_gateway_container: &str,
    ) -> Self {
        Self {
            solver_name: solver_name.to_string(),
            names: Vec::new(),
            network_name: network_name.to_string(),
            provider_gateway_container: provider_gateway_container.to_string(),
            removed: false,
        }
    }

    pub(super) async fn stop_solver(&self) {
        if let Err(error) = docker_checked(["stop", "--time", "30", &self.solver_name]).await {
            tracing::warn!(%error, container = %self.solver_name, "failed to stop instance server gracefully");
        }
    }

    fn cleanup_commands(&self) -> Vec<(&'static str, Vec<&str>)> {
        let mut commands = Vec::with_capacity(self.names.len() + 2);
        for name in self.names.iter().rev() {
            commands.push((
                "failed to remove SWE-bench container",
                vec!["rm", "--force", name.as_str()],
            ));
        }
        commands.push((
            "failed to disconnect provider gateway",
            vec![
                "network",
                "disconnect",
                self.network_name.as_str(),
                self.provider_gateway_container.as_str(),
            ],
        ));
        commands.push((
            "failed to remove case network",
            vec!["network", "rm", self.network_name.as_str()],
        ));
        commands
    }

    pub(super) async fn remove(&mut self) {
        let mut removed_all = true;
        for (message, args) in self.cleanup_commands() {
            if let Err(error) = docker_output(&args)
                .await
                .and_then(|o| stdout(&o).map(|_| ()))
            {
                removed_all = false;
                tracing::warn!(%error, ?args, "{message}");
            }
        }
        self.removed = removed_all;
    }
}

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        if !self.removed {
            for (_, args) in self.cleanup_commands() {
                let _ = std::process::Command::new("docker")
                    .args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}
