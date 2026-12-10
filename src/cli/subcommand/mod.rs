mod install;
mod plan;
mod repair;
mod self_test;
mod split_receipt;
mod uninstall;

use install::Install;
use plan::Plan;
use repair::Repair;
use self_test::SelfTest;
use split_receipt::SplitReceipt;
use uninstall::Uninstall;

#[allow(clippy::large_enum_variant)]
#[derive(Debug, clap::Subcommand)]
pub enum NixInstallerSubcommand {
    Install(Install),
    Repair(Repair),
    Uninstall(Uninstall),
    SelfTest(SelfTest),
    Plan(Plan),
    SplitReceipt(SplitReceipt),
}

impl NixInstallerSubcommand {
    /// The name of the subcommand, as the user gives it.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Install(_) => "install",
            Self::Repair(_) => "repair",
            Self::Uninstall(_) => "uninstall",
            Self::SelfTest(_) => "self-test",
            Self::Plan(_) => "plan",
            Self::SplitReceipt(_) => "split-receipt",
        }
    }

    /// True when the subcommand must run as `root`.
    pub fn requires_root(&self) -> bool {
        !matches!(self, Self::SelfTest(_))
    }
}
