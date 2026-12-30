use crate::otel::TracedCommand as _;
use std::path::Path;
use std::path::PathBuf;

use tokio::process::Command;
use tracing::{span, Span};

use crate::action::macos::DARWIN_LAUNCHD_DOMAIN;
use crate::action::{ActionError, ActionErrorKind, ActionTag, StatefulAction};
use crate::execute_command;

use crate::action::{Action, ActionDescription};
use crate::settings::InitSystem;
use crate::util::OnMissing;

const TMPFILES_SRC: &str = "/nix/var/nix/profiles/default/lib/tmpfiles.d/nix-daemon.conf";
const TMPFILES_DEST: &str = "/etc/tmpfiles.d/nix-daemon.conf";

#[derive(Debug, serde::Deserialize, serde::Serialize, Clone)]
pub struct SocketFile {
    pub name: String,
    pub src: UnitSrc,
    pub dest: PathBuf,
}

#[derive(Debug, serde::Deserialize, serde::Serialize, Clone)]
pub enum UnitSrc {
    Path(PathBuf),
    Literal(String),
}

impl UnitSrc {
    pub async fn place(&self, dest: &Path) -> Result<(), ActionErrorKind> {
        match self {
            UnitSrc::Path(src) => {
                tracing::trace!(src = %src.display(), dest = %dest.display(), "Symlinking");
                tokio::fs::symlink(src, dest).await.map_err(|e| {
                    ActionErrorKind::Symlink(PathBuf::from(src), dest.to_path_buf(), e)
                })?;
            },
            UnitSrc::Literal(content) => {
                tracing::trace!(src = %content, dest = %dest.display(), "Writing");

                tokio::fs::write(&dest, content)
                    .await
                    .map_err(|e| ActionErrorKind::Write(dest.to_path_buf(), e))?;
            },
        }

        Ok(())
    }
}

/**
Configure the init to run the Nix daemon
*/
#[derive(Debug, serde::Deserialize, serde::Serialize, Clone)]
#[serde(tag = "action_name", rename = "configure_init_service")]
pub struct ConfigureInitService {
    init: InitSystem,
    start_daemon: bool,
    #[serde(default)]
    force: bool,
    // TODO(cole-h): make an enum so we can distinguish between "written out by another step" vs "actually there isn't one"
    service_src: Option<UnitSrc>,
    service_name: Option<String>,
    service_dest: Option<PathBuf>,
    socket_files: Vec<SocketFile>,
}

impl ConfigureInitService {
    pub(crate) async fn check_if_systemd_unit_exists(
        src: &UnitSrc,
        dest: &Path,
        force: bool,
    ) -> Result<(), ActionErrorKind> {
        // TODO: once we have a way to communicate interaction between the library and the cli,
        // interactively ask for permission to remove the file

        // NOTE: Check if the unit file already exists...
        let unit_dest = PathBuf::from(dest);
        if !force && unit_dest.exists() {
            match src {
                UnitSrc::Path(unit_src) => {
                    if unit_dest.is_symlink() {
                        let link_dest = tokio::fs::read_link(&unit_dest)
                            .await
                            .map_err(|e| ActionErrorKind::ReadSymlink(unit_dest.clone(), e))?;
                        if link_dest != *unit_src {
                            return Err(ActionErrorKind::SymlinkExists(unit_dest));
                        }
                    } else {
                        return Err(ActionErrorKind::FileExists(unit_dest));
                    }
                },
                UnitSrc::Literal(content) => {
                    if unit_dest.is_symlink() {
                        return Err(ActionErrorKind::FileExists(unit_dest));
                    } else {
                        let actual_content = tokio::fs::read_to_string(&unit_dest)
                            .await
                            .map_err(|e| ActionErrorKind::Read(unit_dest.clone(), e))?;
                        if *content != actual_content {
                            return Err(ActionErrorKind::DifferentContent(unit_dest));
                        }
                    }
                },
            }
        }
        // NOTE: ...and if there are any overrides in the most well-known places for systemd.
        // Drop-in directories are preserved even when force is set.
        let dest_d = format!("{dest}.d", dest = dest.display());
        if Path::new(&dest_d).exists() {
            return Err(ActionErrorKind::DirExists(PathBuf::from(dest_d)));
        }

        Ok(())
    }

