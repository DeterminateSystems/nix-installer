use std::{io::IsTerminal, process::ExitCode};

use clap::Parser;
use nix_installer::cli::CommandExecute;
use nix_installer::feedback::FeedbackWorker;
use tracing::Instrument as _;

#[tokio::main]
async fn main() -> eyre::Result<ExitCode> {
    color_eyre::config::HookBuilder::default()
        .issue_url(concat!(env!("CARGO_PKG_REPOSITORY"), "/issues/new"))
        .add_issue_metadata("version", env!("CARGO_PKG_VERSION"))
        .add_issue_metadata("os", std::env::consts::OS)
        .add_issue_metadata("arch", std::env::consts::ARCH)
        .theme(if !std::io::stderr().is_terminal() {
            color_eyre::config::Theme::new()
        } else {
            color_eyre::config::Theme::dark()
        })
        .install()?;

    let cli = nix_installer::cli::NixInstallerCli::parse();

    // A run that is not `root` replaces itself with a run that is.
    // That run is the trace and sends the diagnostics, thus this one does neither.
    if cli.subcommand.requires_root() && !nix_installer::cli::is_root() {
        cli.instrumentation.setup()?;
        nix_installer::cli::ensure_root()?;
    }

    #[cfg(feature = "diagnostics")]
    let otel = nix_installer::otel::Otel::init(cli.diagnostic_endpoint.as_deref());
    #[cfg(feature = "diagnostics")]
    cli.instrumentation
        .setup_with(otel.as_ref().map(|otel| otel.layer()))?;
    #[cfg(not(feature = "diagnostics"))]
    cli.instrumentation.setup()?;

    // One run is one trace, or one part of the trace of the caller, via `$TRACEPARENT`.
    let command_span = nix_installer::otel::command_span(cli.subcommand.name());

    let err = async {
        tracing::info!("nix-installer v{}", env!("CARGO_PKG_VERSION"));

        #[cfg(not(feature = "diagnostics"))]
        let (feedback, feedback_worker) = nix_installer::feedback::devnull::dev_null();

        #[cfg(feature = "diagnostics")]
        let (feedback, feedback_worker) = nix_installer::diagnostics::diagnostics(
            cli.diagnostic_attribution.clone(),
            cli.diagnostic_endpoint.clone(),
            cli.ssl_cert_file.clone(),
            cli.proxy.clone(),
        )
        .await;

        let err = cli.execute(feedback).await;
        nix_installer::otel::record_command_result(&tracing::Span::current(), &err);

        feedback_worker.submit().await;

        err
    }
    .instrument(command_span)
    .await;

    #[cfg(feature = "diagnostics")]
    if let Some(otel) = otel {
        otel.shutdown();
    }

    err
}
