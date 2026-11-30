// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `browser_find`: locate page elements by role, accessible name or value,
//! scrolling the page's scroll container when nothing matches yet.
//!
//! It is a driver-side composite over the semantic_v2 snapshot: it scans the
//! page with its own scan budget (never the `get_browser_state` display
//! budget) and matches locally over the scanned nodes, returns at most
//! `max_matches` compact matches under a fixed byte cap, and mints one
//! snapshot so every returned ref works with `browser_click` /
//! `browser_type`.
//!
//! Scrolling asks the platform first: when a trusted CDP `mouseWheel` can be
//! delivered without raising the browser window it sends one at the
//! container's centre, and only when that route is unavailable or the wheel
//! moves nothing does it set the container's scroll offset through
//! `Runtime.evaluate`. Either way it waits for the DOM and the scroll offset
//! to settle and probes the offset afterwards, so a smooth-scrolled container
//! is reported truthfully; it stops after [`MAX_SCROLL_STEPS`] steps or at the
//! end of every scroll container.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::protocol::ToolResult;
use crate::tool::{ProtectedResourceOwnership, Tool, ToolDef};
use crate::tool_args::ArgsExt;

use super::cdp_ws::CdpConnection;
use super::engine::{BrowserEngine, SemanticListedRef, SemanticSnapshotOutcome};
use super::refusal::{BrowserRefusal, BrowserRefusalCode};
use super::semantic::{node_matches_query, query_score, SEMANTIC_SCAN_BUDGET};
use super::store::SemanticScope;
use super::tools::{browser_protected_resource_scope, browser_resource_ownership};

pub(crate) const MAX_SCROLL_STEPS: u32 = 4;
pub(crate) const DEFAULT_MAX_MATCHES: usize = 20;
pub(crate) const MAX_MAX_MATCHES: usize = 50;
pub(crate) const MAX_QUERY_CHARS: usize = 200;
const MAX_ROLE_CHARS: usize = 32;
const MAX_NAME_CHARS: usize = 64;
const MAX_VALUE_CHARS: usize = 40;
const MAX_CONTAINER_TEXT_CHARS: usize = 32;
/// The contracted hard cap on the structured answer.
const MAX_OUTPUT_BYTES: usize = 2_048;
const SETTLE_POLL: Duration = Duration::from_millis(100);
const SETTLE_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Marker the settle probe carries, so a test fixture can answer it.
#[cfg(test)]
pub(crate) const SETTLE_MARKER: &str = "__cuaFindSettle";
/// Marker the scroll plan carries, so a test fixture can answer it.
#[cfg(test)]
pub(crate) const SCROLL_PLAN_MARKER: &str = "__cuaFindScrollPlan";
/// Marker the scroll offset write carries, so a test fixture can answer it.
#[cfg(test)]
pub(crate) const SCROLL_APPLY_MARKER: &str = "__cuaFindScrollApply";
/// Marker the offset probe carries, so a test fixture can answer it.
#[cfg(test)]
pub(crate) const SCROLL_PROBE_MARKER: &str = "__cuaFindScrollProbe";

