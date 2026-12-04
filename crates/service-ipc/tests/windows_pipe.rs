#![cfg(windows)]

use std::io::{Read, Write};
use std::num::NonZeroU64;
use std::os::windows::io::{AsHandle, FromRawHandle, OwnedHandle};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{ensure, Result};
use lampodesk_service_ipc::{instance_id, HelperChannel, ServiceChannel};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

const CHILD_MODE: &str = "LAMPODESK_IPC_TEST_ROLE";
const GENERATION: NonZeroU64 = NonZeroU64::new(41).unwrap();

struct TestChild(Child);

impl TestChild {
    fn start(id: u128, mode: &str) -> Result<Self> {
        Ok(Self(
            Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "private_pipe_handshake_and_cleanup",
                    "--nocapture",
                ])
                .env(CHILD_MODE, mode)
                .env("LAMPODESK_IPC_TEST_ID", id.to_string())
                .env("LAMPODESK_IPC_TEST_PARENT", std::process::id().to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()?,
        ))
    }

    async fn succeeded(&mut self) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let Some(status) = self.0.try_wait()? {
                    ensure!(status.success(), "child exited with {status}");
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn process_handle(pid: u32) -> Result<OwnedHandle> {
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
    }?;
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

async fn child_role(mode: &str) -> Result<()> {
    let id = std::env::var("LAMPODESK_IPC_TEST_ID")?.parse()?;
    let parent = process_handle(std::env::var("LAMPODESK_IPC_TEST_PARENT")?.parse()?)?;
    if mode == "service" {
        let _channel = ServiceChannel::accept(id, GENERATION, parent.as_handle()).await?;
        tokio::time::sleep(Duration::from_secs(15)).await;
        anyhow::bail!("service should have been terminated")
    }
    if mode == "wrong-server" {
        let wrong = process_handle(std::process::id())?;
        let err = HelperChannel::connect(id, wrong.as_handle())
            .await
            .err()
            .expect("wrong peer accepted");
        ensure!(err.to_string().contains("unexpected service process"));
        return Ok(());
    }
    if mode == "gated" {
        std::io::stdin().read_exact(&mut [0])?;
    }

    let channel = HelperChannel::connect(id, parent.as_handle()).await?;
    ensure!(channel.generation() == GENERATION);
    let mut cleaned = false;
    let result = channel
        .until_revoked(|| {
            cleaned = true;
            ensure!(mode != "fail-cleanup", "simulated cleanup failure");
            Ok(())
        })
        .await;
    ensure!(cleaned);
    if mode == "fail-cleanup" {
        ensure!(result.is_err());
    } else {
        result?;
    }
    Ok(())
}

#[tokio::test]
async fn private_pipe_handshake_and_cleanup() -> Result<()> {
    if let Ok(mode) = std::env::var(CHILD_MODE) {
        return child_role(&mode).await;
    }
    let id = instance_id();
    let mut helper = TestChild::start(id, "helper")?;
    let service = ServiceChannel::accept(id, GENERATION, helper.0.as_handle()).await?;
    let duplicate = ServiceChannel::accept(id, GENERATION, helper.0.as_handle())
        .await
        .err()
        .expect("second server claimed the live instance");
    assert!(duplicate
        .to_string()
        .contains("creating the private helper pipe"));
    service.revoke().await?;
    helper.succeeded().await
}

#[tokio::test]
async fn a_failed_cleanup_is_not_acknowledged() -> Result<()> {
    let id = instance_id();
    let mut helper = TestChild::start(id, "fail-cleanup")?;
    let service = ServiceChannel::accept(id, GENERATION, helper.0.as_handle()).await?;
    assert!(service.revoke().await.is_err());
    helper.succeeded().await
}

#[tokio::test]
async fn a_helper_cleans_up_when_the_service_process_dies() -> Result<()> {
    let id = instance_id();
    let mut service = TestChild::start(id, "service")?;
    let helper = HelperChannel::connect(id, service.0.as_handle()).await?;
    service.0.kill()?;
    let mut cleaned = false;
    tokio::time::timeout(
        Duration::from_secs(5),
        helper.until_revoked(|| {
            cleaned = true;
            Ok(())
        }),
    )
    .await??;
    assert!(cleaned);
    Ok(())
}

#[tokio::test]
async fn a_helper_refuses_a_different_server_process() -> Result<()> {
    let id = instance_id();
    let mut helper = TestChild::start(id, "wrong-server")?;
    assert!(ServiceChannel::accept(id, GENERATION, helper.0.as_handle())
        .await
        .is_err());
    helper.succeeded().await
}

#[tokio::test]
async fn the_service_rejects_another_client_then_accepts_its_helper() -> Result<()> {
    let id = instance_id();
    let mut helper = TestChild::start(id, "gated")?;
    let mut gate = helper.0.stdin.take().unwrap();
    let service_process = process_handle(std::process::id())?;
    let (service, rejected) = tokio::join!(
        ServiceChannel::accept(id, GENERATION, helper.0.as_handle()),
        async {
            let result = HelperChannel::connect(id, service_process.as_handle()).await;
            gate.write_all(&[1]).unwrap();
            result.is_err()
        }
    );
    assert!(rejected, "the unrelated process received a handshake");
    service?.revoke().await?;
    helper.succeeded().await
}