    #[tracing::instrument(level = "debug", skip_all, name = "configure_init_service", fields(nix_installer.action.operation = "plan"))]
    pub async fn plan(
        init: InitSystem,
        start_daemon: bool,
        force: bool,
        service_src: Option<UnitSrc>,
        service_dest: Option<PathBuf>,
        service_name: Option<String>,
        socket_files: Vec<SocketFile>,
    ) -> Result<StatefulAction<Self>, ActionError> {
        match init {
            InitSystem::Launchd => {
                // No plan checks, yet
            },
            InitSystem::Systemd => {
                // If `no_start_daemon` is set, then we don't require a running systemd,
                // so we don't need to check if `/run/systemd/system` exists.
                if start_daemon {
                    // If /run/systemd/system exists, we can be reasonably sure the machine is booted
                    // with systemd: https://www.freedesktop.org/software/systemd/man/sd_booted.html
                    if !Path::new("/run/systemd/system").exists() {
                        return Err(Self::error(ActionErrorKind::SystemdMissing));
                    }
                }

                if which::which("systemctl").is_err() {
                    return Err(Self::error(ActionErrorKind::SystemdMissing));
                }
            },
            InitSystem::None => {
                // Nothing here, no init system
            },
        };

        Ok(Self {
            init,
            start_daemon,
            force,
            service_src,
            service_dest,
            service_name,
            socket_files,
        }
        .into())
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "configure_init_service")]
impl Action for ConfigureInitService {
    fn action_tag() -> ActionTag {
        ActionTag("configure_init_service")
    }
    fn tracing_synopsis(&self) -> String {
        match self.init {
            InitSystem::Systemd => "Configure Nix daemon related settings with systemd".to_string(),
            InitSystem::Launchd => {
                "Configure Nix daemon related settings with launchctl".to_string()
            },
            InitSystem::None => "Leave the Nix daemon unconfigured".to_string(),
        }
    }

    fn tracing_span(&self) -> Span {
        span!(tracing::Level::DEBUG, "configure_init_service")
    }

    fn execute_description(&self) -> Vec<ActionDescription> {
        let mut vec = Vec::new();
        match self.init {
            InitSystem::Systemd => {
                let service_dest = self
                    .service_dest
                    .as_ref()
                    .expect("service_dest should be defined for systemd")
                    .display();

                let mut explanation = vec![
                    "Run `systemd-tmpfiles --create --prefix=/nix/var/nix`".to_string(),
                    match self
                        .service_src
                        .as_ref()
                        .expect("service_src should be defined or systemd")
                    {
                        UnitSrc::Path(src) => {
                            format!("Symlink `{0}` to `{1}`", src.display(), service_dest,)
                        },
                        UnitSrc::Literal(_) => format!("Create `{0}`", service_dest,),
                    },
                ];

                for SocketFile { src, dest, .. } in self.socket_files.iter() {
                    match src {
                        UnitSrc::Path(src) => {
                            explanation.push(format!(
                                "Symlink `{}` to `{}`",
                                src.display(),
                                dest.display()
                            ));
                        },
                        UnitSrc::Literal(_) => {
                            explanation.push(format!("Create `{}`", dest.display()));
                        },
                    }
                }
                explanation.push("Run `systemctl daemon-reload`".to_string());

                if self.start_daemon {
                    for SocketFile { name, .. } in self.socket_files.iter() {
                        explanation.push(format!("Run `systemctl enable --now {}`", name));
                    }
                }

                explanation.push(format!(
                    "Run `systemctl enable {}{}`",
                    if self.start_daemon { "--now " } else { "" },
                    service_dest
                ));

                vec.push(ActionDescription::new(self.tracing_synopsis(), explanation))
            },
            InitSystem::Launchd => {
                let mut explanation = vec![];
                if let Some(service_src) = self.service_src.as_ref() {
                    explanation.push(match service_src {
                        UnitSrc::Path(src) => format!(
                            "Copy `{0}` to `{1}`",
                            src.display(),
                            self.service_dest
                                .as_ref()
                                .expect("service_dest should be defined for launchd")
                                .display(),
                        ),
                        UnitSrc::Literal(_) => format!(
                            "Create `{0}`",
                            self.service_dest
                                .as_ref()
                                .expect("service_dest should be defined for launchd")
                                .display(),
                        ),
                    });
                }

                if self.start_daemon {
                    explanation.push(format!(
                        "Run `launchctl bootstrap {0}`",
                        self.service_dest
                            .as_ref()
                            .expect("service_dest should be defined for launchd")
                            .display(),
                    ));
                }
                vec.push(ActionDescription::new(self.tracing_synopsis(), explanation))
            },
            InitSystem::None => (),
        }
        vec
    }

