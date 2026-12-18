//! Use the service's authenticated signaling socket for the default Windows profile.
//! The viewer keeps its own user preferences and peer-trust identity.
use anyhow::{Context, Result};
use lampodesk_control::{
    service_endpoint,
    viewer_progress::{server_authority, ViewerProgress},
};
use lampodesk_core::{
    config::Config,
    signal::{self, viewer::ViewerRoute, SignalConn},
};
use lampodesk_proto::SignalMsg;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

pub(super) async fn connect(config: &mut Config) -> Result<SignalConn> {
    let settings = tokio::time::timeout(Duration::from_secs(5), async {
        let service = lampodesk_control::connect(&service_endpoint()).await?;
        Ok::<_, anyhow::Error>(service.settings().await?)
    })
    .await
    .context("the Windows service did not respond")?
    .context("start the lampodesk Windows service to use its connection code")?;
    if !settings.enrolled {
        // An explicit viewer enrollment predating service installation can still be used.
        anyhow::ensure!(config.enrolled(), "enter a connection code for this signaling server");
        ViewerProgress::Contacting(server_authority(&config.signal_url).to_owned()).report();
        return signal::connect(config).await;
    }
    ViewerProgress::Contacting(server_authority(&settings.signal_url).to_owned()).report();
    let (setup, pipe) = tokio::time::timeout(Duration::from_secs(25), lampodesk_control::open_viewer())
        .await
        .context("the Windows service timed out connecting to the signaling server")??;
    let route: ViewerRoute = serde_json::from_value(setup)
        .map_err(|_| anyhow::anyhow!("invalid viewer network settings from the Windows service"))?;
    anyhow::ensure!(
        route.signal_url == settings.signal_url,
        "the signaling server changed; please reconnect"
    );
    config.signal_url = route.signal_url;
    config.ice_servers = route.ice_servers;
    config.ice_relay_only = route.ice_relay_only;
    Ok(bridge(pipe))
}

fn bridge<S: AsyncBufRead + AsyncWrite + Send + 'static>(pipe: S) -> SignalConn {
    let (read, mut write) = tokio::io::split(pipe);
    let (tx, mut outbound) = mpsc::unbounded_channel::<SignalMsg>();
    let (inbound, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(read);
        let upload = async {
            while let Some(message) = outbound.recv().await {
                let mut line = message.to_json();
                line.push('\n');
                if line.len() > lampodesk_control::MAX_LINE_BYTES || write.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        };
        let download = async {
            loop {
                let mut line = Vec::new();
                let mut limited = (&mut reader).take(lampodesk_control::MAX_LINE_BYTES as u64);
                if limited.read_until(b'\n', &mut line).await.is_err() || !line.ends_with(b"\n") {
                    break;
                }
                let Ok(message) = serde_json::from_slice(&line) else {
                    break;
                };
                if inbound.send(message).is_err() {
                    break;
                }
            }
        };
        tokio::select! { _ = upload => {}, _ = download => {} }
    });
    SignalConn { tx, rx }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn viewer_pipe_carries_signaling_both_ways_and_closes() {
        let (viewer, service) = tokio::io::duplex(4096);
        let mut conn = bridge(tokio::io::BufReader::new(viewer));
        let mut agent = tokio::io::BufReader::new(service);
        let connect = SignalMsg::Connect {
            device_id: "123456789".into(),
        };
        conn.tx.send(connect.clone()).unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), agent.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(SignalMsg::from_json(&line).unwrap(), connect);
        let accepted = SignalMsg::Accepted { session: "test".into() };
        agent
            .write_all(format!("{}\n", accepted.to_json()).as_bytes())
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), conn.rx.recv())
                .await
                .unwrap(),
            Some(accepted)
        );
        drop(agent);
        assert!(tokio::time::timeout(Duration::from_secs(2), conn.rx.recv())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    #[ignore = "requires an installed, enrolled Windows service"]
    async fn installed_service_authenticates_an_outgoing_viewer() {
        let mut config = Config::default();
        let connection = connect(&mut config).await.unwrap();
        assert!(config.signal_url.starts_with("wss://"));
        assert!(config.signal_key.is_empty() && config.device_secret.is_empty());
        assert!(!connection.tx.is_closed());
        drop(connection);
    }
}
