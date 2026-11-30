// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.
//! linux-sbx: `browser_navigate` waits for the page, and snapshots say how far
//! the page has loaded (#550 F2c, #873 items 2 and 3).
//!
//! Upstream returns as soon as `Page.navigate` answers, so the next snapshot
//! often reads a page that has not built its content yet, and an agent cannot
//! tell "not there" from "not loaded yet". Here the navigation polls
//! `document.readyState` and `location.href` with `Runtime.evaluate` (in the
//! extension's method allowlist) until the requested point, bounded by a
//! timeout. A timeout never stops the load (`Page.stopLoading` is not sent):
//! the result says `loaded: false` with the last ready state and the page goes
//! on loading. A `Page.navigate` `errorText` is reported on its own as
//! `navigation_not_committed`, so it is not retried as if the page were slow.
//!
//! The probe tells the new document from the one being replaced by
//! `performance.timeOrigin` (a fresh value for every document) or a changed
//! `location.href`; the old document can still answer while the navigation is
//! being committed, and its `complete` must not end the wait. When that
//! first probe did not answer, the main frame's committed `loaderId`
//! (`Page.getFrameTree`) must equal the one `Page.navigate` returned before a
//! probe counts as the new document.

use std::time::Duration;

use serde_json::{json, Value};

use super::cdp_ws::CdpConnection;
use crate::protocol::ToolResult;

/// Marker the probe expression carries, so a test CDP endpoint can answer it.
pub(crate) const NAV_PROBE_MARKER: &str = "__cuaNavProbe";
const PROBE_EXPRESSION: &str = "(function __cuaNavProbe(){return {ready_state: document.readyState, url: location.href, time_origin: performance.timeOrigin};})()";
pub(crate) const DEFAULT_TIMEOUT_MS: u64 = 15_000;
pub(crate) const MAX_TIMEOUT_MS: u64 = 60_000;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// One probe may wait this long: a renderer busy parsing a large page, or
/// blocked by a JavaScript dialog, answers late or not at all.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1_000);
/// The snapshot's `ready_state` read is best effort and must not slow a
/// snapshot down noticeably.
const SNAPSHOT_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

pub(crate) const NOT_LOADED_NEXT: &str = "The page may still be loading and it was not stopped. Read it with get_browser_state (snapshot_format \"semantic_v2\") before acting; do not navigate to the same URL again.";
pub(crate) const NOT_COMMITTED_NEXT: &str = "The address or the network failed, so no page was loaded. Check the URL or the connection instead of retrying the same navigation.";

/// How far `browser_navigate` waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitUntil {
    /// The new document exists (any ready state).
    Commit,
    /// `readyState` is `interactive` or `complete` (the default).
    DomContentLoaded,
    /// `readyState` is `complete`.
    Load,
}