/// Pick the container to scroll for `root` (or the whole page when `root` is
/// null), remember it and its step on the document's window, and report where
/// it is and how far it is scrolled.
///
/// Without a scope the document scrolls first; once it is at its end, the
/// largest scrollable element that is not at its end. With a scope: the scope
/// itself, then its largest scrollable descendant, then its nearest scrollable
/// ancestor.
const SCROLL_PLAN_FN: &str = r#"function __cuaFindScrollPlan(root) {
  const doc = root && root.ownerDocument ? root.ownerDocument : document;
  const win = doc.defaultView || window;
  const page = doc.scrollingElement || doc.documentElement;
  const remaining = el => el === page
    ? page.scrollHeight - win.innerHeight - page.scrollTop
    : el.scrollHeight - el.clientHeight - el.scrollTop;
  const canScroll = el => {
    if (!el || el.nodeType !== 1) return false;
    if (el === page) return remaining(el) > 1;
    const style = win.getComputedStyle(el);
    const overflow = style.overflowY;
    return (overflow === 'auto' || overflow === 'scroll' || overflow === 'overlay')
      && remaining(el) > 1;
  };
  const largest = within => {
    let best = null, area = 0;
    for (const el of within.querySelectorAll('*')) {
      if (el === page || !canScroll(el)) continue;
      const r = el.getBoundingClientRect();
      const a = Math.max(0, r.width) * Math.max(0, r.height);
      if (a > area) { area = a; best = el; }
    }
    return best;
  };
  let target = null;
  if (root && root.nodeType === 1) {
    if (canScroll(root)) target = root;
    if (!target) target = largest(root);
    for (let el = root.parentElement; !target && el; el = el.parentElement) {
      if (canScroll(el)) target = el;
    }
  } else {
    target = canScroll(page) ? page : largest(doc);
  }
  win.__cuaFindTarget = target;
  if (!target) return { found: false };
  const isPage = target === page;
  const height = isPage ? win.innerHeight : target.clientHeight;
  win.__cuaFindStep = Math.max(1, Math.floor(height * 0.8));
  const before = isPage ? page.scrollTop : target.scrollTop;
  const r = isPage ? { x: 0, y: 0, width: win.innerWidth, height: win.innerHeight }
                   : target.getBoundingClientRect();
  return {
    found: true,
    page: isPage,
    tag: target.tagName.toLowerCase(),
    role: target.getAttribute('role'),
    x: r.x, y: r.y, width: r.width, height: r.height,
    before: before,
    step: win.__cuaFindStep,
  };
}"#;

/// Set the remembered container's offset one step further. With
/// `scroll-behavior: smooth` this starts an animation; the probe after the
/// settle wait reports where it actually ended up.
const SCROLL_APPLY_FN: &str = r#"function __cuaFindScrollApply(root) {
  const doc = root && root.ownerDocument ? root.ownerDocument : document;
  const win = doc.defaultView || window;
  const page = doc.scrollingElement || doc.documentElement;
  const target = win.__cuaFindTarget;
  if (!target) return { found: false };
  if (target === page) win.scrollBy(0, win.__cuaFindStep);
  else target.scrollTop = target.scrollTop + win.__cuaFindStep;
  return { found: true };
}"#;

/// Report the remembered container's current offset, after any smooth scroll
/// has settled.
const SCROLL_PROBE_FN: &str = r#"function __cuaFindScrollProbe(root) {
  const doc = root && root.ownerDocument ? root.ownerDocument : document;
  const win = doc.defaultView || window;
  const page = doc.scrollingElement || doc.documentElement;
  const target = win.__cuaFindTarget;
  if (!target) return { found: false, offset: 0, at_end: true };
  const isPage = target === page;
  const offset = isPage ? page.scrollTop : target.scrollTop;
  const limit = isPage
    ? page.scrollHeight - win.innerHeight
    : target.scrollHeight - target.clientHeight;
  return { found: true, offset: offset, at_end: offset >= limit - 1 };
}"#;

