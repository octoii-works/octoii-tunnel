//! Run a self-hosted relay. Set `BIND_ADDR`, `ADMISSION_KEY`, `ALLOWED_PEERS`, or `ADMIN_TOKEN` to configure it.

#[cfg(not(target_arch = "wasm32"))]
use std::{env, error::Error, io, net::SocketAddr};

#[cfg(not(target_arch = "wasm32"))]
use octoii_relay::{AdmissionPolicy, native};

#[cfg(not(target_arch = "wasm32"))]
#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let bind_addr: SocketAddr = setting("BIND_ADDR")?.as_deref().unwrap_or("127.0.0.1:3340").parse()?;
    let admission = AdmissionPolicy::from_settings(setting("ADMISSION_KEY")?.as_deref(), setting("ALLOWED_PEERS")?.as_deref())?;
    let config = native::Config {
        admission,
        traffic_meter: None,
        admin_token: setting("ADMIN_TOKEN")?,
    };
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    let shutdown = shutdown_signal()?;
    eprintln!("octoii-relay listening on {}", listener.local_addr()?);
    native::serve(listener, config, shutdown).await?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn setting(name: &str) -> Result<Option<String>, env::VarError> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    })
}

#[cfg(all(not(unix), not(target_arch = "wasm32")))]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

#[cfg(target_arch = "wasm32")]
fn main() {}
