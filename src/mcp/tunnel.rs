//! Public access to the MCP server through your own Cloudflare relay
//! (relay/worker.js): long-polls it for requests, runs each against the
//! local server and posts the answer back.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// The Worker's address (no slash at the end).
const RELAY: &str = "https://rustudio-mcp.asrobloxplayz.workers.dev";

#[derive(Clone, Debug, Default)]
pub struct TunnelState {
    pub running: bool,
    pub connecting: bool,
    pub public_url: Option<String>,
    pub error: Option<String>,
}

pub struct PublicTunnel {
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<TunnelState>>,
    local_port: u16,
}

impl PublicTunnel {
    pub fn start(local_port: u16, token: String) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(TunnelState {
            running: true,
            connecting: true,
            public_url: None,
            error: None,
        }));
        let stop_bg = stop.clone();
        let state_bg = state.clone();
        thread::Builder::new()
            .name("mcp-relay".into())
            .spawn(move || poll(local_port, token, stop_bg, state_bg))
            .ok();
        Self { stop, state, local_port }
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    pub fn snapshot(&self) -> TunnelState {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut g) = self.state.lock() {
            g.running = false;
            g.connecting = false;
        }
    }
}

impl Drop for PublicTunnel {
    fn drop(&mut self) {
        self.stop();
    }
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build()
        .into()
}

fn poll(port: u16, token: String, stop: Arc<AtomicBool>, state: Arc<Mutex<TunnelState>>) {
    let relay = agent(Duration::from_secs(40));
    while !stop.load(Ordering::Relaxed) {
        let result = relay
            .get(format!("{RELAY}/pull/{token}"))
            .call()
            .map_err(|e| e.to_string())
            .and_then(|mut r| match r.status().as_u16() {
                204 => Ok(None),
                200 => r.body_mut().read_to_string().map(Some).map_err(|e| e.to_string()),
                s => Err(format!("relay answered HTTP {s}")),
            });
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Ok(mut g) = state.lock() {
            g.connecting = false;
            match &result {
                Ok(_) => {
                    g.public_url = Some(format!("{RELAY}/mcp"));
                    g.error = None;
                }
                Err(e) => g.error = Some(format!("Relay: {e}")),
            }
        }
        match result {
            Ok(Some(job)) => {
                let token = token.clone();
                thread::spawn(move || answer(port, &token, &job));
            }
            Ok(None) => {}
            Err(_) => thread::sleep(Duration::from_secs(3)),
        }
    }
}

fn answer(port: u16, token: &str, job: &str) {
    let Ok(job) = serde_json::from_str::<serde_json::Value>(job) else { return };
    let (Some(id), Some(body)) = (job["id"].as_str(), job["body"].as_str()) else { return };

    let mut request = agent(Duration::from_secs(150))
        .post(format!("http://127.0.0.1:{port}/mcp/{token}"))
        .header("Content-Type", "application/json");
    if let Some(s) = job["session"].as_str().filter(|s| !s.is_empty()) {
        request = request.header("Mcp-Session-Id", s);
    }
    let reply = match request.send(body.as_bytes()) {
        Ok(mut r) => {
            let status = r.status().as_u16();
            let session = r.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()).map(String::from);
            let text = r.body_mut().with_config().limit(32 << 20).read_to_string().unwrap_or_default();
            serde_json::json!({ "status": status, "session": session, "body": text })
        }
        Err(e) => serde_json::json!({ "status": 502, "body": e.to_string() }),
    };
    let _ = agent(Duration::from_secs(60))
        .post(format!("{RELAY}/reply/{token}/{id}"))
        .header("Content-Type", "application/json")
        .send(reply.to_string().as_bytes());
}