/// One sample of the page's settle signature; equal samples 100 ms apart
/// mean lazy content and any smooth scroll stopped moving.
const SETTLE_EXPRESSION: &str = "(function __cuaFindSettle() { \
    const page = document.scrollingElement || document.documentElement; \
    const win = page && page.ownerDocument ? page.ownerDocument.defaultView : window; \
    const target = (win && win.__cuaFindTarget) || page; \
    return document.readyState + '|' + document.getElementsByTagName('*').length \
      + '|' + (page ? page.scrollHeight : 0) \
      + '|' + Math.round((target && target.scrollTop) || 0); })()";

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ScrollPlan {
    pub found: bool,
    pub before: f64,
    pub step: f64,
    pub center: Option<(f64, f64)>,
    pub container: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ScrollProbe {
    pub found: bool,
    pub offset: f64,
    pub at_end: bool,
}

pub(crate) struct FindRequest {
    pub query: String,
    pub scope_ref: Option<String>,
    pub max_matches: usize,
    pub scroll: bool,
}

pub(crate) struct FindOutcome {
    pub snapshot: SemanticSnapshotOutcome,
    /// Matches in page order (exact ones first), at most `max_matches`.
    pub matches: Vec<FindMatch>,
    /// Whether every returned match contains the whole query.
    pub exact: bool,
    pub total_matches: usize,
    pub steps: u32,
    pub exhausted: bool,
    pub container: Option<Value>,
}

pub(crate) struct FindMatch {
    pub external: String,
    pub role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub visibility: &'static str,
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

fn ref_index(external: &str) -> u32 {
    external
        .rsplit(':')
        .next()
        .and_then(|index| index.parse().ok())
        .unwrap_or(u32::MAX)
}

/// Exact matches first, in the page order the semantic pager chose; partial
/// ones (highest score first) only when no node contains the whole query.
/// Returns the returned matches, whether they are exact, and how many the
/// scanned page held in all.
fn select_matches(
    outcome: &SemanticSnapshotOutcome,
    query: &str,
    max_matches: usize,
) -> (Vec<FindMatch>, bool, usize) {
    let mut listed: Vec<&SemanticListedRef> = outcome
        .refs
        .iter()
        .chain(outcome.content_refs.iter())
        .collect();
    listed.sort_by_key(|entry| ref_index(&entry.external));
    let exact: Vec<&SemanticListedRef> = listed
        .iter()
        .copied()
        .filter(|entry| node_matches_query(&entry.node, query))
        .collect();
    let is_exact = !exact.is_empty();
    let chosen = if is_exact {
        exact
    } else {
        let mut partial: Vec<&SemanticListedRef> = listed
            .into_iter()
            .filter(|entry| query_score(&entry.node, query) > 0)
            .collect();
        partial.sort_by_key(|entry| {
            (
                std::cmp::Reverse(query_score(&entry.node, query)),
                ref_index(&entry.external),
            )
        });
        partial
    };
    let total = chosen.len();
    let matches = chosen
        .into_iter()
        .take(max_matches)
        .map(|entry| FindMatch {
            external: entry.external.clone(),
            role: truncate(&entry.node.role, MAX_ROLE_CHARS),
            name: entry
                .node
                .name
                .as_deref()
                .map(|name| truncate(name, MAX_NAME_CHARS)),
            value: entry
                .node
                .value
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(|value| truncate(value, MAX_VALUE_CHARS)),
            visibility: entry.node.visibility.as_str(),
        })
        .collect();
    (matches, is_exact, total)
}

fn refuse(code: BrowserRefusalCode, message: impl Into<String>) -> BrowserRefusal {
    BrowserRefusal::new(code, message)
}

/// Run one of the scroll page functions in the scope's own frame (or the
/// page's) and return its value.
async fn call_scroll_fn(
    conn: &CdpConnection,
    cdp_session: &str,
    scope_backend_node_id: Option<i64>,
    function: &str,
) -> Result<Value, BrowserRefusal> {
    let route = |error: anyhow::Error| {
        refuse(
            BrowserRefusalCode::BrowserRouteUnavailable,
            format!("browser_find could not scroll the page: {error}"),
        )
    };
    // A scope that no longer resolves in this session (navigation, another
    // frame) falls back to the whole page instead of guessing a container.
    let scope_object = match scope_backend_node_id {
        Some(backend_node_id) => conn
            .call(
                Some(cdp_session),
                "DOM.resolveNode",
                json!({ "backendNodeId": backend_node_id }),
            )
            .await
            .ok()
            .and_then(|resolved| {
                resolved
                    .pointer("/object/objectId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }),
        None => None,
    };
    let reply = match scope_object {
        Some(object_id) => conn
            .call(
                Some(cdp_session),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": format!("function() {{ return ({function})(this); }}"),
                    "returnByValue": true,
                    "awaitPromise": false,
                }),
            )
            .await
            .map_err(route)?,
        None => conn
            .call(
                Some(cdp_session),
                "Runtime.evaluate",
                json!({
                    "expression": format!("({function})(null)"),
                    "returnByValue": true,
                    "awaitPromise": false,
                }),
            )
            .await
            .map_err(route)?,
    };
    if let Some(details) = reply.get("exceptionDetails") {
        return Err(refuse(
            BrowserRefusalCode::BrowserRouteUnavailable,
            format!("browser_find's scroll step threw in the page: {details}"),
        ));
    }
    Ok(reply
        .pointer("/result/value")
        .cloned()
        .unwrap_or(Value::Null))
}

async fn scroll_plan(
    conn: &CdpConnection,
    cdp_session: &str,
    scope_backend_node_id: Option<i64>,
) -> Result<ScrollPlan, BrowserRefusal> {
    let value = call_scroll_fn(conn, cdp_session, scope_backend_node_id, SCROLL_PLAN_FN).await?;
    if value.get("found").and_then(Value::as_bool) != Some(true) {
        return Ok(ScrollPlan {
            found: false,
            before: 0.0,
            step: 0.0,
            center: None,
            container: None,
        });
    }
    let number = |field: &str| value.get(field).and_then(Value::as_f64).unwrap_or(0.0);
    let center = Some((
        number("x") + number("width") / 2.0,
        number("y") + number("height") / 2.0,
    ));
    // The tag and role are page-controlled strings; clip them so a hostile or
    // merely verbose page cannot push the bounded answer over MAX_OUTPUT_BYTES
    // (the same reason matches clip role/name/value).
    let clipped = |field: &str| {
        value
            .get(field)
            .and_then(Value::as_str)
            .map(|text| json!(truncate(text, MAX_CONTAINER_TEXT_CHARS)))
            .unwrap_or(Value::Null)
    };
    let container = value.get("tag").map(|_| {
        json!({
            "page": value.get("page").and_then(Value::as_bool).unwrap_or(false),
            "tag": clipped("tag"),
            "role": clipped("role"),
            "x": value.get("x"),
            "y": value.get("y"),
            "width": value.get("width"),
            "height": value.get("height"),
        })
    });
    Ok(ScrollPlan {
        found: true,
        before: number("before"),
        step: number("step"),
        center,
        container,
    })
}

/// Send one trusted wheel at the container's centre, the same CDP route
/// `browser_pointer` uses.
async fn dispatch_wheel(
    conn: &CdpConnection,
    cdp_session: &str,
    (x, y): (f64, f64),
    delta_y: f64,
) -> anyhow::Result<()> {
    conn.call(
        Some(cdp_session),
        "Input.dispatchMouseEvent",
        json!({
            "type": "mouseWheel",
            "x": x,
            "y": y,
            "deltaX": 0.0,
            "deltaY": delta_y,
        }),
    )
    .await
    .map(|_| ())
}

async fn scroll_apply(
    conn: &CdpConnection,
    cdp_session: &str,
    scope_backend_node_id: Option<i64>,
) -> Result<(), BrowserRefusal> {
    call_scroll_fn(conn, cdp_session, scope_backend_node_id, SCROLL_APPLY_FN)
        .await
        .map(|_| ())
}

async fn scroll_probe(
    conn: &CdpConnection,
    cdp_session: &str,
    scope_backend_node_id: Option<i64>,
) -> Result<ScrollProbe, BrowserRefusal> {
    let value = call_scroll_fn(conn, cdp_session, scope_backend_node_id, SCROLL_PROBE_FN).await?;
    Ok(ScrollProbe {
        found: value.get("found").and_then(Value::as_bool) == Some(true),
        offset: value.get("offset").and_then(Value::as_f64).unwrap_or(0.0),
        at_end: value.get("at_end").and_then(Value::as_bool) == Some(true),
    })
}

/// Wait until two settle samples one poll apart agree, or the timeout.
async fn wait_for_settle(conn: &CdpConnection, cdp_session: &str) {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    let mut previous: Option<String> = None;
    loop {
        let sample = conn
            .call(
                Some(cdp_session),
                "Runtime.evaluate",
                json!({
                    "expression": SETTLE_EXPRESSION,
                    "returnByValue": true,
                    "awaitPromise": false,
                }),
            )
            .await
            .ok()
            .and_then(|reply| {
                reply
                    .pointer("/result/value")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        if sample.is_some() && sample == previous {
            return;
        }
        previous = sample;
        if Instant::now() + SETTLE_POLL > deadline {
            return;
        }
        tokio::time::sleep(SETTLE_POLL).await;
    }
}

impl BrowserEngine {
    pub(crate) async fn find_in_tab(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
        request: &FindRequest,
    ) -> Result<FindOutcome, BrowserRefusal> {
        // Resolve the scope once: every collection below mints a new
        // snapshot, which retires the caller's ref.
        let semantic_scope = match request.scope_ref.as_deref() {
            Some(external) => {
                let entry = self
                    .store
                    .resolve_ref(session, target_id, tab_id, external)?;
                Some(SemanticScope {
                    oopif_target_id: entry.frame.oopif_target_id,
                    backend_node_id: entry.backend_node_id,
                })
            }
            None => None,
        };
        let scope_backend_node_id = semantic_scope.as_ref().map(|scope| scope.backend_node_id);
        // Scan without a query so the scan budget, not the query's own
        // pre-filter, decides how far the page is read; matching happens
        // locally over the scanned page below.
        let collect = || {
            self.fresh_semantic_snapshot(
                session,
                target_id,
                tab_id,
                semantic_scope.clone(),
                None,
                SEMANTIC_SCAN_BUDGET,
            )
        };
        let mut snapshot = collect().await?;
        let (mut matches, mut exact, mut total_matches) =
            select_matches(&snapshot, &request.query, request.max_matches);
        let mut steps = 0;
        let mut exhausted = false;
        let mut container = None;
        if !exact && request.scroll {
            // Scrolling changes page state, so it is serialized with every
            // other mutation of this tab and needs the same live, exact
            // binding they need.
            let _mutation = self.lock_mutation(session, target_id, tab_id).await?;
            let validated = self
                .revalidate_for_mutation(session, target_id, Some(tab_id))
                .await?;
            // A trusted wheel is the design's first choice; it is unavailable
            // only for a driver-launched standalone browser on a platform
            // whose CDP input route would raise the window.
            let trusted_wheel = !(validated.record.cdp_window_id.is_some()
                && self
                    .platform
                    .standalone_trusted_input_background_limitation()
                    .is_some());
            while !exact && steps < MAX_SCROLL_STEPS {
                let plan = scroll_plan(
                    &validated.conn,
                    &validated.cdp_session,
                    scope_backend_node_id,
                )
                .await?;
                if let Some(found) = plan.container.clone() {
                    container = Some(found);
                }
                if !plan.found {
                    exhausted = true;
                    break;
                }
                let mut moved = false;
                if trusted_wheel {
                    if let Some(center) = plan.center {
                        if dispatch_wheel(
                            &validated.conn,
                            &validated.cdp_session,
                            center,
                            plan.step,
                        )
                        .await
                        .is_ok()
                        {
                            wait_for_settle(&validated.conn, &validated.cdp_session).await;
                            let probe = scroll_probe(
                                &validated.conn,
                                &validated.cdp_session,
                                scope_backend_node_id,
                            )
                            .await?;
                            moved = probe.offset > plan.before + 1.0;
                        }
                    }
                }
                if !moved {
                    scroll_apply(
                        &validated.conn,
                        &validated.cdp_session,
                        scope_backend_node_id,
                    )
                    .await?;
                    wait_for_settle(&validated.conn, &validated.cdp_session).await;
                    let probe = scroll_probe(
                        &validated.conn,
                        &validated.cdp_session,
                        scope_backend_node_id,
                    )
                    .await?;
                    moved = probe.found && probe.offset > plan.before + 1.0;
                    if !moved && probe.at_end {
                        exhausted = true;
                    }
                }
                if !moved {
                    exhausted = true;
                    break;
                }
                steps += 1;
                snapshot = collect().await?;
                (matches, exact, total_matches) =
                    select_matches(&snapshot, &request.query, request.max_matches);
            }
        }
        Ok(FindOutcome {
            snapshot,
            matches,
            exact,
            total_matches,
            steps,
            exhausted,
            container,
        })
    }
}

// ── browser_find tool ────────────────────────────────────────────────────────

pub struct BrowserFindTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserFindTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        Self {
            def: ToolDef {
                name: "browser_find".into(),
                description: "Find elements in an already-bound browser tab by role, accessible name, or value (case-insensitive substring; when nothing contains the whole query, elements sharing its words are returned and marked partial). Searches the whole semantic page, not only what get_browser_state shows, and returns at most max_matches compact matches whose refs work with browser_click and browser_type. When nothing matches and scroll is true (default), scrolls the page's scroll container (the document, or the largest scrollable element; with scope_ref, the scope's own) by most of a screen, waits for lazy content, and searches again, up to 4 times or until the container ends. Scrolling sends a trusted wheel event at the container's centre; on a driver-launched standalone browser on a platform whose CDP input would raise the window (Linux, as the platform reports it) it instead sets the container's scroll offset directly, and widgets that only move on trusted wheel events may then not scroll. Scrolling changes the page's scroll position and never moves the user's pointer or activates the window. Mints a new snapshot: refs from earlier snapshots of this tab become stale.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "target_id": { "type": "string", "description": "Opaque target id minted by get_browser_state." },
                        "tab_id": { "type": "string", "description": "Opaque tab id minted by get_browser_state." },
                        "session": super::session_schema(),
                        "query": { "type": "string", "minLength": 1, "maxLength": MAX_QUERY_CHARS, "description": "Text to find in role, accessible name, or value (case-insensitive)." },
                        "scope_ref": { "type": "string", "description": "Current page ref whose subtree is searched and, when scrolling, whose scroll container is used." },
                        "max_matches": { "type": "integer", "minimum": 1, "maximum": MAX_MAX_MATCHES, "default": DEFAULT_MAX_MATCHES, "description": "Most matches returned." },
                        "scroll": { "type": "boolean", "default": true, "description": "Scroll and search again (up to 4 times) when nothing matches. false only searches the current document." }
                    },
                    "required": ["target_id", "tab_id", "query"],
                    "additionalProperties": true
                }),
                read_only: true,
                destructive: false,
                idempotent: false,
                open_world: false,
            },
            engine,
        }
    }
}

