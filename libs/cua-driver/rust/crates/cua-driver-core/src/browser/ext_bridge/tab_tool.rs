// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `browser_tab`: open, close, list and screenshot tabs of a binding made
//! over the extension bridge, each tab owned by the session that opened it
//! (see [`super::tabs`]).
//!
//! - `open` asks the extension for a new tab (`tab.open`), records it as the
//!   caller's, and mints a tab id on the caller's binding. The extension
//!   cannot choose the window: a tab that lands outside the bound window is
//!   closed again and the call refused rather than guessed.
//! - `list` lists the tabs of the bound window this session may use (its
//!   own and the shared ones) and mints tab ids for those the binding does
//!   not have yet (popups).
//! - `close` closes one of the caller's own tabs; a shared or foreign tab is
//!   refused.
//! - `screenshot` captures the tab's viewport without taking a snapshot, so
//!   refs from the last `get_browser_state` stay valid.
//!
//! Every action needs a binding whose endpoint is the extension bridge; any
//! other route is refused with `extension_bridge_required`.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::bridge;
use super::endpoint::{self, Endpoint};
use super::tabs::{self, Owner};
use crate::browser::engine::{BrowserEngine, TabScreenshotRequest};
use crate::browser::refusal::{BrowserRefusal, BrowserRefusalCode};
use crate::browser::store::{TabRecord, TargetRecord};
use crate::browser::tools::{
    browser_protected_resource_scope, browser_resource_ownership, capture_error_result,
    with_tab_screenshot,
};
use crate::browser::types::EndpointTransport;
use crate::image_utils::ScreenshotEncoding;
use crate::protocol::ToolResult;
use crate::tool::{ProtectedResourceOwnership, Tool, ToolDef};
use crate::tool_args::ArgsExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Open,
    Activate,
    Close,
    List,
    Screenshot,
}

impl Action {
    fn parse(args: &Value) -> Result<Self, String> {
        match args.get("action").and_then(Value::as_str) {
            Some("open") => Ok(Self::Open),
            Some("activate") => Ok(Self::Activate),
            Some("close") => Ok(Self::Close),
            Some("list") => Ok(Self::List),
            Some("screenshot") => Ok(Self::Screenshot),
            Some(other) => Err(format!(
                "action must be open, activate, close, list or screenshot, got {other:?}"
            )),
            None => Err("Missing required field: action".into()),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Activate => "activate",
            Self::Close => "close",
            Self::List => "list",
            Self::Screenshot => "screenshot",
        }
    }
}

/// `about:blank` exactly, or an `http` / `https` URL: the extension's own
/// filter (spec §7.3), checked here first so a refused URL never leaves the
/// driver.
fn allowed_url(url: &str) -> bool {
    if url == "about:blank" {
        return true;
    }
    url::Url::parse(url).is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https"))
}

fn explicit_session(args: &Value) -> Result<String, ToolResult> {
    let session = args
        .opt_str("session")
        .or_else(|| args.opt_str("_session_id"))
        .unwrap_or_else(|| "default".into());
    if session.is_empty() || session == "default" {
        return Err(ToolResult::error(
            "Browser targets and tabs are session-scoped capabilities - declare an explicit session (start_session) and pass its id on this call.",
        ));
    }
    Ok(session)
}

fn refuse(code: BrowserRefusalCode, message: impl Into<String>, reason: &str) -> BrowserRefusal {
    BrowserRefusal::new(code, message).with_detail(json!({"reason": reason}))
}

/// The binding and its live extension endpoint, or the refusal that says
/// why there is none.
fn bridge_binding(
    engine: &BrowserEngine,
    session: &str,
    target_id: &str,
) -> Result<(TargetRecord, Endpoint), BrowserRefusal> {
    let record = engine.store.get_target(session, target_id)?;
    if record.endpoint_transport != EndpointTransport::ExtensionBridge {
        return Err(refuse(
            BrowserRefusalCode::BrowserRouteUnavailable,
            "browser_tab works only on a binding made over the browser extension bridge",
            "extension_bridge_required",
        ));
    }
    let endpoint = bridge::endpoint_for_url(&record.ws_url).ok_or_else(|| {
        refuse(
            BrowserRefusalCode::BrowserBindingStale,
            "the browser extension host behind this binding is gone or restarted; prepare and bind again",
            "extension_host_changed",
        )
    })?;
    Ok((record, endpoint))
}

