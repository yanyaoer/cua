// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which driver session owns which extension tab.
//!
//! One bridge connection serves every driver session: the extension sees one
//! client, and its CDP frames carry no caller. Ownership is therefore kept
//! here, per endpoint, keyed by the engine's runtime session key (the same
//! key the browser store and the session-end hooks use).
//!
//! - A tab opened through `browser_tab open` belongs to the session that
//!   opened it; a popup it opens (`tab.opened` with that tab as opener)
//!   belongs to the same session.
//! - A tab nobody opened through `browser_tab` (the blank tab
//!   `browser_prepare` opens on a first claim, a tab the extension owned
//!   before the driver connected) is shared: every session may use it.
//! - When a session ends for any reason except an idle sweep, its tabs are
//!   retired (hidden from everyone) and closed; an idle sweep only pauses
//!   the session, so its tabs stay its own.
//!
//! The engine asks [`visible_to`] when it mints tab ids at bind and
//! [`guard`] before it attaches to a tab, so a session can neither list nor
//! drive another session's tab. Both answer "allowed" for any endpoint that
//! is not an extension bridge: upstream behaviour is unchanged.

use std::collections::HashMap;
use std::sync::Mutex as StdMutex;

use serde_json::json;

use super::bridge;
use super::endpoint;
use crate::browser::refusal::{BrowserRefusal, BrowserRefusalCode};

/// Who a tab belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// Opened by (or popped up from a tab of) this runtime session.
    Session(String),
    /// Its session ended and the tab is being closed: nobody may use it.
    Retired,
}

/// Tab ownership of one extension endpoint. Tabs with no entry are shared.
#[derive(Default)]
pub struct TabOwners {
    inner: StdMutex<Inner>,
    /// Held for writing while `tab.open` is in flight and its owner is not
    /// recorded yet, for reading while `Target.getTargets` or `tab.list`
    /// (`browser_tab list`) lists tabs: a bind or list in another session
    /// never sees a just-opened tab as shared.
    pub(crate) enumeration: tokio::sync::RwLock<()>,
}

#[derive(Default)]
struct Inner {
    owners: HashMap<u64, Owner>,
    /// Popup -> opener for popups whose opener had no owner when
    /// `tab.opened` arrived. The extension can report a popup of a tab
    /// before its `tab.open` response (it waits for the debugger attach
    /// before answering), so the opener may be about to be recorded: the
    /// relation is kept and resolved by [`TabOwners::record`].
    pending: HashMap<u64, u64>,
}

impl Inner {
    /// Gives `owner` to `tab` and to every pending popup below it.
    fn assign(&mut self, tab: u64, owner: Owner) {
        let mut queue = vec![tab];
        self.owners.insert(tab, owner.clone());
        while let Some(opener) = queue.pop() {
            let children: Vec<u64> = self
                .pending
                .iter()
                .filter(|(_, parent)| **parent == opener)
                .map(|(child, _)| *child)
                .collect();
            for child in children {
                self.pending.remove(&child);
                self.owners.insert(child, owner.clone());
                queue.push(child);
            }
        }
    }
}

impl TabOwners {
    pub fn record(&self, tab: u64, session: &str) {
        self.inner
            .lock()
            .unwrap()
            .assign(tab, Owner::Session(session.to_owned()));
    }

    pub fn owner(&self, tab: u64) -> Option<Owner> {
        self.inner.lock().unwrap().owners.get(&tab).cloned()
    }

    /// Shared tabs are visible to every session, owned ones only to their
    /// session, retired ones to nobody.
    pub fn visible_to(&self, tab: u64, session: &str) -> bool {
        match self.owner(tab) {
            None => true,
            Some(Owner::Session(owner)) => owner == session,
            Some(Owner::Retired) => false,
        }
    }

    pub fn owned_by(&self, session: &str) -> Vec<u64> {
        let mut tabs: Vec<u64> = self
            .inner
            .lock()
            .unwrap()
            .owners
            .iter()
            .filter(|(_, owner)| **owner == Owner::Session(session.to_owned()))
            .map(|(tab, _)| *tab)
            .collect();
        tabs.sort_unstable();
        tabs
    }

    /// Marks every tab of `session` retired and returns them, for closing.
    pub fn retire_session(&self, session: &str) -> Vec<u64> {
        let mut inner = self.inner.lock().unwrap();
        let mut tabs = Vec::new();
        for (tab, owner) in inner.owners.iter_mut() {
            if *owner == Owner::Session(session.to_owned()) {
                *owner = Owner::Retired;
                tabs.push(*tab);
            }
        }
        tabs.sort_unstable();
        tabs
    }

    /// The tab is gone (`tab.closed`) or no longer the extension's
    /// (`tab.detached`). Pending popups of it stay shared.
    pub fn forget(&self, tab: u64) {
        let mut inner = self.inner.lock().unwrap();
        inner.owners.remove(&tab);
        inner.pending.remove(&tab);
        inner.pending.retain(|_, opener| *opener != tab);
    }