fn explicit_session(args: &Value) -> Result<String, ToolResult> {
    let session = args
        .opt_str("session")
        .or_else(|| args.opt_str("_session_id"))
        .unwrap_or_else(|| "default".into());
    if session.is_empty() || session == "default" {
        return Err(ToolResult::error(
            "Browser targets and page refs are session-scoped capabilities - declare an explicit session (start_session) and pass its id on this call.",
        ));
    }
    Ok(session)
}

pub(crate) fn parse_find_request(args: &Value) -> Result<FindRequest, String> {
    let query = match args.get("query") {
        Some(Value::String(query)) => query.trim().to_owned(),
        Some(_) => return Err("Field query has wrong type: expected string".into()),
        None => return Err("Missing required field: query".into()),
    };
    if query.is_empty() {
        return Err("query must contain a non-space character".into());
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(format!(
            "query must be at most {MAX_QUERY_CHARS} characters"
        ));
    }
    let scope_ref = match args.get("scope_ref") {
        None | Some(Value::Null) => None,
        Some(Value::String(scope)) if !scope.is_empty() => Some(scope.clone()),
        Some(_) => return Err("scope_ref must be a non-empty page ref string".into()),
    };
    let max_matches = match args.get("max_matches") {
        None | Some(Value::Null) => DEFAULT_MAX_MATCHES,
        Some(value) => match value.as_u64() {
            Some(count) if (1..=MAX_MAX_MATCHES as u64).contains(&count) => count as usize,
            _ => {
                return Err(format!(
                    "max_matches must be an integer from 1 to {MAX_MAX_MATCHES}"
                ))
            }
        },
    };
    let scroll = match args.get("scroll") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(scroll)) => *scroll,
        Some(_) => return Err("Field scroll has wrong type: expected boolean".into()),
    };
    Ok(FindRequest {
        query,
        scope_ref,
        max_matches,
        scroll,
    })
}