fn new_tab_record(
    record: &TargetRecord,
    tab_id: &str,
    tab: u64,
    url: &str,
    title: &str,
) -> TabRecord {
    TabRecord {
        tab_id: tab_id.to_owned(),
        cdp_target_id: endpoint::target_id(tab),
        title: title.to_owned(),
        url: url.to_owned(),
        // Opening a tab proves nothing about which tab the window shows.
        active: None,
        generation: record.generation,
        snapshots: HashMap::new(),
    }
}

pub struct BrowserTabTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserTabTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        tabs::install_session_end_hook();
        Self {
            def: ToolDef {
                name: "browser_tab".into(),
                description: "Manage tabs of a browser binding made over the browser extension bridge. open: open a new tab at url (http, https or about:blank) in the bound window and return its tab_id; the tab belongs to this session, other sessions cannot see or drive it, and it is closed when this session ends. list: the tabs of the bound window this session may use (its own and shared ones), with tab ids, including popups its tabs opened. close: close one of this session's own tabs. screenshot: capture the tab's viewport as a PNG without taking a page snapshot, so refs from the last get_browser_state stay valid. Refused with extension_bridge_required on any other browser route.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["open", "close", "list", "screenshot", "activate"], "description": "Open, close, list or capture tabs. activate focuses a tab owned by this session and its window." },
                        "session": crate::browser::required_session_schema(),
                        "target_id": { "type": "string", "description": "Opaque target id minted by get_browser_state." },
                        "tab_id": { "type": "string", "description": "Tab to close, activate or capture." },
                        "url": { "type": "string", "description": "Address to open (open): http, https or exactly about:blank." },
                        "active": { "type": "boolean", "default": true, "description": "Make the new tab the window's selected tab (open)." }
                    },
                    "required": ["action", "session", "target_id"],
                    "additionalProperties": true
                }),
                read_only: false,
                destructive: true,
                idempotent: false,
                open_world: true,
            },
            engine,
        }
    }

    async fn open(
        &self,
        session: &str,
        target_id: &str,
        args: &Value,
    ) -> Result<Value, BrowserRefusal> {
        let url = args
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| {
                refuse(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    "open needs a url",
                    "url_required",
                )
            })?;
        if !allowed_url(url) {
            return Err(refuse(
                BrowserRefusalCode::BrowserRouteUnavailable,
                "only http, https and about:blank can be opened",
                "url_denied",
            ));
        }
        let active = args.get("active").and_then(Value::as_bool).unwrap_or(true);
        let (record, endpoint) = bridge_binding(&self.engine, session, target_id)?;
        let tab = endpoint
            .open_tab(session, url, active)
            .await
            .map_err(|error| {
                refuse(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    format!("the extension could not open the tab: {error}"),
                    "tab_open_failed",
                )
            })?;
        let window = endpoint.window_of(tab).await;
        if record.cdp_window_id.is_none() || window.as_ref().ok() != record.cdp_window_id.as_ref() {
            let _ = endpoint.close_tab(tab).await;
            return Err(refuse(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the new tab opened outside the bound browser window and was closed again; \
                 bind the window the browser opens new tabs in",
                "tab_opened_in_another_window",
            ));
        }
        let tab_id = self.engine.store.mint_tab_id();
        let tab_record = new_tab_record(&record, &tab_id, tab, url, "");
        self.engine
            .store
            .update_target(session, target_id, |target| {
                target.tabs.insert(tab_id.clone(), tab_record);
            });
        Ok(json!({
            "status": "ok",
            "action": "open",
            "target_id": target_id,
            "tab_id": tab_id,
            "url": url,
            "active": active,
            "next": "call get_browser_state with this tab_id to read the page",
        }))
    }

    async fn list(&self, session: &str, target_id: &str) -> Result<Value, BrowserRefusal> {
        let (record, endpoint) = bridge_binding(&self.engine, session, target_id)?;
        let listed = endpoint.list_tabs().await.map_err(|error| {
            refuse(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!("the extension could not list its tabs: {error}"),
                "tab_list_failed",
            )
        })?;
        let owners = endpoint.owners();
        let known: HashMap<String, String> = record
            .tabs
            .values()
            .map(|tab| (tab.cdp_target_id.clone(), tab.tab_id.clone()))
            .collect();
        let mut minted = Vec::new();
        let mut tabs = Vec::new();
        for entry in listed {
            if Some(entry.window) != record.cdp_window_id || !owners.visible_to(entry.tab, session)
            {
                continue;
            }
            let cdp_target_id = endpoint::target_id(entry.tab);
            let tab_id = match known.get(&cdp_target_id) {
                Some(tab_id) => tab_id.clone(),
                None => {
                    let tab_id = self.engine.store.mint_tab_id();
                    minted.push(new_tab_record(
                        &record,
                        &tab_id,
                        entry.tab,
                        &entry.url,
                        &entry.title,
                    ));
                    tab_id
                }
            };
            tabs.push(json!({
                "tab_id": tab_id,
                "url": entry.url,
                "title": entry.title,
                "owned": owners.owner(entry.tab) == Some(Owner::Session(session.to_owned())),
            }));
        }
        if !minted.is_empty() {
            self.engine
                .store
                .update_target(session, target_id, |target| {
                    for tab in minted {
                        target.tabs.insert(tab.tab_id.clone(), tab);
                    }
                });
        }
        Ok(json!({
            "status": "ok",
            "action": "list",
            "target_id": target_id,
            "tabs": tabs,
        }))
    }

    fn owned_tab(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
    ) -> Result<(Endpoint, u64), BrowserRefusal> {
        let (record, endpoint) = bridge_binding(&self.engine, session, target_id)?;
        let not_found = || {
            refuse(
                BrowserRefusalCode::BrowserTabNotFound,
                format!("tab {tab_id} is not known for target {target_id}"),
                "tab_not_found",
            )
        };
        let tab = record
            .tabs
            .get(tab_id)
            .and_then(|tab| endpoint::tab_of_target(&tab.cdp_target_id))
            .ok_or_else(not_found)?;
        if endpoint.owners().owner(tab) != Some(Owner::Session(session.to_owned())) {
            return Err(refuse(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                format!("tab {tab_id} was not opened by this session"),
                "tab_not_owned_by_session",
            ));
        }
        Ok((endpoint, tab))
    }

    async fn activate(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
    ) -> Result<Value, BrowserRefusal> {
        let (endpoint, tab) = self.owned_tab(session, target_id, tab_id)?;
        endpoint.activate_tab(tab).await.map_err(|error| {
            let (code, reason) = match error.split_once(':').map(|(code, _)| code) {
                Some("tab_gone") => (BrowserRefusalCode::BrowserTabNotFound, "tab_not_found"),
                Some("timeout") => (
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    "tab_activate_timeout",
                ),
                _ => (
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    "tab_activate_failed",
                ),
            };
            refuse(
                code,
                format!("the extension could not activate the tab: {error}"),
                reason,
            )
        })?;
        Ok(json!({
            "status": "ok",
            "action": "activate",
            "target_id": target_id,
            "tab_id": tab_id,
            "activated": true,
        }))
    }

    async fn close(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
    ) -> Result<Value, BrowserRefusal> {
        let (endpoint, tab) = self.owned_tab(session, target_id, tab_id)?;
        endpoint.close_tab(tab).await.map_err(|error| {
            refuse(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!("the extension could not close the tab: {error}"),
                "tab_close_failed",
            )
        })?;
        self.engine
            .store
            .update_target(session, target_id, |target| {
                target.tabs.shift_remove(tab_id);
            });
        Ok(json!({
            "status": "ok",
            "action": "close",
            "target_id": target_id,
            "tab_id": tab_id,
            "closed": true,
        }))
    }

    async fn screenshot(&self, session: &str, target_id: &str, tab_id: &str) -> ToolResult {
        if let Err(refusal) = bridge_binding(&self.engine, session, target_id) {
            return refusal.to_tool_result();
        }
        // This action takes no image options: the documented default of
        // TabScreenshotRequest is the full viewport at native resolution, PNG.
        let request = TabScreenshotRequest {
            max_dim: 0,
            encoding: ScreenshotEncoding::Png,
            clip: None,
        };
        let screenshot = match self
            .engine
            .capture_tab_screenshot(session, target_id, tab_id, request)
            .await
        {
            Ok(screenshot) => screenshot,
            Err(error) => return capture_error_result(error),
        };
        let result = ToolResult::text(format!(
            "screenshot of tab {tab_id}: {}x{}",
            screenshot.width, screenshot.height
        ))
        .with_structured(json!({
            "status": "ok",
            "action": "screenshot",
            "target_id": target_id,
            "tab_id": tab_id,
        }));
        with_tab_screenshot(result, screenshot)
    }

    /// Scope of `open` / `list`, which name no tab: the binding and its live
    /// extension instance.
    fn window_scope(
        &self,
        session: &str,
        args: &Value,
        action: Action,
    ) -> Result<Value, crate::tool::ProtectedResourceScopeError> {
        let target_id = args
            .get("target_id")
            .and_then(Value::as_str)
            .filter(|target| !target.is_empty())
            .ok_or_else(|| "the browser operation requires an exact target_id".to_owned())?;
        let (record, _endpoint) = bridge_binding(&self.engine, session, target_id)?;
        let requested_origin = match action {
            Action::Open => {
                let url = args
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "browser_tab open requires a url".to_owned())?;
                if url == "about:blank" {
                    Some("about:".to_owned())
                } else {
                    let parsed = url::Url::parse(url)
                        .map_err(|_| "the url to open is invalid".to_owned())?;
                    Some(parsed.origin().ascii_serialization())
                }
            }
            _ => None,
        };
        Ok(json!({
            "kind": "authenticated_browser_window",
            "target_id": target_id,
            "pid": record.pid,
            "process_fingerprint": record.fingerprint,
            "binding_generation": record.generation,
            "endpoint": record.ws_url,
            "cdp_window_id": record.cdp_window_id,
            "requested_origin": requested_origin,
            "action_class": if action == Action::Open { "tab_open" } else { "tab_list" },
        }))
    }
}