    async fn execute(&mut self) -> Result<(), ActionError> {
        let Self {
            init,
            start_daemon,
            force,
            service_src,
            service_dest,
            service_name,
            socket_files,
        } = self;

        match init {
            InitSystem::Launchd => {
                let service_dest = service_dest
                    .as_ref()
                    .expect("service_dest should be set for Launchd");
                let service = service_name
                    .as_ref()
                    .expect("service_name should be set for Launchd");
                let domain = DARWIN_LAUNCHD_DOMAIN;

                if let Some(service_src) = service_src {
                    match service_src {
                        UnitSrc::Path(src) => {
                            tracing::trace!(src = %src.display(), dest = %service_dest.display(), "Copying");
                            tokio::fs::copy(&src, service_dest).await.map_err(|e| {
                                Self::error(ActionErrorKind::Copy(
                                    src.clone(),
                                    PathBuf::from(service_dest),
                                    e,
                                ))
                            })?;
                        },
                        UnitSrc::Literal(content) => {
                            tracing::trace!(src = %content, dest = %service_dest.display(), "Writing");

                            tokio::fs::write(&service_dest, content)
                                .await
                                .map_err(|e| ActionErrorKind::Write(service_dest.clone(), e))
                                .map_err(Self::error)?;
                        },
                    }
                }

                let newly_loaded =
                    crate::action::macos::retry_bootstrap(domain, service, service_dest)
                        .await
                        .map_err(Self::error)?;

                let is_disabled = crate::action::macos::service_is_disabled(domain, service)
                    .await
                    .map_err(Self::error)?;
                if is_disabled {
                    execute_command(
                        Command::new("launchctl")
                            .process_group(0)
                            .arg("enable")
                            .arg(format!("{domain}/{service}"))
                            .stdin(std::process::Stdio::null()),
                    )
                    .await
                    .map_err(Self::error)?;
                }

                if *start_daemon {
                    // It is possible that a service that launchd loaded a moment ago runs already (`RunAtLoad`).
                    // If we stop it, launchd waits for its throttle interval before it starts the service again.
                    // Thus, only stop the instance of a service that was loaded before this run.
                    let kill = !newly_loaded;
                    crate::action::macos::retry_kickstart(domain, service, kill)
                        .await
                        .map_err(Self::error)?;
                }
            },
            InitSystem::Systemd => {
                let service_dest = service_dest
                    .as_ref()
                    .expect("service_dest should be defined for systemd");

                // The goal state is the `socket` enabled and active, the service not enabled and stopped (it activates via socket activation)
                let mut any_socket_was_active = false;
                for SocketFile { name, .. } in socket_files.iter() {
                    let is_active = is_active(name).await.map_err(Self::error)?;

                    if is_enabled(name).await.map_err(Self::error)? {
                        disable(name, is_active).await.map_err(Self::error)?;
                    } else if is_active {
                        stop(name).await.map_err(Self::error)?;
                    };

                    if is_active {
                        any_socket_was_active = true;
                    }
                }

                {
                    let is_active = is_active("nix-daemon.service").await.map_err(Self::error)?;

                    if is_enabled("nix-daemon.service")
                        .await
                        .map_err(Self::error)?
                    {
                        disable("nix-daemon.service", is_active)
                            .await
                            .map_err(Self::error)?;
                    } else if is_active {
                        stop("nix-daemon.service").await.map_err(Self::error)?;
                    };
                }

                if !Path::new(TMPFILES_DEST).exists() {
                    tracing::trace!(src = TMPFILES_SRC, dest = TMPFILES_DEST, "Symlinking");
                    tokio::fs::symlink(TMPFILES_SRC, TMPFILES_DEST)
                        .await
                        .map_err(|e| {
                            ActionErrorKind::Symlink(
                                PathBuf::from(TMPFILES_SRC),
                                PathBuf::from(TMPFILES_DEST),
                                e,
                            )
                        })
                        .map_err(Self::error)?;
                }

                execute_command(
                    Command::new("systemd-tmpfiles")
                        .process_group(0)
                        .arg("--create")
                        .arg("--prefix=/nix/var/nix")
                        .stdin(std::process::Stdio::null()),
                )
                .await
                .map_err(Self::error)?;

                // TODO: once we have a way to communicate interaction between the library and the
                // cli, interactively ask for permission to remove the file

                if let Some(service_src) = service_src.as_ref() {
                    Self::check_if_systemd_unit_exists(service_src, service_dest, *force)
                        .await
                        .map_err(Self::error)?;

                    crate::util::remove_file(service_dest, OnMissing::Ignore)
                        .await
                        .map_err(|e| ActionErrorKind::Remove(service_dest.into(), e))
                        .map_err(Self::error)?;

                    service_src.place(service_dest).await.map_err(Self::error)?;
                }

                for SocketFile { src, dest, .. } in socket_files.iter() {
                    Self::check_if_systemd_unit_exists(src, dest, *force)
                        .await
                        .map_err(Self::error)?;
                    crate::util::remove_file(dest, OnMissing::Ignore)
                        .await
                        .map_err(|e| ActionErrorKind::Remove(dest.into(), e))
                        .map_err(Self::error)?;

                    match src {
                        UnitSrc::Path(src) => {
                            tracing::trace!(src = %src.display(), dest = %dest.display(), "Symlinking");
                            tokio::fs::symlink(src, dest)
                                .await
                                .map_err(|e| {
                                    ActionErrorKind::Symlink(
                                        PathBuf::from(src),
                                        PathBuf::from(dest),
                                        e,
                                    )
                                })
                                .map_err(Self::error)?;
                        },
                        UnitSrc::Literal(content) => {
                            tracing::trace!(src = %content, dest = %dest.display(), "Writing");

                            tokio::fs::write(&dest, content)
                                .await
                                .map_err(|e| ActionErrorKind::Write(dest.clone(), e))
                                .map_err(Self::error)?;
                        },
                    }
                }

                if *start_daemon {
                    execute_command(
                        Command::new("systemctl")
                            .process_group(0)
                            .arg("daemon-reload")
                            .stdin(std::process::Stdio::null()),
                    )
                    .await
                    .map_err(Self::error)?;
                }

                for SocketFile { name, src, .. } in socket_files.iter() {
                    let enable_now = *start_daemon || any_socket_was_active;

                    match src {
                        UnitSrc::Path(path) => {
                            // NOTE(cole-h): we have to enable by path here because older systemd's
                            // (e.g. on our Ubuntu 16.04 test VMs) had faulty (or too- strict)
                            // symlink detection, which causes the symlink chain of
                            // `/etc/systemd/system/nix-daemon.socket` ->
                            // `/nix/var/nix/profiles/default` -> `/nix/store/............/nix-
                            // daemon.socket` to fail with "Failed to execute operation: Too many
                            // levels of symbolic links"
                            enable(path.display().to_string().as_ref(), enable_now)
                                .await
                                .map_err(Self::error)?;
                        },
                        UnitSrc::Literal(_) => {
                            enable(name, enable_now).await.map_err(Self::error)?;
                        },
                    }
                }

                enable(service_dest.display().to_string().as_ref(), *start_daemon)
                    .await
                    .map_err(Self::error)?;
            },
            InitSystem::None => {
                // Nothing here, no init system
            },
        };

        Ok(())
    }

