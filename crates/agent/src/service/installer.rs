//! The package owns the binaries. SCM owns the lifetime of the service and its agent.

use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use windows::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;
use windows::Win32::System::Services::{
    SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS, SERVICE_START, SERVICE_STOP, SERVICE_STOPPED,
};

use super::{data_dir, machine_dir, only_administrators_change, program_dir, Scm, PROGRAM};

const RETAINED: &str = "retained-by-installer";

/// The service starts with Windows. A first-time user enables sharing from the controller.
pub(super) fn new_profile() -> lampodesk_core::config::Config {
    let mut config = lampodesk_core::config::Config::default();
    config.host.sharing = false;
    config
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Action {
    Prepare,
    Activate,
    Resume,
    Remove,
    Purge,
}

/// Only trust the old profile if an administrator kept it in a protected, ordinary directory.
pub(super) fn can_resume(dir: &Path) -> Result<bool> {
    check_directory(dir)?;
    dir.join(RETAINED).try_exists().context("checking retained settings")
}

fn check_directory(dir: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(dir)?;
    const REPARSE_POINT: u32 = 0x400;
    ensure!(metadata.is_dir() && metadata.file_attributes() & REPARSE_POINT == 0 && only_administrators_change(dir)?,
        "unsafe service settings folder: {}", dir.display());
    Ok(())
}

pub fn run(action: Action) -> Result<()> {
    ensure!(lampodesk_control::elevated(), "Windows installation requires administrator rights");
    match action {
        Action::Prepare | Action::Resume => {
            let manager = Scm::open(SC_MANAGER_CONNECT)?;
            let service = match manager.service(SERVICE_STOP | SERVICE_START | SERVICE_QUERY_STATUS) {
                Ok(service) => service,
                Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() && matches!(action, Action::Prepare) => {
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            };
            if matches!(action, Action::Prepare) {
                service.stop()?;
            } else if service.status()?.dwCurrentState == SERVICE_STOPPED {
                service.start_and_wait()?;
            }
        }
        Action::Activate => {
            ensure!(super::same_file(&std::env::current_exe()?, &program_dir().join(PROGRAM)),
                "the installed agent must run from Program Files");
            crate::stop_user_agent();
            super::install_service(Some(&lampodesk_core::config::Config::default_path()), true)?;
            wait_for_agent()?;
        }
        Action::Remove | Action::Purge => {
            super::unregister_service()?;
            let data = data_dir();
            if data.try_exists()? {
                check_directory(&machine_dir())?;
                check_directory(&data)?;
                if matches!(action, Action::Purge) {
                    std::fs::remove_dir_all(data).context("removing service settings")?;
                } else {
                    std::fs::write(data.join(RETAINED), b"1").context("marking service settings for reuse")?;
                }
            }
        }
    }
    Ok(())
}

/// The SCM can report RUNNING before the console agent has opened its control pipe.
fn wait_for_agent() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async {
        let endpoint = lampodesk_control::service_endpoint();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(client) = lampodesk_control::connect(&endpoint).await {
                    if client.agent.mode == lampodesk_control::Mode::Service
                        && client.agent.agent_version == lampodesk_buildinfo::VERSION
                    {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }).await.context("waiting for this version of the service agent")
    })
}

#[cfg(test)]
#[test]
fn a_new_install_waits_for_the_user_to_enable_sharing() {
    let mut config = new_profile();
    assert!(!config.host.sharing);
    config.ensure_host_identity();
    assert!(!config.host.sharing);
}