fn find_hint(outcome: &FindOutcome, request: &FindRequest) -> Option<String> {
    if outcome.matches.is_empty() {
        return Some(if !request.scroll {
            "Nothing matched in the current document; retry with scroll=true or another query."
                .to_owned()
        } else if outcome.exhausted {
            format!(
                "Nothing matched after {} scroll step(s); the scroll container reached its end. Try another query or scope_ref.",
                outcome.steps
            )
        } else {
            format!(
                "Nothing matched after {} scroll step(s); call browser_find again to keep scrolling, or try another query.",
                outcome.steps
            )
        });
    }
    if !outcome.exact {
        return Some(
            "No element contains the whole query; these share some of its words.".to_owned(),
        );
    }
    None
}

#[async_trait]
impl Tool for BrowserFindTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        if matches!(adapter_id, "private_observation" | "browser_bound_input") {
            browser_resource_ownership(&self.engine, args).await
        } else {
            ProtectedResourceOwnership::UserOwned
        }
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, crate::tool::ProtectedResourceScopeError> {
        if matches!(adapter_id, "private_observation" | "browser_bound_input") {
            browser_protected_resource_scope(&self.engine, args, "browser_find").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let target_id = match args.require_str("target_id") {
            Ok(value) => value,
            Err(error) => return error,
        };
        let tab_id = match args.require_str("tab_id") {
            Ok(value) => value,
            Err(error) => return error,
        };
        let session = match explicit_session(&args) {
            Ok(value) => value,
            Err(error) => return error,
        };
        let request = match parse_find_request(&args) {
            Ok(value) => value,
            Err(error) => return ToolResult::error(error),
        };
        let outcome = match self
            .engine
            .find_in_tab(&session, &target_id, &tab_id, &request)
            .await
        {
            Ok(outcome) => outcome,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let mut matches = outcome
            .matches
            .iter()
            .map(|entry| {
                let mut value = json!({
                    "ref": entry.external,
                    "role": entry.role,
                    "name": entry.name,
                    "visibility": entry.visibility,
                });
                if let Some(text) = &entry.value {
                    value["value"] = json!(text);
                }
                value
            })
            .collect::<Vec<_>>();
        let snapshot_id = format!("p{}", outcome.snapshot.snapshot_id);
        // The contracted answer is bounded at about 2 KB. Drop the tail of the
        // matches first; if the last match and its container metadata still do
        // not fit, drop the container block; only a single clipped match with
        // no container is returned over the bound (nothing left to cut).
        let mut omitted = 0usize;
        let mut container = outcome.container.clone();
        let structured = loop {
            let value = find_structured(
                &target_id,
                &tab_id,
                &outcome,
                &snapshot_id,
                &matches,
                sized_hint(find_hint(&outcome, &request), omitted),
                container.as_ref(),
            );
            let fits = serde_json::to_vec(&value)
                .map(|bytes| bytes.len() <= MAX_OUTPUT_BYTES)
                .unwrap_or(false);
            if fits {
                break value;
            }
            if matches.len() > 1 {
                matches.pop();
                omitted += 1;
                continue;
            }
            if container.is_some() {
                container = None;
                continue;
            }
            break value;
        };
        ToolResult::text(format!(
            "find {snapshot_id} of {}: {} match(es) for {:?} after {} scroll step(s)",
            outcome.snapshot.url,
            matches.len(),
            request.query,
            outcome.steps
        ))
        .with_structured(structured)
    }
}

/// The contracted structured answer, bounded by [`MAX_OUTPUT_BYTES`] in
/// [`BrowserFindTool::invoke`].
#[allow(clippy::too_many_arguments)]
fn find_structured(
    target_id: &str,
    tab_id: &str,
    outcome: &FindOutcome,
    snapshot_id: &str,
    matches: &[Value],
    hint: Option<String>,
    container: Option<&Value>,
) -> Value {
    json!({
        "status": "ok",
        "mode": "find",
        "target_id": target_id,
        "tab_id": tab_id,
        "snapshot": {
            "id": snapshot_id,
            "format": "semantic_v2",
            "complete": outcome.snapshot.complete,
            "scanned_nodes": outcome.snapshot.selected_nodes,
            "node_budget": SEMANTIC_SCAN_BUDGET,
        },
        "match": if matches.is_empty() { "none" } else if outcome.exact { "exact" } else { "partial" },
        // #550 F2c: "none" on a page still loading is not "not there".
        "ready_state": outcome.snapshot.ready_state,
        "total_matches": outcome.total_matches,
        "matches": matches,
        "scroll": {
            "performed": outcome.steps > 0,
            "steps": outcome.steps,
            "exhausted": outcome.exhausted,
            "container": container,
        },
        "hint": hint,
    })
}

fn sized_hint(hint: Option<String>, omitted: usize) -> Option<String> {
    if omitted == 0 {
        return hint;
    }
    let note = format!(
        "{omitted} more match(es) omitted to keep the answer under {MAX_OUTPUT_BYTES} bytes."
    );
    Some(match hint {
        Some(existing) => format!("{existing} {note}"),
        None => note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_and_bounds() {
        let request = parse_find_request(&json!({ "query": "  Save " })).unwrap();
        assert_eq!(request.query, "Save");
        assert_eq!(request.max_matches, DEFAULT_MAX_MATCHES);
        assert!(request.scroll);
        assert!(request.scope_ref.is_none());

        let request =
            parse_find_request(&json!({ "query": "x", "max_matches": 50, "scroll": false }))
                .unwrap();
        assert_eq!(request.max_matches, 50);
        assert!(!request.scroll);
    }

    #[test]
    fn rejects_bad_arguments_with_exact_messages() {
        let cases = [
            (json!({}), "Missing required field: query"),
            (
                json!({ "query": "   " }),
                "query must contain a non-space character",
            ),
            (
                json!({ "query": "a".repeat(201) }),
                "query must be at most 200 characters",
            ),
            (
                json!({ "query": 7 }),
                "Field query has wrong type: expected string",
            ),
            (
                json!({ "query": "x", "max_matches": 0 }),
                "max_matches must be an integer from 1 to 50",
            ),
            (
                json!({ "query": "x", "max_matches": 51 }),
                "max_matches must be an integer from 1 to 50",
            ),
            (
                json!({ "query": "x", "scroll": "yes" }),
                "Field scroll has wrong type: expected boolean",
            ),
            (
                json!({ "query": "x", "scope_ref": "" }),
                "scope_ref must be a non-empty page ref string",
            ),
        ];
        for (args, message) in cases {
            match parse_find_request(&args) {
                Err(error) => assert_eq!(error, message, "{args}"),
                Ok(_) => panic!("{args} must be rejected"),
            }
        }
    }

    #[test]
    fn page_scripts_carry_the_markers_fixtures_answer() {
        assert!(SCROLL_PLAN_FN.contains(SCROLL_PLAN_MARKER));
        assert!(SCROLL_APPLY_FN.contains(SCROLL_APPLY_MARKER));
        assert!(SCROLL_PROBE_FN.contains(SCROLL_PROBE_MARKER));
        assert!(SETTLE_EXPRESSION.contains(SETTLE_MARKER));
    }

    #[test]
    fn truncation_keeps_short_text_and_marks_cut_text() {
        assert_eq!(truncate("Save", 8), "Save");
        assert_eq!(truncate("abcdefghij", 5), "abcd…");
        assert_eq!(truncate("éééééé", 3).chars().count(), 3);
    }
}
