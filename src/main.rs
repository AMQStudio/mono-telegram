//! Standalone `body-telegram` Waist-2 NDJSON `stdio` body binary.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::env;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use body_telegram::{
    BlobResolver, BlobStager, DEFAULT_BODY_ID, DEFAULT_TELEGRAM_API_BASE, LiveTelegramPoller,
    LiveTelegramTransport, OfflineTelegramTransport, OutboundTelegramEvent, StagedBlob,
    TelegramBody, TelegramPluginConfig, TgUpdate, poll_error_backoff, resolve_state_dir_from_env,
};
use clap::Parser;
use monoharness_body_kit::PersistentBodyRuntime;
use monoharness_body_sdk::{
    ApprovalResolveResult, BlobGetResult, BlobPutResult, BodyId, InboundFrame, OutboundBuilder,
    PlaceId, RpcId, Waist2Response, parse_inbound_line, verify_blob_get,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

#[derive(Debug, Parser)]
#[command(name = "body-telegram", about = "Telegram Waist-2 body binary")]
struct CliArgs {
    /// Environment variable holding the Telegram Bot API token.
    #[arg(long, default_value = "TELEGRAM_BOT_TOKEN")]
    token_env: String,

    /// Telegram Bot API base URL (override for local mock HTTP tests).
    #[arg(long, default_value = DEFAULT_TELEGRAM_API_BASE)]
    api_base: String,

    /// Disable live Bot API polling and run in offline stdio conformance mode.
    #[arg(long)]
    offline: bool,

    /// Override Waist-2 body_id reported by body/discover.
    #[arg(long, default_value = DEFAULT_BODY_ID)]
    body_id: String,

    /// Optional extra places to advertise in body/discover.
    #[arg(long)]
    place: Vec<String>,
}

const TELEGRAM_CHANNEL_CAP: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundedSendStatus {
    Sent,
    Full,
    Closed,
}

fn try_send_bounded_line(
    tx: &mpsc::Sender<String>,
    line: String,
    channel: &str,
) -> BoundedSendStatus {
    match tx.try_send(line) {
        Ok(()) => BoundedSendStatus::Sent,
        Err(mpsc::error::TrySendError::Full(_)) => {
            eprintln!(
                "{{\"level\":\"warn\",\"component\":\"body-telegram.channel\",\"event\":\"channel_saturated\",\"channel\":{},\"capacity\":{}}}",
                serde_json::to_string(channel).unwrap_or_else(|_| "\"unknown\"".to_owned()),
                tx.max_capacity()
            );
            BoundedSendStatus::Full
        }
        Err(mpsc::error::TrySendError::Closed(_)) => BoundedSendStatus::Closed,
    }
}

#[derive(Default)]
struct PendingState {
    closed: bool,
    waiters: HashMap<RpcId, oneshot::Sender<Waist2Response<Value>>>,
}

type PendingMap = Arc<Mutex<PendingState>>;

fn close_pending(pending: &PendingMap) {
    let mut guard = pending.lock().expect("pending map lock");
    guard.closed = true;
    guard.waiters.clear();
}

#[derive(Clone)]
struct StdioRpcBridge {
    stdout_tx: mpsc::Sender<String>,
    pending: PendingMap,
    builder: Arc<Mutex<OutboundBuilder>>,
}

impl StdioRpcBridge {
    fn new(stdout_tx: mpsc::Sender<String>, pending: PendingMap, prefix: &str) -> Self {
        Self {
            stdout_tx,
            pending,
            builder: Arc::new(Mutex::new(OutboundBuilder::new(prefix))),
        }
    }

    fn call_blocking<P: serde::Serialize>(
        &self,
        make_req: impl FnOnce(&mut OutboundBuilder) -> monoharness_body_sdk::Waist2Request<P>,
    ) -> Result<Value, String> {
        let req = {
            let mut b = self.builder.lock().expect("outbound builder lock");
            make_req(&mut b)
        };
        let id = req
            .id
            .clone()
            .ok_or_else(|| "outbound request missing id".to_owned())?;
        let wire = serde_json::to_string(&req).map_err(|e| format!("encode RPC failed: {e}"))?;

        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().expect("pending map lock");
            if guard.closed {
                return Err("Gateway closed before replying to outbound RPC".to_owned());
            }
            guard.waiters.insert(id.clone(), tx);
        }

        match try_send_bounded_line(&self.stdout_tx, wire, "telegram.stdout") {
            BoundedSendStatus::Sent => {}
            BoundedSendStatus::Full => {
                self.pending
                    .lock()
                    .expect("pending map lock")
                    .waiters
                    .remove(&id);
                return Err("stdout channel saturated".to_owned());
            }
            BoundedSendStatus::Closed => {
                self.pending
                    .lock()
                    .expect("pending map lock")
                    .waiters
                    .remove(&id);
                return Err("stdout channel closed".to_owned());
            }
        }

        let resp = rx
            .blocking_recv()
            .map_err(|_| "Gateway closed before replying to outbound RPC".to_owned())?;
        if let Some(err) = resp.error {
            return Err(format!("Gateway RPC error [{}]: {}", err.code, err.message));
        }
        resp.result
            .ok_or_else(|| "Gateway RPC response missing result".to_owned())
    }
}