    fn revert_description(&self) -> Vec<ActionDescription> {
        match self.init {
            InitSystem::Systemd => {
                let mut steps = vec![];

                for SocketFile { name, .. } in self.socket_files.iter() {
                    steps.push(format!("Run `systemctl disable {}`", name));
                }

                steps.push("Run `systemctl disable nix-daemon.service`".to_string());
                steps.push("Run `systemd-tempfiles --remove --prefix=/nix/var/nix`".to_string());
                steps.push("Run `systemctl daemon-reload`".to_string());

                vec![ActionDescription::new(
                    "Unconfigure Nix daemon related settings with systemd".to_string(),
                    steps,
                )]
            },
            InitSystem::Launchd => {
                vec![ActionDescription::new(
                    "Unconfigure Nix daemon related settings with launchctl".to_string(),
                    vec![format!(
                        "Run `launchctl bootout {DARWIN_LAUNCHD_DOMAIN}/{0}`",
                        self.service_name
                            .as_ref()
                            .expect("service_name should be defined for launchd"),
                    )],
                )]
            },
            InitSystem::None => Vec::new(),
        }
    }

    async fn revert(&mut self) -> Result<(), ActionError> {
        let mut errors = vec![];

        match self.init {
            InitSystem::Launchd => {
                let service_name = self
                    .service_name
                    .as_ref()
                    .expect("service_name should be set for launchd");

                if let Err(e) =
                    crate::action::macos::retry_bootout(DARWIN_LAUNCHD_DOMAIN, service_name).await
                {
                    errors.push(e);
                }

                // check if the daemon is down up to 99 times, with 100ms of delay between each attempt
                for attempt in 1..100 {
                    tracing::trace!(attempt, "Checking to see if the daemon is down yet");
                    if execute_command(
                        Command::new("launchctl")
                            .process_group(0)
                            .arg("print")
                            .arg([DARWIN_LAUNCHD_DOMAIN, service_name].join("/")),
                    )
                    .await
                    .is_err()
                    {
                        tracing::trace!(attempt, "Daemon is down");
                        break;
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                }
            },
            InitSystem::Systemd => {
                // We separate stop and disable (instead of using `--now`) to avoid cases where the service isn't started, but is enabled.

                // These have to fail fast.
                for SocketFile { name, .. } in self.socket_files.iter() {
                    let socket_is_active = is_active(name).await.map_err(Self::error)?;
                    let socket_is_enabled = is_enabled(name).await.map_err(Self::error)?;

                    if socket_is_active {
                        if let Err(err) = execute_command(
                            Command::new("systemctl")
                                .process_group(0)
                                .args(["stop", name])
                                .stdin(std::process::Stdio::null()),
                        )
                        .await
                        {
                            errors.push(err);
                        }
                    }

                    if socket_is_enabled {
                        if let Err(err) = execute_command(
                            Command::new("systemctl")
                                .process_group(0)
                                .args(["disable", name])
                                .stdin(std::process::Stdio::null()),
                        )
                        .await
                        {
                            errors.push(err);
                        }
                    }
                }
                let service_is_active =
                    is_active("nix-daemon.service").await.map_err(Self::error)?;
                let service_is_enabled = is_enabled("nix-daemon.service")
                    .await
                    .map_err(Self::error)?;

                if service_is_active {
                    if let Err(err) = execute_command(
                        Command::new("systemctl")
                            .process_group(0)
                            .args(["stop", "nix-daemon.service"])
                            .stdin(std::process::Stdio::null()),
                    )
                    .await
                    {
                        errors.push(err);
                    }
                }

                if service_is_enabled {
                    if let Err(err) = execute_command(
                        Command::new("systemctl")
                            .process_group(0)
                            .args(["disable", "nix-daemon.service"])
                            .stdin(std::process::Stdio::null()),
                    )
                    .await
                    {
                        errors.push(err);
                    }
                }

                if let Err(err) = execute_command(
                    Command::new("systemd-tmpfiles")
                        .process_group(0)
                        .arg("--remove")
                        .arg("--prefix=/nix/var/nix")
                        .stdin(std::process::Stdio::null()),
                )
                .await
                {
                    errors.push(err);
                }

                if let Err(err) =
                    crate::util::remove_file(Path::new(TMPFILES_DEST), OnMissing::Ignore)
                        .await
                        .map_err(|e| ActionErrorKind::Remove(PathBuf::from(TMPFILES_DEST), e))
                {
                    errors.push(err);
                }

                if let Err(err) = execute_command(
                    Command::new("systemctl")
                        .process_group(0)
                        .arg("daemon-reload")
                        .stdin(std::process::Stdio::null()),
                )
                .await
                {
                    errors.push(err);
                }
            },
            InitSystem::None => {
                // Nothing here, no init
            },
        };

        if let Some(dest) = &self.service_dest {
            if let Err(err) = crate::util::remove_file(dest, OnMissing::Ignore)
                .await
                .map_err(|e| ActionErrorKind::Remove(PathBuf::from(dest), e))
            {
                errors.push(err);
            }
        }

        for socket in self.socket_files.iter() {
            if let Err(err) = crate::util::remove_file(&socket.dest, OnMissing::Ignore)
                .await
                .map_err(|e| ActionErrorKind::Remove(socket.dest.to_path_buf(), e))
            {
                errors.push(err);
            }
        }

        if errors.is_empty() {
            Ok(())
        } else if errors.len() == 1 {
            Err(Self::error(
                errors
                    .into_iter()
                    .next()
                    .expect("Expected 1 len Vec to have at least 1 item"),
            ))
        } else {
            Err(Self::error(ActionErrorKind::Multiple(errors)))
        }
    }
}

#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ConfigureNixDaemonServiceError {
    #[error("No supported init system found")]
    InitNotSupported,
}

