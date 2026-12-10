use std::path::{Path, PathBuf};

use tokio::process::Command;
use tracing::{span, Span};

use crate::action::{ActionError, ActionTag, StatefulAction};
use crate::execute_command;

use crate::action::{Action, ActionDescription};
use crate::os::darwin::DiskUtilInfoOutput;

/**
Unmount an APFS volume
 */
#[derive(Debug, serde::Deserialize, serde::Serialize, Clone)]
#[serde(tag = "action_name", rename = "unmount_apfs_volume")]
pub struct UnmountApfsVolume {
    disk: PathBuf,
    name: String,
}

impl UnmountApfsVolume {
    #[tracing::instrument(level = "debug", skip_all, name = "unmount_volume", fields(nix_installer.action.operation = "plan"))]
    pub async fn plan(
        disk: impl AsRef<Path>,
        name: String,
    ) -> Result<StatefulAction<Self>, ActionError> {
        let disk = disk.as_ref().to_owned();
        Ok(Self { disk, name }.into())
    }

    #[tracing::instrument(level = "debug", skip_all, name = "unmount_volume", fields(nix_installer.action.operation = "plan"))]
    pub async fn plan_skip_if_already_mounted_to_nix(
        disk: impl AsRef<Path>,
        name: String,
    ) -> Result<StatefulAction<Self>, ActionError> {
        let diskinfo = DiskUtilInfoOutput::for_volume_name(&name).await;

        let task = Self {
            disk: disk.as_ref().to_owned(),
            name,
        };

        if let Ok(diskinfo) = diskinfo {
            if Path::new(&diskinfo.parent_whole_disk) == disk.as_ref()
                && diskinfo.mount_point.as_deref() == Some("/nix".as_ref())
            {
                return Ok(StatefulAction::skipped(task));
            }
        }

        Ok(task.into())
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "unmount_apfs_volume")]
impl Action for UnmountApfsVolume {
    fn action_tag() -> ActionTag {
        ActionTag("unmount_apfs_volume")
    }
    fn tracing_synopsis(&self) -> String {
        format!("Unmount the `{}` APFS volume", self.name)
    }

    fn tracing_span(&self) -> Span {
        span!(
            tracing::Level::DEBUG,
            "unmount_volume",
            disk = tracing::field::display(self.disk.display()),
            name = self.name,
        )
    }

    fn execute_description(&self) -> Vec<ActionDescription> {
        vec![ActionDescription::new(self.tracing_synopsis(), vec![])]
    }

    async fn execute(&mut self) -> Result<(), ActionError> {
        let currently_mounted = {
            let the_plist = DiskUtilInfoOutput::for_volume_name(&self.name)
                .await
                .map_err(Self::error)?;

            the_plist.is_mounted()
        };

        if currently_mounted {
            execute_command(
                Command::new("/usr/sbin/diskutil")
                    .process_group(0)
                    .args(["unmount", "force"])
                    .arg(&self.name)
                    .stdin(std::process::Stdio::null()),
            )
            .await
            .map_err(Self::error)?;
        } else {
            tracing::debug!("Volume was already unmounted, can skip unmounting")
        }

        Ok(())
    }

    fn revert_description(&self) -> Vec<ActionDescription> {
        vec![ActionDescription::new(self.tracing_synopsis(), vec![])]
    }

    async fn revert(&mut self) -> Result<(), ActionError> {
        let currently_mounted = {
            let the_plist = DiskUtilInfoOutput::for_volume_name(&self.name)
                .await
                .map_err(Self::error)?;

            the_plist.is_mounted()
        };

        if currently_mounted {
            execute_command(
                Command::new("/usr/sbin/diskutil")
                    .process_group(0)
                    .args(["unmount", "force"])
                    .arg(&self.name)
                    .stdin(std::process::Stdio::null()),
            )
            .await
            .map_err(Self::error)?;
        } else {
            tracing::debug!("Volume was already unmounted, can skip unmounting")
        }

        Ok(())
    }
}