/// Whether the gateway could not take a message just now: it is stopping, or has too much to do.
/// Any other answer is final.
fn comes_too_early(err: &str) -> bool {
    !err.starts_with("Gateway RPC error [") || err.starts_with("Gateway RPC error [-32099]")
}

impl BlobResolver for StdioRpcBridge {
    fn fetch_blob(&self, blob_ref: &str) -> Result<Vec<u8>, String> {
        let blob_ref_owned = blob_ref.to_owned();
        let val = self.call_blocking(|b| b.blob_get(blob_ref_owned, None))?;
        let res: BlobGetResult =
            serde_json::from_value(val).map_err(|e| format!("invalid blob/get result: {e}"))?;
        verify_blob_get(&res, None)
            .map_err(|e| format!("blob/get verification failed [{}]: {}", e.code, e.message))?;
        res.bytes
            .map(|p| p.0)
            .ok_or_else(|| "blob/get returned no inline bytes".to_owned())
    }
}

impl BlobStager for StdioRpcBridge {
    fn stage_blob(
        &mut self,
        bytes: &[u8],
        content_type: Option<&str>,
        scope_id: Option<&str>,
    ) -> Result<StagedBlob, String> {
        let val = self.call_blocking(|b| b.blob_put(bytes, content_type, scope_id))?;
        let res: BlobPutResult =
            serde_json::from_value(val).map_err(|e| format!("invalid blob/put result: {e}"))?;
        Ok(StagedBlob {
            blob_ref: res.blob_ref,
            sha256: res.sha256,
            expires_at_ms: res.expires_at_ms,
        })
    }
}

fn load_plugin_config() -> TelegramPluginConfig {
    TelegramPluginConfig::load_or_init_from_env().unwrap_or_else(|err| {
        eprintln!("body-telegram config warning: {err}");
        TelegramPluginConfig::default()
    })
}

fn run_offline(args: CliArgs) -> Result<(), String> {
    let config = load_plugin_config();
    let mut runtime = PersistentBodyRuntime::new(resolve_state_dir_from_env());
    let mut body = TelegramBody::new(BodyId::new(args.body_id), OfflineTelegramTransport::new())
        .with_config(config);
    if !args.place.is_empty() {
        body = body.with_places(args.place.into_iter().map(PlaceId::new).collect());
    }
    let stdin = io::stdin();
    let stdout = io::stdout();
    runtime
        .run_stdio(stdin.lock(), stdout.lock(), &mut body)
        .map_err(|e| format!("body-telegram stdio error: {e}"))
}

/// Sleeps `total`, waking early when `shutdown` is set.
fn sleep_unless_shutdown(shutdown: &AtomicBool, total: Duration) {
    let deadline = std::time::Instant::now() + total;
    while !shutdown.load(Ordering::SeqCst) {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(250)));
    }
}

/// `status --json [--token-env NAME]`: readiness report, no network.
fn run_status(args: &[String]) {
    let mut token_env = "TELEGRAM_BOT_TOKEN".to_owned();
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        if a == "--token-env"
            && let Some(v) = iter.next()
        {
            token_env.clone_from(v);
        } else if let Some(v) = a.strip_prefix("--token-env=") {
            token_env = v.to_owned();
        }
    }
    let present = env::var(&token_env).is_ok_and(|v| !v.trim().is_empty());
    let mut report = if present {
        serde_json::json!({ "ready": true, "needs": [], "detail": "bot token present" })
    } else {
        serde_json::json!({
            "ready": false,
            "needs": [format!("secret:{token_env}")],
            "detail": format!("set the secret {token_env}"),
        })
    };
    let declared = monoharness_body_kit::discover_meta_from_plugin_metadata(include_str!(
        "../plugin-metadata.json"
    ));
    if let Some(meta) = declared {
        report["config_schema"] = meta["config_schema"].clone();
    }
    println!("{report}");
}

