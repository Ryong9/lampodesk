//! Local trust decisions. Only a peer identity already verified in this session may enter here.
use anyhow::{ensure, Context, Result};
use lampodesk_trust::{device_code, pc, Device, Match};
use std::path::{Path, PathBuf};

fn controller() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .with_file_name(format!("lampodesk{}", std::env::consts::EXE_SUFFIX)))
}

pub struct Decision {
    peer: Device,
    reviewed: Match,
    remember: bool,
}

pub async fn review(
    profile: &Path,
    id: &str,
    peer: &Device,
    remember_new: bool,
) -> Result<Decision> {
    review_with(
        profile,
        id,
        peer,
        remember_new,
        |previous, current| async move {
            let window = controller()?;
            let status = tokio::process::Command::new(window)
                .args(["--review-host", id, &previous, &current])
                .kill_on_drop(true)
                .status()
                .await?;
            warning_decision(status.code())
        },
    )
    .await
}

fn warning_decision(code: Option<i32>) -> Result<bool> {
    match code {
        Some(pc::CONTINUE_ONCE) => Ok(false),
        Some(pc::TRUST_AND_CONTINUE) => Ok(true),
        _ => anyhow::bail!("connection stopped because the host device code changed"),
    }
}

async fn review_with<F, Fut>(
    profile: &Path,
    id: &str,
    peer: &Device,
    remember_new: bool,
    ask: F,
) -> Result<Decision>
where
    F: FnOnce(String, String) -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    peer.validate()?;
    let reviewed = pc::list(profile)?.identify(id, &peer.key);
    let remember = match &reviewed {
        Match::Changed { expected_key } => {
            ask(device_code(expected_key)?, device_code(&peer.key)?).await?
        }
        Match::New => remember_new,
        _ => false,
    };
    Ok(Decision {
        peer: peer.clone(),
        reviewed,
        remember,
    })
}

/// The host actually admitted this viewer. A denial, timeout or cancelled warning never reaches this step.
pub async fn admitted(profile: &Path, id: &str, decision: Decision) -> Result<Option<String>> {
    let Decision {
        peer,
        reviewed,
        remember,
    } = decision;
    if matches!(reviewed, Match::New | Match::Changed { .. }) && !remember
        || reviewed == Match::Same
    {
        ensure!(
            pc::list(profile)?.identify(id, &peer.key) == reviewed,
            "trusted PC changed during connection"
        );
        return Ok(None);
    }
    let moved = match &reviewed {
        Match::Moved { old_id } => Some(old_id.clone()),
        _ => None,
    };
    let change = pc::Change::Connected {
        id: id.into(),
        device: peer,
        reviewed,
        remember,
    };
    #[cfg(windows)]
    if !lampodesk_control::elevated() {
        let window = controller()?;
        let payload = serde_json::to_string(&change)?;
        let status = tokio::process::Command::new(window)
            .args(["--save-reviewed-pc", &payload])
            .kill_on_drop(true)
            .status()
            .await?;
        ensure!(status.success(), "the trusted PC change was not saved");
        return Ok(moved);
    }
    pc::apply(profile, change).context("saving trusted PC")?;
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_or_failing_to_open_a_warning_never_grants_access() {
        for status in [None, Some(0), Some(1), Some(127)] {
            assert!(warning_decision(status).is_err());
        }
        assert!(!warning_decision(Some(40)).unwrap());
        assert!(warning_decision(Some(41)).unwrap());
    }

    // The Windows store is machine-wide and protected. This test only writes to its own temp profile.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn warning_and_success_are_separate_decisions() {
        let directory = std::env::temp_dir().join(format!("ldk-viewer-pin-{}", std::process::id()));
        let path = directory.join("test.toml");
        let id = "123456789";
        let peer = |seed| Device {
            key: lampodesk_core::enroll::proof::DeviceKey::from_seed(&[seed; 32])
                .unwrap()
                .public(),
            name: "PC".into(),
            os: "test".into(),
        };
        let (a, b) = (peer(1), peer(2));
        let unprompted = |_, _| async { panic!("unexpected warning") };
        let pending = review_with(&path, id, &a, true, unprompted).await.unwrap();
        assert!(pc::list(&path).unwrap().entries.is_empty());
        admitted(&path, id, pending).await.unwrap();
        for answer in [0, 40, 41] {
            let reviewed = review_with(&path, id, &b, true, |old, new| {
                assert_eq!(old, device_code(&a.key).unwrap());
                assert_eq!(new, device_code(&b.key).unwrap());
                std::future::ready(warning_decision(Some(answer)))
            })
            .await;
            if answer == 0 {
                assert!(reviewed.is_err());
            } else {
                admitted(&path, id, reviewed.unwrap()).await.unwrap();
            }
            let expected = if answer == 41 { &b.key } else { &a.key };
            assert_eq!(pc::list(&path).unwrap().identify(id, expected), Match::Same);
        }
        let new_id = "987654321";
        let moved = review_with(&path, new_id, &b, false, unprompted)
            .await
            .unwrap();
        assert_eq!(
            admitted(&path, new_id, moved).await.unwrap().as_deref(),
            Some(id)
        );
        let again = review_with(&path, new_id, &b, false, unprompted)
            .await
            .unwrap();
        assert_eq!(admitted(&path, new_id, again).await.unwrap(), None);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
