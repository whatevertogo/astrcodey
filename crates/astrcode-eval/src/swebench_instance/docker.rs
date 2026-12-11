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
    containers: Vec<(String, bool)>,
    network_name: String,
    provider_gateway_container: String,
    gateway_disconnected: bool,
    network_removed: bool,
}

impl ContainerGuard {
    pub(super) fn new(
        solver_name: &str,
        network_name: &str,
        provider_gateway_container: &str,
    ) -> Self {
        Self {
            solver_name: solver_name.to_string(),
            containers: Vec::new(),
            network_name: network_name.to_string(),
            provider_gateway_container: provider_gateway_container.to_string(),
            gateway_disconnected: false,
            network_removed: false,
        }
    }

    pub(super) fn register_container(&mut self, name: String) {
        self.containers.push((name, false));
    }

    pub(super) async fn stop_solver(&self) {
        if let Err(error) = docker_checked(["stop", "--time", "30", &self.solver_name]).await {
            tracing::warn!(%error, container = %self.solver_name, "failed to stop instance server gracefully");
        }
    }

    fn pending_cleanup_commands(&self) -> Vec<(&'static str, Vec<String>)> {
        let mut commands = Vec::with_capacity(self.containers.len() + 2);
        for (name, removed) in self.containers.iter().rev() {
            if !removed {
                commands.push((
                    "failed to remove SWE-bench container",
                    vec!["rm".to_owned(), "--force".to_owned(), name.clone()],
                ));
            }
        }
        if !self.gateway_disconnected {
            commands.push((
                "failed to disconnect provider gateway",
                vec![
                    "network".to_owned(),
                    "disconnect".to_owned(),
                    self.network_name.clone(),
                    self.provider_gateway_container.clone(),
                ],
            ));
        }
        if !self.network_removed {
            commands.push((
                "failed to remove case network",
                vec![
                    "network".to_owned(),
                    "rm".to_owned(),
                    self.network_name.clone(),
                ],
            ));
        }
        commands
    }

    pub(super) async fn remove(&mut self) {
        self.remove_with(|args| async move {
            docker_output(&args)
                .await
                .and_then(|o| stdout(&o).map(|_| ()))
        })
        .await;
    }

    async fn remove_with<F, Fut>(&mut self, mut run: F)
    where
        F: FnMut(Vec<String>) -> Fut,
        Fut: std::future::Future<Output = Result<(), EvalError>>,
    {
        for (name, removed) in self.containers.iter_mut().rev() {
            if *removed {
                continue;
            }
            let args = vec!["rm".to_owned(), "--force".to_owned(), name.clone()];
            match run(args.clone()).await {
                Ok(()) => *removed = true,
                Err(error) => {
                    tracing::warn!(%error, ?args, "failed to remove SWE-bench container");
                },
            }
        }
        if !self.gateway_disconnected {
            let args = vec![
                "network".to_owned(),
                "disconnect".to_owned(),
                self.network_name.clone(),
                self.provider_gateway_container.clone(),
            ];
            match run(args.clone()).await {
                Ok(()) => self.gateway_disconnected = true,
                Err(error) => {
                    tracing::warn!(%error, ?args, "failed to disconnect provider gateway");
                },
            }
        }
        if !self.network_removed {
            let args = vec![
                "network".to_owned(),
                "rm".to_owned(),
                self.network_name.clone(),
            ];
            match run(args.clone()).await {
                Ok(()) => self.network_removed = true,
                Err(error) => {
                    tracing::warn!(%error, ?args, "failed to remove case network");
                },
            }
        }
    }
}

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let commands = self.pending_cleanup_commands();
        if commands.is_empty() {
            return;
        }
        let run_cleanup = move || {
            for (message, args) in commands {
                match std::process::Command::new("docker")
                    .args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                {
                    Ok(status) if status.success() => {},
                    Ok(status) => {
                        tracing::warn!(%status, ?args, "{message} during drop cleanup");
                    },
                    Err(error) => {
                        tracing::warn!(%error, ?args, "{message} during drop cleanup");
                    },
                }
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(run_cleanup);
            },
            _ => run_cleanup(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn container_guard_tracks_per_resource_removal_across_partial_failures() {
        let mut guard = ContainerGuard::new("solver-1", "net-1", "custom-gateway");
        guard.register_container("solver-1".to_owned());
        guard.register_container("relay-1".to_owned());

        let mut seen = Vec::new();
        guard
            .remove_with(|args| {
                seen.push(args.clone());
                let fail_network = args.first().map(String::as_str) == Some("network")
                    && args.get(1).map(String::as_str) == Some("rm");
                async move {
                    if fail_network {
                        Err(EvalError::Setup("network still in use".to_owned()))
                    } else {
                        Ok(())
                    }
                }
            })
            .await;

        assert_eq!(
            seen,
            vec![
                vec!["rm", "--force", "relay-1"],
                vec!["rm", "--force", "solver-1"],
                vec!["network", "disconnect", "net-1", "custom-gateway"],
                vec!["network", "rm", "net-1"],
            ]
        );

        // Only the failed network removal remains pending; already-removed resources won't rerun.
        let pending: Vec<Vec<String>> = guard
            .pending_cleanup_commands()
            .into_iter()
            .map(|(_, args)| args)
            .collect();
        assert_eq!(pending, vec![vec!["network", "rm", "net-1"]]);

        // Second pass retries only the remaining resource and leaves Drop as a no-op.
        let mut second_pass = Vec::new();
        guard
            .remove_with(|args| {
                second_pass.push(args);
                async { Ok(()) }
            })
            .await;
        assert_eq!(second_pass, vec![vec!["network", "rm", "net-1"]]);
        assert!(guard.pending_cleanup_commands().is_empty());
    }
}