async fn wait_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    let _ = shutdown_rx.wait_for(|&v| v).await;
}

/// Processes a batch of inbound Telegram updates, stopping immediately when `shutdown` is set.
/// Returns `(next_offset, should_stop)`.
fn handle_updates_batch(
    body_poll: &Mutex<TelegramBody<LiveTelegramTransport>>,
    shutdown: &AtomicBool,
    stager_poll: &mut StdioRpcBridge,
    rpc_poll: &StdioRpcBridge,
    updates: Vec<TgUpdate>,
    mut offset: Option<i64>,
) -> (Option<i64>, bool) {
    for upd in updates {
        if shutdown.load(Ordering::SeqCst) {
            return (offset, true);
        }
        let mut kept = true;
        let translated = {
            let mut guard = body_poll.lock().expect("body lock");
            if shutdown.load(Ordering::SeqCst) {
                return (offset, true);
            }
            guard.translate_update_events(&upd, Some(stager_poll))
        };
        match translated {
            Ok(events) => {
                for ev in events {
                    match ev {
                        OutboundTelegramEvent::Percept(percept_params) => {
                            if let Err(err) = rpc_poll.call_blocking(|b| {
                                monoharness_body_sdk::Waist2Request::new(
                                    Some(b.next_rpc_id()),
                                    monoharness_body_sdk::Waist2Method::PerceptEmit,
                                    *percept_params,
                                )
                            }) {
                                eprintln!("body-telegram percept/emit failed: {err}");
                                kept &= !comes_too_early(&err);
                            }
                        }
                        OutboundTelegramEvent::ApprovalResolve(outbound) => {
                            let action_id = outbound.params.action_id.as_str().to_owned();
                            let approved = outbound.params.approved;
                            let resolver = outbound.params.resolver.clone();
                            match rpc_poll.call_blocking(|b| {
                                monoharness_body_sdk::Waist2Request::new(
                                    Some(b.next_rpc_id()),
                                    monoharness_body_sdk::Waist2Method::ApprovalResolve,
                                    outbound.params,
                                )
                            }) {
                                Ok(val) => {
                                    match serde_json::from_value::<ApprovalResolveResult>(val) {
                                        Ok(res) if res.applied => {
                                            let mut guard = body_poll.lock().expect("body lock");
                                            guard.mark_approval_resolved(
                                                &action_id, approved, &resolver,
                                            );
                                        }
                                        Ok(_) => {}
                                        Err(err) => {
                                            eprintln!(
                                                "body-telegram invalid approval/resolve result: {err}"
                                            );
                                        }
                                    }
                                }
                                Err(err) => {
                                    eprintln!("body-telegram approval/resolve failed: {err}");
                                }
                            }
                        }
                    }
                }
            }
            Err(err) => {
                eprintln!("body-telegram translate_update error: {err}");
            }
        }
        if !kept {
            // Telegram forgets what is asked past. It gives this one again.
            if shutdown.load(Ordering::SeqCst) {
                return (offset, true);
            }
            sleep_unless_shutdown(shutdown, Duration::from_secs(1));
            return (offset, shutdown.load(Ordering::SeqCst));
        }
        offset = Some(upd.update_id.saturating_add(1));
    }
    (offset, shutdown.load(Ordering::SeqCst))
}