async fn stop(unit: &str) -> Result<(), ActionErrorKind> {
    let mut command = Command::new("systemctl");
    command.arg("stop");
    command.arg(unit);
    let output = command
        .traced_output()
        .await
        .map_err(|e| ActionErrorKind::command(&command, e))?;
    match output.status.success() {
        true => {
            tracing::trace!(%unit, "Stopped");
            Ok(())
        },
        false => Err(ActionErrorKind::command_output(&command, output)),
    }
}

async fn enable(unit: &str, now: bool) -> Result<(), ActionErrorKind> {
    let mut command = Command::new("systemctl");
    command.arg("enable");
    command.arg(unit);
    if now {
        command.arg("--now");
    }
    let output = command
        .traced_output()
        .await
        .map_err(|e| ActionErrorKind::command(&command, e))?;
    match output.status.success() {
        true => {
            tracing::trace!(unit = %unit, %now, "Enabled unit");
            Ok(())
        },
        false => Err(ActionErrorKind::command_output(&command, output)),
    }
}

async fn disable(unit: &str, now: bool) -> Result<(), ActionErrorKind> {
    let mut command = Command::new("systemctl");
    command.arg("disable");
    command.arg(unit);
    if now {
        command.arg("--now");
    }
    let output = command
        .traced_output()
        .await
        .map_err(|e| ActionErrorKind::command(&command, e))?;
    match output.status.success() {
        true => {
            tracing::trace!(%unit, %now, "Disabled unit");
            Ok(())
        },
        false => Err(ActionErrorKind::command_output(&command, output)),
    }
}