impl WaitUntil {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::DomContentLoaded => "domcontentloaded",
            Self::Load => "load",
        }
    }

    fn satisfied_by(self, ready_state: &str) -> bool {
        match self {
            Self::Commit => true,
            Self::DomContentLoaded => matches!(ready_state, "interactive" | "complete"),
            Self::Load => ready_state == "complete",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NavWaitOptions {
    pub(crate) until: WaitUntil,
    pub(crate) timeout_ms: u64,
}

/// `wait_until` and `timeout_ms` from the tool arguments.
pub(crate) fn parse_options(args: &Value) -> Result<NavWaitOptions, String> {
    let until = match args.get("wait_until") {
        None | Some(Value::Null) => WaitUntil::DomContentLoaded,
        Some(Value::String(value)) => match value.as_str() {
            "commit" => WaitUntil::Commit,
            "domcontentloaded" => WaitUntil::DomContentLoaded,
            "load" => WaitUntil::Load,
            other => {
                return Err(format!(
                    "wait_until must be \"commit\", \"domcontentloaded\" or \"load\", got {other:?}"
                ))
            }
        },
        Some(_) => return Err("Field wait_until has wrong type: expected string".into()),
    };
    let timeout_ms = match args.get("timeout_ms") {
        None | Some(Value::Null) => DEFAULT_TIMEOUT_MS,
        Some(value) => match value.as_u64() {
            Some(ms) if ms <= MAX_TIMEOUT_MS => ms,
            _ => {
                return Err(format!(
                    "timeout_ms must be an integer from 0 to {MAX_TIMEOUT_MS}"
                ))
            }
        },
    };
    Ok(NavWaitOptions { until, timeout_ms })
}

/// The schema entries `browser_navigate` adds for the wait.
pub(crate) fn schema_properties() -> [(&'static str, Value); 2] {
    [
        (
            "wait_until",
            json!({
                "type": "string",
                "enum": ["commit", "domcontentloaded", "load"],
                "default": "domcontentloaded",
                "description": "How far to wait before returning: commit (the new document exists), domcontentloaded (default; readyState interactive or complete) or load (readyState complete). A wait that runs out returns loaded:false with the last ready_state; the page is not stopped."
            }),
        ),
        (
            "timeout_ms",
            json!({
                "type": "integer",
                "minimum": 0,
                "maximum": MAX_TIMEOUT_MS,
                "default": DEFAULT_TIMEOUT_MS,
                "description": "Longest wait in milliseconds (default 15000)."
            }),
        ),
    ]
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DocProbe {
    pub(crate) ready_state: String,
    pub(crate) url: String,
    time_origin: Option<f64>,
}

impl DocProbe {
    /// Whether `self` is a document other than `before`.
    fn replaces(&self, before: &DocProbe) -> bool {
        match (self.time_origin, before.time_origin) {
            (Some(now), Some(then)) if now != then => true,
            _ => self.url != before.url,
        }
    }
}

/// One CDP call bounded end to end: the deadline covers writing the frame as
/// well as waiting for the reply. `call_with_timeout` starts its own timer
/// only once the frame is written, so a writer held by another call or a peer
/// that stopped reading would otherwise outlast the navigation's timeout
/// (#550 F2c verifier F3). Dropping the call is safe: the `PendingEntry`
/// guard in `cdp_ws` removes its pending entry (#550 F2c verifier F2).
async fn call_within(
    conn: &CdpConnection,
    session: &str,
    method: &str,
    params: Value,
    limit: Duration,
) -> anyhow::Result<Value> {
    match tokio::time::timeout(
        limit,
        conn.call_with_timeout(Some(session), method, params, limit),
    )
    .await
    {
        Ok(reply) => reply,
        Err(_) => anyhow::bail!("CDP {method} did not answer within {limit:?}"),
    }
}

async fn probe_within(conn: &CdpConnection, session: &str, limit: Duration) -> Option<DocProbe> {
    let reply = call_within(
        conn,
        session,
        "Runtime.evaluate",
        json!({ "expression": PROBE_EXPRESSION, "returnByValue": true }),
        limit,
    )
    .await
    .ok()?;
    if reply.get("exceptionDetails").is_some() {
        return None;
    }
    let value = reply.pointer("/result/value")?;
    Some(DocProbe {
        ready_state: value.get("ready_state")?.as_str()?.to_owned(),
        url: value
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        time_origin: value.get("time_origin").and_then(Value::as_f64),
    })
}

/// The document as it is now; `None` when the renderer did not answer.
pub(crate) async fn probe(conn: &CdpConnection, session: &str) -> Option<DocProbe> {
    probe_within(conn, session, PROBE_TIMEOUT).await
}

/// `document.readyState` for a snapshot's `ready_state` field.
pub(crate) async fn ready_state(conn: &CdpConnection, session: &str) -> Option<String> {
    probe_within(conn, session, SNAPSHOT_PROBE_TIMEOUT)
        .await
        .map(|probe| probe.ready_state)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NavOutcome {
    pub(crate) loaded: bool,
    /// The last probe of the new document, if one answered.
    pub(crate) last: Option<DocProbe>,
}

/// Whether the tab's main frame has committed the document `loader_id`
/// names. `None` when the frame tree did not answer.
async fn main_frame_loader_is(
    conn: &CdpConnection,
    session: &str,
    loader_id: &str,
    limit: Duration,
) -> Option<bool> {
    let reply = call_within(conn, session, "Page.getFrameTree", json!({}), limit)
        .await
        .ok()?;
    let committed = reply.pointer("/frameTree/frame/loaderId")?.as_str()?;
    Some(committed == loader_id)
}

/// Polls the tab until the navigation reaches `options.until` or the timeout
/// runs out. `before` is the document probed before `Page.navigate`;
/// `loader_id` is the `loaderId` `Page.navigate` returned, absent for a
/// fragment or history navigation, which keeps the document.
///
/// When the probe before the navigation did not answer, the old document
/// cannot be recognised by its probe, so a document only counts as the new
/// one once the main frame's committed `loaderId` is the navigation's
/// (#550 F2c verifier F1). Without either, the wait runs out with
/// `loaded: false` rather than report the old document as loaded.
pub(crate) async fn wait(
    conn: &CdpConnection,
    session: &str,
    before: Option<&DocProbe>,
    loader_id: Option<&str>,
    options: NavWaitOptions,
) -> NavOutcome {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(options.timeout_ms);
    let mut last = None;
    // A fragment or history navigation keeps the document.
    let mut committed = loader_id.is_none();
    loop {
        if let (false, None, Some(loader_id)) = (committed, before, loader_id) {
            // Checked before the probe: once the frame has committed, the
            // probe that follows can only reach the new document.
            let Some(limit) = call_budget(deadline) else {
                break;
            };
            committed = main_frame_loader_is(conn, session, loader_id, limit)
                .await
                .unwrap_or(false);
        }
        if committed || before.is_some() {
            // The frame-tree check above spent part of the budget; the probe
            // gets what is left, never more (#550 F2c verifier F3).
            let Some(limit) = call_budget(deadline) else {
                break;
            };
            if let Some(now) = probe_within(conn, session, limit).await {
                let new_document = committed || before.is_some_and(|before| now.replaces(before));
                if new_document {
                    let done = options.until.satisfied_by(&now.ready_state);
                    last = Some(now);
                    if done {
                        return NavOutcome { loaded: true, last };
                    }
                }
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(remaining.min(POLL_INTERVAL)).await;
    }
    NavOutcome {
        loaded: false,
        last,
    }
}

/// The time one more CDP call of the wait may take: what is left before
/// `deadline`, capped at `PROBE_TIMEOUT`. `None` once nothing is left, so no
/// request goes out past the deadline and no call outlasts it (#550 F2c
/// verifier F3, round 3: a 50 ms floor here let `timeout_ms` 0 or a probe
/// after a slow frame tree wait up to 50 ms past the deadline).
fn call_budget(deadline: tokio::time::Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    (!left.is_zero()).then(|| left.min(PROBE_TIMEOUT))
}

/// The successful `browser_navigate` answer, loaded or not.
pub(crate) fn navigated_result(
    target_id: &str,
    tab_id: &str,
    requested_url: &str,
    options: NavWaitOptions,
    outcome: &NavOutcome,
) -> ToolResult {
    let ready_state = outcome
        .last
        .as_ref()
        .map(|probe| probe.ready_state.as_str());
    let url = outcome
        .last
        .as_ref()
        .map(|probe| probe.url.as_str())
        .filter(|url| !url.is_empty())
        .unwrap_or(requested_url);
    let mut structured = json!({
        "status": "ok",
        "target_id": target_id,
        "tab_id": tab_id,
        "url": url,
        "requested_url": requested_url,
        "refs_invalidated": true,
        "wait_until": options.until.as_str(),
        "loaded": outcome.loaded,
        "ready_state": ready_state,
    });
    let text = if outcome.loaded {
        format!(
            "navigated {tab_id} to {url} (ready_state {})",
            ready_state.unwrap_or("unknown")
        )
    } else {
        structured["timeout_ms"] = json!(options.timeout_ms);
        structured["next"] = json!(NOT_LOADED_NEXT);
        format!(
            "navigated {tab_id} to {requested_url}, but it did not reach {} within {} ms (ready_state {}). {NOT_LOADED_NEXT}",
            options.until.as_str(),
            options.timeout_ms,
            ready_state.unwrap_or("unknown")
        )
    };
    ToolResult::text(text).with_structured(structured)
}

/// `Page.navigate` answered with an `errorText`.
pub(crate) fn not_committed_result(
    target_id: &str,
    tab_id: &str,
    requested_url: &str,
    error_text: &str,
) -> ToolResult {
    ToolResult::error(format!(
        "navigation_not_committed: {requested_url} failed with {error_text}. {NOT_COMMITTED_NEXT}"
    ))
    .with_structured(json!({
        "status": "error",
        "code": "navigation_not_committed",
        "target_id": target_id,
        "tab_id": tab_id,
        "url": requested_url,
        "error_text": error_text,
        "next": NOT_COMMITTED_NEXT,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_default_to_domcontentloaded_and_fifteen_seconds() {
        let options = parse_options(&json!({})).unwrap();
        assert_eq!(options.until, WaitUntil::DomContentLoaded);
        assert_eq!(options.timeout_ms, DEFAULT_TIMEOUT_MS);
        let options = parse_options(&json!({"wait_until": "load", "timeout_ms": 0})).unwrap();
        assert_eq!(options.until, WaitUntil::Load);
        assert_eq!(options.timeout_ms, 0);
        assert!(parse_options(&json!({"wait_until": "networkidle"})).is_err());
        assert!(parse_options(&json!({"wait_until": 1})).is_err());
        assert!(parse_options(&json!({"timeout_ms": -1})).is_err());
        assert!(parse_options(&json!({"timeout_ms": MAX_TIMEOUT_MS + 1})).is_err());
        assert!(parse_options(&json!({"timeout_ms": "15000"})).is_err());
    }

    #[test]
    fn each_wait_point_accepts_only_its_ready_states() {
        for (until, loading, interactive, complete) in [
            (WaitUntil::Commit, true, true, true),
            (WaitUntil::DomContentLoaded, false, true, true),
            (WaitUntil::Load, false, false, true),
        ] {
            assert_eq!(until.satisfied_by("loading"), loading, "{until:?}");
            assert_eq!(until.satisfied_by("interactive"), interactive, "{until:?}");
            assert_eq!(until.satisfied_by("complete"), complete, "{until:?}");
        }
    }

    #[test]
    fn the_old_document_is_told_apart_by_time_origin_or_url() {
        let old = DocProbe {
            ready_state: "complete".into(),
            url: "https://a.test/".into(),
            time_origin: Some(1.0),
        };
        let same = old.clone();
        assert!(!same.replaces(&old));
        let reloaded = DocProbe {
            time_origin: Some(2.0),
            ..old.clone()
        };
        assert!(reloaded.replaces(&old));
        let moved = DocProbe {
            url: "https://b.test/".into(),
            time_origin: None,
            ..old.clone()
        };
        assert!(moved.replaces(&old));
    }

    /// A renderer that never answers: every call the wait made has timed out
    /// and left no entry behind in the connection's pending map (#550 F2c
    /// verifier F2). Real time, since the leak came from two timers racing.
    #[tokio::test]
    async fn an_unanswered_wait_leaves_no_pending_call() {
        use crate::browser::wire::memory;

        let (wire, mut peer) = memory::pair();
        let conn = CdpConnection::from_wire(wire);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let record = seen.clone();
        let server = tokio::spawn(async move {
            while let Some(frame) = peer.sent.recv().await {
                let v: Value = serde_json::from_str(&frame).unwrap();
                let method = v["method"].as_str().unwrap_or_default().to_owned();
                record.lock().unwrap().push(method);
            }
        });
        let options = NavWaitOptions {
            until: WaitUntil::DomContentLoaded,
            timeout_ms: 400,
        };
        let before = DocProbe {
            ready_state: "complete".into(),
            url: "https://a.test/".into(),
            time_origin: Some(1.0),
        };
        // The first probe answered (probes only) and it did not (frame tree
        // only, then nothing is probed).
        for before in [Some(&before), None] {
            let outcome = wait(&conn, "S1", before, Some("L_NEW"), options).await;
            assert!(!outcome.loaded);
            assert_eq!(outcome.last, None);
            assert_eq!(conn.pending_len(), 0, "before: {before:?}");
        }
        assert_eq!(probe(&conn, "S1").await, None);
        assert_eq!(ready_state(&conn, "S1").await, None);
        assert_eq!(conn.pending_len(), 0);
        server.abort();
        let methods = seen.lock().unwrap().clone();
        assert!(
            methods.iter().any(|m| m == "Runtime.evaluate"),
            "{methods:?}"
        );
        assert!(
            methods.iter().any(|m| m == "Page.getFrameTree"),
            "{methods:?}"
        );
    }

    /// A call dropped before its reply, as by an outer timeout, leaves no
    /// pending entry (#550 F2c verifier F2; the guard is in `cdp_ws`).
    #[tokio::test]
    async fn a_cancelled_call_leaves_no_pending_call() {
        use crate::browser::wire::memory;

        let (wire, _peer) = memory::pair();
        let conn = CdpConnection::from_wire(wire);
        let call = conn.call_with_timeout(
            Some("S1"),
            "Runtime.evaluate",
            json!({ "expression": PROBE_EXPRESSION, "returnByValue": true }),
            Duration::from_secs(30),
        );
        assert!(tokio::time::timeout(Duration::from_millis(50), call)
            .await
            .is_err());
        assert_eq!(conn.pending_len(), 0);
    }

    /// A writer that never finishes writing the frame, as when another call
    /// holds the socket or the peer stopped reading. The wait must still
    /// return within its timeout instead of outlasting it, and the cancelled
    /// call must leave no pending entry (#550 F2c verifier F3).
    #[tokio::test]
    async fn a_blocked_send_cannot_outlast_the_wait_timeout() {
        use crate::browser::wire::{Wire, WireReceiver, WireSender};
        use futures_util::future::BoxFuture;

        struct StalledSender;

        impl WireSender for StalledSender {
            fn send_text(&self, _text: String) -> BoxFuture<'_, anyhow::Result<()>> {
                Box::pin(std::future::pending())
            }
        }

        let wire = Wire {
            sender: Box::new(StalledSender),
            receiver: Box::pin(futures_util::stream::pending::<String>()) as WireReceiver,
        };
        let conn = CdpConnection::from_wire(wire);
        let options = NavWaitOptions {
            until: WaitUntil::DomContentLoaded,
            timeout_ms: 150,
        };
        // A fragment navigation probes straight away; a cross-document one
        // asks the frame tree first. Both stall in the send.
        for loader_id in [None, Some("L_NEW")] {
            let started = std::time::Instant::now();
            let outcome = tokio::time::timeout(
                Duration::from_secs(5),
                wait(&conn, "S1", None, loader_id, options),
            )
            .await
            .expect("the wait returned while the send was still blocked");
            assert!(!outcome.loaded);
            assert_eq!(outcome.last, None);
            assert_eq!(conn.pending_len(), 0, "loader: {loader_id:?}");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "took {:?}",
                started.elapsed()
            );
        }
    }

    /// A memory wire whose peer answers `Page.getFrameTree` with `L_NEW`
    /// after `frame_tree_delay` and never answers anything else. Returns the
    /// connection and the methods the peer received.
    fn slow_frame_tree_peer(
        frame_tree_delay: Duration,
    ) -> (CdpConnection, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use crate::browser::wire::memory;

        let (wire, mut peer) = memory::pair();
        let conn = CdpConnection::from_wire(wire);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let record = seen.clone();
        tokio::spawn(async move {
            while let Some(frame) = peer.sent.recv().await {
                let v: Value = serde_json::from_str(&frame).unwrap();
                let method = v["method"].as_str().unwrap_or_default().to_owned();
                record.lock().unwrap().push(method.clone());
                if method == "Page.getFrameTree" {
                    let inject = peer.inject.clone();
                    let id = v["id"].clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(frame_tree_delay).await;
                        let reply = json!({
                            "id": id,
                            "result": { "frameTree": { "frame": { "loaderId": "L_NEW" } } }
                        });
                        let _ = inject.send(reply.to_string());
                    });
                }
            }
        });
        (conn, seen)
    }

    /// The timeout is an absolute deadline: with nothing left no request goes
    /// out, and a 1 ms budget is not stretched to a minimum per call (#550 F2c
    /// verifier F3, round 3). Paused clock, so the bound is exact.
    #[tokio::test(start_paused = true)]
    async fn a_tiny_timeout_is_not_stretched() {
        for timeout_ms in [0, 1] {
            let (conn, seen) = slow_frame_tree_peer(Duration::from_secs(60));
            let options = NavWaitOptions {
                until: WaitUntil::DomContentLoaded,
                timeout_ms,
            };
            for loader_id in [None, Some("L_NEW")] {
                let started = tokio::time::Instant::now();
                let outcome = wait(&conn, "S1", None, loader_id, options).await;
                assert!(!outcome.loaded);
                assert!(
                    started.elapsed() <= Duration::from_millis(timeout_ms),
                    "timeout_ms {timeout_ms}, loader {loader_id:?}: took {:?}",
                    started.elapsed()
                );
                assert_eq!(conn.pending_len(), 0);
            }
            tokio::task::yield_now().await;
            if timeout_ms == 0 {
                let methods = seen.lock().unwrap().clone();
                assert!(methods.is_empty(), "{methods:?}");
            }
        }
    }

    /// The frame tree answers just before the deadline and the probe that
    /// follows never does: the probe gets only what is left, so the wait
    /// ends at the deadline (#550 F2c verifier F3, round 3: with a 50 ms
    /// floor it ran to about 199 ms of a 150 ms budget).
    #[tokio::test(start_paused = true)]
    async fn a_probe_after_a_slow_frame_tree_stops_at_the_deadline() {
        let (conn, seen) = slow_frame_tree_peer(Duration::from_millis(149));
        let options = NavWaitOptions {
            until: WaitUntil::DomContentLoaded,
            timeout_ms: 150,
        };
        let started = tokio::time::Instant::now();
        let outcome = wait(&conn, "S1", None, Some("L_NEW"), options).await;
        let took = started.elapsed();
        assert!(!outcome.loaded);
        assert!(took <= Duration::from_millis(150), "took {took:?}");
        assert_eq!(conn.pending_len(), 0);
        let methods = seen.lock().unwrap().clone();
        assert_eq!(methods, ["Page.getFrameTree", "Runtime.evaluate"]);
    }

    #[test]
    fn a_timeout_result_names_the_next_step_and_keeps_status_ok() {
        let options = parse_options(&json!({})).unwrap();
        let outcome = NavOutcome {
            loaded: false,
            last: Some(DocProbe {
                ready_state: "loading".into(),
                url: "https://slow.test/".into(),
                time_origin: Some(3.0),
            }),
        };
        let result = navigated_result("bt-1", "tab-1", "https://slow.test/", options, &outcome);
        assert_ne!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["status"], "ok");
        assert_eq!(structured["loaded"], false);
        assert_eq!(structured["ready_state"], "loading");
        assert_eq!(structured["next"], NOT_LOADED_NEXT);
        assert_eq!(structured["timeout_ms"], DEFAULT_TIMEOUT_MS);
    }

    #[test]
    fn a_failed_address_is_navigation_not_committed() {
        let result = not_committed_result(
            "bt-1",
            "tab-1",
            "https://nope.invalid/",
            "net::ERR_NAME_NOT_RESOLVED",
        );
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["code"], "navigation_not_committed");
        assert_eq!(structured["error_text"], "net::ERR_NAME_NOT_RESOLVED");
    }
}