fn run_live(args: CliArgs, token: String) -> Result<(), String> {
    let config = load_plugin_config();
    let poll_timeout_secs = config.poll_timeout_secs;
    let transport = LiveTelegramTransport::new(args.api_base.clone(), token.clone())?;
    let api_base = args.api_base;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to create tokio runtime: {e}"))?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let pending: PendingMap = Arc::new(Mutex::new(PendingState::default()));
    let (stdout_tx, mut stdout_rx) = mpsc::channel::<String>(TELEGRAM_CHANNEL_CAP);
    let (req_tx, mut req_rx) = mpsc::channel::<String>(TELEGRAM_CHANNEL_CAP);

    let bridge = StdioRpcBridge::new(stdout_tx.clone(), Arc::clone(&pending), "tg");

    let mut body = TelegramBody::new(BodyId::new(&args.body_id), transport)
        .with_config(config)
        .with_blob_resolver(Arc::new(bridge.clone()))
        .with_shutdown_flag(Arc::clone(&shutdown));
    if !args.place.is_empty() {
        body = body.with_places(args.place.into_iter().map(PlaceId::new).collect());
    }
    // The bot identity (`getMe`) is fetched by the poller task, never before the Waist-2
    // handshake: a slow or rate-limited Telegram must not delay `body.discover`.

    let state_runtime = Arc::new(Mutex::new(PersistentBodyRuntime::new(
        resolve_state_dir_from_env(),
    )));
    let body_shared = Arc::new(Mutex::new(body));

    rt.block_on(async move {
        let poller = LiveTelegramPoller::new(api_base, token)?;

        // Dedicated stdout NDJSON writer task (strictly JSON-RPC frames only).
        let writer_handle = tokio::task::spawn_blocking(move || {
            let stdout = io::stdout();
            let mut lock = stdout.lock();
            while let Some(line) = stdout_rx.blocking_recv() {
                if writeln!(lock, "{line}").is_err() || lock.flush().is_err() {
                    break;
                }
            }
        });

        // Telegram Bot API long-polling task: waiting getMe/getUpdates calls and backoff sleeps
        // are dropped immediately when `shutdown_rx` turns true.
        let body_poll = Arc::clone(&body_shared);
        let shutdown_poll = Arc::clone(&shutdown);
        let mut shutdown_poll_rx = shutdown_rx.clone();
        let stager_poll = bridge.clone();
        let rpc_poll = bridge;
        let poller_handle = tokio::spawn(async move {
            let mut stager_poll = stager_poll;
            let mut offset: Option<i64> = None;

            // Bot identity first (own task, outside the body lock), honouring `retry_after`.
            while !shutdown_poll.load(Ordering::SeqCst) {
                let res = tokio::select! {
                    biased;
                    () = wait_shutdown(&mut shutdown_poll_rx) => return,
                    res = poller.get_me() => res,
                };
                match res {
                    Ok(user) => {
                        let body_c = Arc::clone(&body_poll);
                        let _ = tokio::task::spawn_blocking(move || {
                            body_c.lock().expect("body lock").set_bot_user(user);
                        })
                        .await;
                        break;
                    }
                    Err(err) => {
                        eprintln!("body-telegram warning: bot identity unavailable ({err})");
                        tokio::select! {
                            biased;
                            () = wait_shutdown(&mut shutdown_poll_rx) => return,
                            () = tokio::time::sleep(poll_error_backoff(&err)) => {}
                        }
                    }
                }
            }

            while !shutdown_poll.load(Ordering::SeqCst) {
                let res = tokio::select! {
                    biased;
                    () = wait_shutdown(&mut shutdown_poll_rx) => break,
                    res = poller.get_updates(offset, poll_timeout_secs) => res,
                };
                match res {
                    Ok(updates) => {
                        if updates.is_empty() {
                            continue;
                        }
                        let body_c = Arc::clone(&body_poll);
                        let shutdown_c = Arc::clone(&shutdown_poll);
                        let rpc_c = rpc_poll.clone();
                        let (next_offset, should_stop, returned_stager) =
                            tokio::task::spawn_blocking(move || {
                                let (next_off, stop) = handle_updates_batch(
                                    &body_c,
                                    &shutdown_c,
                                    &mut stager_poll,
                                    &rpc_c,
                                    updates,
                                    offset,
                                );
                                (next_off, stop, stager_poll)
                            })
                            .await
                            .expect("updates batch task panicked");
                        stager_poll = returned_stager;
                        offset = next_offset;
                        if should_stop {
                            break;
                        }
                    }
                    Err(err) => {
                        eprintln!("body-telegram getUpdates error: {err}");
                        tokio::select! {
                            biased;
                            () = wait_shutdown(&mut shutdown_poll_rx) => break,
                            () = tokio::time::sleep(poll_error_backoff(&err)) => {}
                        }
                    }
                }
            }
        });

        // Stdin reader runs on a dedicated OS thread (not `spawn_blocking`) so Runtime::drop()
        // never stalls if stdin stays open after `body/shutdown`.
        let pending_reader = Arc::clone(&pending);
        let shutdown_reader = Arc::clone(&shutdown);
        let shutdown_reader_tx = shutdown_tx.clone();
        std::thread::Builder::new()
            .name("tg-stdin".to_owned())
            .spawn(move || {
                let stdin = io::stdin();
                for line_res in stdin.lock().lines() {
                    match line_res {
                        Ok(line) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            match parse_inbound_line(trimmed) {
                                Ok(InboundFrame::Response(resp)) => {
                                    if let Some(ref id) = resp.id
                                        && let Some(tx) = pending_reader
                                            .lock()
                                            .expect("pending lock")
                                            .waiters
                                            .remove(id)
                                    {
                                        let _ = tx.send(resp);
                                    }
                                }
                                Ok(InboundFrame::Request(_)) => {
                                    if matches!(
                                        try_send_bounded_line(
                                            &req_tx,
                                            trimmed.to_owned(),
                                            "telegram.inbound_req"
                                        ),
                                        BoundedSendStatus::Closed
                                    ) {
                                        break;
                                    }
                                }
                                Err(_) => {
                                    // Let PersistentBodyRuntime produce a structured JSON-RPC error.
                                    if matches!(
                                        try_send_bounded_line(
                                            &req_tx,
                                            trimmed.to_owned(),
                                            "telegram.inbound_req"
                                        ),
                                        BoundedSendStatus::Closed
                                    ) {
                                        break;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            eprintln!("body-telegram stdin read error: {err}");
                            break;
                        }
                    }
                }
                close_pending(&pending_reader);
                shutdown_reader.store(true, Ordering::SeqCst);
                let _ = shutdown_reader_tx.send(true);
            })
            .map_err(|e| format!("failed to spawn stdin reader thread: {e}"))?;

        // Request dispatcher task executing Waist-2 calls from Gateway.
        let rt_exec = Arc::clone(&state_runtime);
        let body_exec = Arc::clone(&body_shared);
        let out_exec = stdout_tx.clone();
        let shutdown_exec = Arc::clone(&shutdown);
        let shutdown_exec_tx = shutdown_tx.clone();
        let dispatch_handle = tokio::spawn(async move {
            while let Some(line) = req_rx.recv().await {
                let rt_c = Arc::clone(&rt_exec);
                let body_c = Arc::clone(&body_exec);
                let shutdown_c = Arc::clone(&shutdown_exec);
                let (reply, rpc_shutdown) = tokio::task::spawn_blocking(move || {
                    let mut runtime = rt_c.lock().expect("runtime lock");
                    let mut body = body_c.lock().expect("body lock");
                    let before = shutdown_c.load(Ordering::SeqCst);
                    let reply = runtime.dispatch_line(&line, &mut *body);
                    let after = shutdown_c.load(Ordering::SeqCst);
                    (reply, !before && after)
                })
                .await
                .unwrap_or((None, false));

                if let Some(out) = reply
                    && matches!(
                        try_send_bounded_line(&out_exec, out, "telegram.stdout"),
                        BoundedSendStatus::Closed
                    )
                {
                    break;
                }
                if rpc_shutdown {
                    let _ = shutdown_exec_tx.send(true);
                    break;
                }
            }
        });

        // Wait for stdin EOF, `body/shutdown`, or Ctrl+C.
        let mut shutdown_main_rx = shutdown_rx;
        tokio::select! {
            () = wait_shutdown(&mut shutdown_main_rx) => {}
            _ = tokio::signal::ctrl_c() => {
                shutdown.store(true, Ordering::SeqCst);
                let _ = shutdown_tx.send(true);
                close_pending(&pending);
            }
        }

        // Shutdown order:
        // 1. Mark stopping and wake the poller immediately (drops any waiting getUpdates/getMe).
        shutdown.store(true, Ordering::SeqCst);
        let _ = shutdown_tx.send(true);
        // 2. Finish already-queued inbound RPCs (including journal writes and body/shutdown reply).
        let _ = dispatch_handle.await;
        // 3. Close pending outbound RPC waiters so any blocked percept/emit exits without
        //    advancing the Telegram offset.
        close_pending(&pending);
        // 4. Wait for the poller to exit and drop its stdout_tx clones.
        let _ = poller_handle.await;
        // 5. Drop the remaining stdout_tx clones (including body.blob_resolver) so stdout flushes
        //    and the writer task exits cleanly.
        drop(stdout_tx);
        drop(body_shared);
        let _ = writer_handle.await;
        Ok(())
    })
}

fn main() {
    let raw: Vec<String> = env::args().skip(1).collect();
    if raw.first().is_some_and(|a| a == "status") {
        run_status(&raw[1..]);
        return;
    }
    let args = CliArgs::parse();
    let token = env::var(&args.token_env)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let res = match (args.offline, token) {
        (true, _) | (false, None) => run_offline(args),
        (false, Some(tok)) => run_live(args, tok),
    };

    if let Err(err) = res {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