async fn is_active(unit: &str) -> Result<bool, ActionErrorKind> {
    let mut command = Command::new("systemctl");
    command.arg("is-active");
    command.arg(unit);
    let output = command
        .traced_output()
        .await
        .map_err(|e| ActionErrorKind::command(&command, e))?;
    if String::from_utf8(output.stdout)?.starts_with("active") {
        tracing::trace!(%unit, "Is active");
        Ok(true)
    } else {
        tracing::trace!(%unit, "Is not active");
        Ok(false)
    }
}

async fn is_enabled(unit: &str) -> Result<bool, ActionErrorKind> {
    let mut command = Command::new("systemctl");
    command.arg("is-enabled");
    command.arg(unit);
    let output = command
        .traced_output()
        .await
        .map_err(|e| ActionErrorKind::command(&command, e))?;
    let stdout = String::from_utf8(output.stdout)?;
    if stdout.starts_with("enabled") || stdout.starts_with("linked") {
        tracing::trace!(%unit, "Is enabled");
        Ok(true)
    } else {
        tracing::trace!(%unit, "Is not enabled");
        Ok(false)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    async fn check_unit(src: &UnitSrc, dest: &Path, force: bool) -> Result<(), ActionErrorKind> {
        ConfigureInitService::check_if_systemd_unit_exists(src, dest, force).await
    }

    #[tokio::test]
    async fn rejects_existing_units_without_force() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let dest = temp_dir.path().join("nix-daemon.service");
        tokio::fs::write(&dest, "existing").await?;

        match check_unit(&UnitSrc::Literal("planned".into()), &dest, false).await {
            Err(ActionErrorKind::DifferentContent(path)) => assert_eq!(path, dest),
            other => panic!("expected DifferentContent, got {other:?}"),
        }

        match check_unit(
            &UnitSrc::Path(temp_dir.path().join("planned.service")),
            &dest,
            false,
        )
        .await
        {
            Err(ActionErrorKind::FileExists(path)) => assert_eq!(path, dest),
            other => panic!("expected FileExists, got {other:?}"),
        }

        Ok(())
    }

    #[tokio::test]
    async fn rejects_existing_symlink_to_other_unit_without_force() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let dest = temp_dir.path().join("nix-daemon.service");
        let existing_target = temp_dir.path().join("existing.service");
        tokio::fs::write(&existing_target, "unit").await?;
        tokio::fs::symlink(&existing_target, &dest).await?;

        let planned = UnitSrc::Path(temp_dir.path().join("planned.service"));
        match check_unit(&planned, &dest, false).await {
            Err(ActionErrorKind::SymlinkExists(path)) => assert_eq!(path, dest),
            other => panic!("expected SymlinkExists, got {other:?}"),
        }

        Ok(())
    }

    #[tokio::test]
    async fn allows_matching_existing_units_without_force() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let dest = temp_dir.path().join("nix-daemon.service");
        tokio::fs::write(&dest, "unit").await?;

        check_unit(&UnitSrc::Literal("unit".into()), &dest, false)
            .await
            .expect("matching literal unit should be allowed");

        let planned = temp_dir.path().join("planned.service");
        tokio::fs::write(&planned, "unit").await?;
        tokio::fs::remove_file(&dest).await?;
        tokio::fs::symlink(&planned, &dest).await?;

        check_unit(&UnitSrc::Path(planned), &dest, false)
            .await
            .expect("matching symlink unit should be allowed");

        Ok(())
    }

    #[tokio::test]
    async fn replaces_existing_units_with_force() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let dest = temp_dir.path().join("nix-daemon.service");
        tokio::fs::write(&dest, "existing").await?;

        check_unit(&UnitSrc::Literal("planned".into()), &dest, true)
            .await
            .expect("force should replace an existing literal unit");

        let planned = UnitSrc::Path(temp_dir.path().join("planned.service"));
        check_unit(&planned, &dest, true)
            .await
            .expect("force should replace an existing file unit");

        let existing_target = temp_dir.path().join("existing.service");
        tokio::fs::write(&existing_target, "unit").await?;
        tokio::fs::remove_file(&dest).await?;
        tokio::fs::symlink(&existing_target, &dest).await?;

        check_unit(&planned, &dest, true)
            .await
            .expect("force should replace an existing symlink unit");

        Ok(())
    }

    #[tokio::test]
    async fn rejects_dropin_directory_even_with_force() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let dest = temp_dir.path().join("nix-daemon.service");
        let dest_d = temp_dir.path().join("nix-daemon.service.d");
        tokio::fs::create_dir(&dest_d).await?;

        match check_unit(&UnitSrc::Literal("planned".into()), &dest, false).await {
            Err(ActionErrorKind::DirExists(path)) => assert_eq!(path, dest_d),
            other => panic!("expected DirExists with force=false, got {other:?}"),
        }

        tokio::fs::write(&dest, "existing").await?;
        match check_unit(&UnitSrc::Literal("planned".into()), &dest, true).await {
            Err(ActionErrorKind::DirExists(path)) => assert_eq!(path, dest_d),
            other => panic!("expected DirExists with force=true, got {other:?}"),
        }

        Ok(())
    }
}
