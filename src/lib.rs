// .filter_map() predicates returns Some/None, which is more clear than .filter()'s -> bool predicates.
#![allow(clippy::unnecessary_filter_map)]

/*! The Determinate [Nix](https://github.com/NixOS/nix) Installer

`nix-installer` breaks down into three main concepts:

* [`Action`]: An executable or revertable step, possibly orchestrating sub-[`Action`]s using things
  like [`JoinSet`](tokio::task::JoinSet)s.
* [`InstallPlan`]: A set of [`Action`]s, along with some metadata, which can be carried out to
  drive an install or revert.
* [`Planner`](planner::Planner): Something which can be used to plan out an [`InstallPlan`].

It is possible to create custom [`Action`]s and [`Planner`](planner::Planner)s to suit the needs of your project, team, or organization.

In the simplest case, `nix-installer` can be asked to determine a default plan for the platform and install
it, uninstalling if anything goes wrong:

```rust,no_run
use std::error::Error;
use nix_installer::{feedback, InstallPlan};
# async fn default_install() -> color_eyre::Result<()> {
let mut plan = InstallPlan::default().await?;
match plan.install(feedback::devnull::DevNull {}, None).await {
    Ok(()) => tracing::info!("Done"),
    Err(e) => {
        match e.source() {
            Some(source) => tracing::error!("{e}: {}", source),
            None => tracing::error!("{e}"),
        };
        plan.uninstall(feedback::devnull::DevNull {}, None).await?;
    },
};
#
# Ok(())
# }
```
Sometimes choosing a specific planner is desired:
```rust,no_run
use std::error::Error;
use nix_installer::{feedback, InstallPlan, planner::Planner};

# async fn chosen_planner_install() -> color_eyre::Result<()> {
#[cfg(target_os = "linux")]
let planner = nix_installer::planner::steam_deck::SteamDeck::default().await?;
#[cfg(target_os = "macos")]
let planner = nix_installer::planner::macos::Macos::default().await?;

// Or call `crate::planner::BuiltinPlanner::default()`
// Match on the result to customize.

// Customize any settings...

let mut plan = InstallPlan::plan(planner).await?;
match plan.install(feedback::devnull::DevNull{}, None).await {
    Ok(()) => tracing::info!("Done"),
    Err(e) => {
        match e.source() {
            Some(source) => tracing::error!("{e}: {}", source),
            None => tracing::error!("{e}"),
        };
        plan.uninstall(feedback::devnull::DevNull{}, None).await?;
    },
};
#
# Ok(())
# }
```

*/

pub mod action;
#[cfg(feature = "cli")]
pub mod cli;
#[cfg(feature = "diagnostics")]
pub mod diagnostics;
mod distribution;
mod error;
pub mod feedback;
mod os;
pub mod otel;
mod plan;
pub mod planner;
mod profile;
pub mod self_test;
pub mod settings;
mod util;

use std::{ffi::OsStr, path::Path, process::Output};

pub use error::NixInstallerError;
pub use plan::InstallPlan;
use planner::BuiltinPlanner;

use reqwest::Certificate;
use tokio::process::Command;

use crate::action::{Action, ActionErrorKind};

/// Run a command that must succeed.
///
/// The span has an error status when the process does not start, or exits with a failure.
/// The span has the name of the program and not its arguments: the arguments can have a secret in them.
#[tracing::instrument(level = "debug", skip_all, fields(
    otel.name = %crate::otel::program_name(command.as_std().get_program()),
    process.executable.name = %crate::otel::program_name(command.as_std().get_program()),
))]
async fn execute_command(command: &mut Command) -> Result<Output, ActionErrorKind> {
    let span = tracing::Span::current();
    tracing::trace!(command = ?command.as_std(), "Executing");
    command.envs(crate::otel::propagation_env(&span));

    let output = command.output().await;
    crate::otel::record_exit(&span, output.as_ref().map(|output| &output.status));
    let output = output.map_err(|e| {
        crate::otel::record_error(&span, &format!("{:?}", e.kind()));
        ActionErrorKind::command(command, e)
    })?;
    if !output.status.success() {
        // The type of the error is the exit code, or `signal` when a signal stopped the process.
        match output.status.code() {
            Some(code) => crate::otel::record_error(&span, &code.to_string()),
            None => crate::otel::record_error(&span, "signal"),
        }
    }
    match output.status.success() {
        true => {
            tracing::trace!(
                stderr = %String::from_utf8_lossy(&output.stderr),
                stdout = %String::from_utf8_lossy(&output.stdout),
                "Command success"
            );
            Ok(output)
        },
        false => Err(ActionErrorKind::command_output(command, output)),
    }
}

#[tracing::instrument(level = "debug", skip_all, fields(
    k = %k.as_ref().to_string_lossy(),
    v = %v.as_ref().to_string_lossy(),
))]
fn set_env(k: impl AsRef<OsStr>, v: impl AsRef<OsStr>) {
    tracing::trace!("Setting env");
    std::env::set_var(k.as_ref(), v.as_ref());
}

async fn parse_ssl_cert(ssl_cert_file: &Path) -> Result<Certificate, CertificateError> {
    let cert_buf = tokio::fs::read(ssl_cert_file)
        .await
        .map_err(|e| CertificateError::Read(ssl_cert_file.to_path_buf(), e))?;
    // We actually try them since things could be `.crt` and `pem` format or `der` format
    let cert = if let Ok(cert) = Certificate::from_pem(cert_buf.as_slice()) {
        cert
    } else if let Ok(cert) = Certificate::from_der(cert_buf.as_slice()) {
        cert
    } else {
        return Err(CertificateError::UnknownCertFormat);
    };
    Ok(cert)
}

#[derive(Debug, thiserror::Error)]
pub enum CertificateError {
    #[error(transparent)]
    Reqwest(reqwest::Error),
    #[error("Read path `{0}`")]
    Read(std::path::PathBuf, #[source] std::io::Error),
    #[error("Unknown certificate format, `der` and `pem` supported")]
    UnknownCertFormat,
}