    /// A popup takes its opener's owner; a popup of a shared tab stays
    /// shared. An opener with no owner yet may be a `browser_tab open`
    /// still waiting for its response: the popup takes the owner when
    /// [`record`](Self::record) gives one to the opener.
    pub fn inherit(&self, tab: u64, opener: u64) {
        let mut inner = self.inner.lock().unwrap();
        match inner.owners.get(&opener).cloned() {
            Some(owner) => inner.assign(tab, owner),
            None => {
                inner.pending.insert(tab, opener);
            }
        }
    }
}

/// Whether `session` may see the tab behind `cdp_target_id` on the endpoint
/// `ws_url`. `true` for every endpoint that is not a live extension bridge.
pub(crate) fn visible_to(ws_url: &str, session: &str, cdp_target_id: &str) -> bool {
    let Some(tab) = endpoint::tab_of_target(cdp_target_id) else {
        return true;
    };
    match bridge::endpoint_for_url(ws_url) {
        Some(endpoint) => endpoint.owners().visible_to(tab, session),
        None => true,
    }
}

/// Refuses a call of `session` on another session's tab. Answers `Ok` for
/// every endpoint that is not a live extension bridge; a gone bridge is
/// refused by the connection itself.
pub(crate) fn guard(
    ws_url: &str,
    session: &str,
    cdp_target_id: &str,
    tab_id: &str,
) -> Result<(), BrowserRefusal> {
    if visible_to(ws_url, session, cdp_target_id) {
        return Ok(());
    }
    Err(BrowserRefusal::new(
        BrowserRefusalCode::BrowserTabNotFound,
        format!("tab {tab_id} belongs to another session"),
    )
    .with_detail(json!({"reason": "tab_not_owned_by_session"})))
}

/// Registers [`end_session`] once per process. Tab ownership outlives any
/// one tool instance, so the hook is not tied to one.
pub(crate) fn install_session_end_hook() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| crate::session::register_session_end_hook(end_session));
}

/// Session-end cleanup: every reason except an idle sweep retires the
/// session's tabs on every live bridge and closes them.
pub(crate) fn end_session(session: &str) {
    if crate::session::session_end_reason(session)
        == Some(crate::session::SessionEndReason::IdleTimeout)
    {
        return;
    }
    for endpoint in bridge::live_endpoints() {
        let tabs = endpoint.owners().retire_session(session);
        if tabs.is_empty() {
            continue;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // No runtime to send on: the tabs stay retired (unusable) until
            // the extension reports them closed or the host reconnects.
            continue;
        };
        runtime.spawn(async move {
            for tab in tabs {
                if let Err(error) = endpoint.close_tab(tab).await {
                    eprintln!(
                        "cua-driver ext-bridge: closing tab {tab} at session end failed: {error}"
                    );
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_owned_and_retired_tabs_are_visible_to_the_right_sessions() {
        let owners = TabOwners::default();
        assert!(owners.visible_to(1, "a") && owners.visible_to(1, "b"));
        owners.record(2, "a");
        assert!(owners.visible_to(2, "a"));
        assert!(!owners.visible_to(2, "b"));
        assert_eq!(owners.owned_by("a"), vec![2]);
        assert_eq!(owners.retire_session("a"), vec![2]);
        assert!(!owners.visible_to(2, "a") && !owners.visible_to(2, "b"));
        assert!(owners.owned_by("a").is_empty());
        owners.forget(2);
        assert!(owners.visible_to(2, "b"), "a closed tab id is no one's");
    }

    #[test]
    fn a_popup_takes_its_openers_owner_and_a_shared_openers_popup_stays_shared() {
        let owners = TabOwners::default();
        owners.record(2, "a");
        owners.inherit(3, 2);
        assert_eq!(owners.owner(3), Some(Owner::Session("a".into())));
        owners.inherit(4, 1);
        assert_eq!(owners.owner(4), None);
        owners.retire_session("a");
        owners.inherit(5, 2);
        assert_eq!(owners.owner(5), Some(Owner::Retired));
    }

    #[test]
    fn a_popup_reported_before_its_openers_owner_takes_it_when_recorded() {
        let owners = TabOwners::default();
        // tab.opened for 3 (and its own popup 4) before tab.open of 2 answers.
        owners.inherit(3, 2);
        owners.inherit(4, 3);
        assert_eq!(owners.owner(3), None);
        owners.record(2, "a");
        assert_eq!(owners.owned_by("a"), vec![2, 3, 4]);
        assert!(!owners.visible_to(3, "b") && !owners.visible_to(4, "b"));
        // An opener that closes before it is recorded leaves its popup shared.
        owners.inherit(6, 5);
        owners.forget(5);
        owners.record(5, "b");
        assert_eq!(owners.owner(6), None);
    }

    #[test]
    fn non_bridge_endpoints_are_never_filtered() {
        assert!(visible_to(
            "ws://127.0.0.1:9222/devtools/browser/x",
            "a",
            "ext-tab-3"
        ));
        assert!(guard("ws://127.0.0.1:9222/devtools/browser/x", "a", "T1", "t1").is_ok());
        assert!(visible_to("cua-ext-bridge://999999/gone", "a", "ext-tab-3"));
    }
}