#[async_trait]
impl Tool for BrowserTabTool {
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
        if !matches!(adapter_id, "private_observation" | "browser_bound_input") {
            return Ok(None);
        }
        let action = Action::parse(args)?;
        match action {
            Action::Close | Action::Activate | Action::Screenshot => {
                let mut scope =
                    browser_protected_resource_scope(&self.engine, args, "browser_tab").await?;
                if let Some(scope) = scope.as_mut() {
                    scope["action_class"] = json!(match action {
                        Action::Close => "tab_close",
                        Action::Activate => "tab_activate",
                        _ => "page_observation",
                    });
                }
                Ok(scope)
            }
            Action::Open | Action::List => {
                let session = args
                    .get("session")
                    .and_then(Value::as_str)
                    .filter(|session| !session.is_empty())
                    .ok_or_else(|| {
                        "the browser operation requires an explicit session".to_owned()
                    })?;
                let runtime_session = crate::tool::current_dispatch_authorization_context()
                    .map(|context| context.runtime_session_key(session))
                    .unwrap_or_else(|| session.to_owned());
                self.window_scope(&runtime_session, args, action).map(Some)
            }
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let action = match Action::parse(&args) {
            Ok(action) => action,
            Err(error) => return ToolResult::error(error),
        };
        let session = match explicit_session(&args) {
            Ok(session) => session,
            Err(error) => return error,
        };
        let target_id = match args.require_str("target_id") {
            Ok(value) => value,
            Err(error) => return error,
        };
        let tab_id = match action {
            Action::Close | Action::Activate | Action::Screenshot => {
                match args.require_str("tab_id") {
                    Ok(value) => value,
                    Err(error) => return error,
                }
            }
            Action::Open | Action::List => String::new(),
        };
        let outcome = match action {
            Action::Open => self.open(&session, &target_id, &args).await,
            Action::List => self.list(&session, &target_id).await,
            Action::Close => self.close(&session, &target_id, &tab_id).await,
            Action::Activate => self.activate(&session, &target_id, &tab_id).await,
            Action::Screenshot => return self.screenshot(&session, &target_id, &tab_id).await,
        };
        match outcome {
            Ok(structured) => ToolResult::text(format!(
                "browser_tab {} on {target_id}: ok",
                action.as_str()
            ))
            .with_structured(structured),
            Err(refusal) => refusal.to_tool_result(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_http_https_and_exact_about_blank_may_be_opened() {
        for url in [
            "https://example.test/a",
            "http://127.0.0.1:8080/",
            "about:blank",
        ] {
            assert!(allowed_url(url), "{url}");
        }
        for url in [
            "file:///etc/passwd",
            "about:blank#x",
            "about:config",
            "chrome://settings",
            "javascript:alert(1)",
            "data:text/html,x",
            "view-source:https://example.test/",
            "not a url",
        ] {
            assert!(!allowed_url(url), "{url}");
        }
    }

    #[test]
    fn actions_parse_and_unknown_ones_are_named() {
        assert_eq!(Action::parse(&json!({"action": "open"})), Ok(Action::Open));
        assert!(Action::parse(&json!({"action": "claim"}))
            .unwrap_err()
            .contains("\"claim\""));
        assert!(Action::parse(&json!({})).is_err());
    }
}
