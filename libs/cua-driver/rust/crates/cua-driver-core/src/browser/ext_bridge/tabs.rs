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
use std::time::{Duration, Instant};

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
    /// `tab.opened` arrived while a `tab.open` was unresolved. The extension
    /// can report a popup of a tab before its `tab.open` response (it waits
    /// for the debugger attach before answering), so the opener may be about
    /// to be recorded: the relation is kept and resolved by
    /// [`TabOwners::finish_open`]. A pending popup is visible to nobody.
    pending: HashMap<u64, u64>,
    /// `tab.open` calls not resolved yet, by ticket: `None` while in flight,
    /// the end of the grace period once the caller gave up waiting
    /// ([`TabOwners::abandon_open`]). While any is unresolved, a popup of an
    /// unowned tab is pending; when none is, pending popups become shared.
    opens: HashMap<u64, Option<Instant>>,
    next_ticket: u64,
}

/// How long a `tab.open` the driver stopped waiting for still holds popups
/// of unowned tabs back. Its late answer still retires the tab after this.
pub const ABANDONED_OPEN_GRACE: Duration = Duration::from_secs(60);

impl Inner {
    /// Drops abandoned opens past their grace; with no open left, pending
    /// popups become shared.
    fn settle(&mut self, now: Instant) {
        self.opens
            .retain(|_, deadline| deadline.map_or(true, |deadline| deadline > now));
        if self.opens.is_empty() {
            self.pending.clear();
        }
    }

    /// Pending popups below `tab` become shared.
    fn release(&mut self, tab: u64) {
        let mut queue = vec![tab];
        while let Some(opener) = queue.pop() {
            let children: Vec<u64> = self
                .pending
                .iter()
                .filter(|(_, parent)| **parent == opener)
                .map(|(child, _)| *child)
                .collect();
            for child in children {
                self.pending.remove(&child);
                queue.push(child);
            }
        }
    }
    /// Gives `owner` to `tab` and to every pending popup below it; returns
    /// the tabs it gave it to, `tab` first.
    fn assign(&mut self, tab: u64, owner: Owner) -> Vec<u64> {
        let mut assigned = vec![tab];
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
                assigned.push(child);
                queue.push(child);
            }
        }
        assigned
    }
}

impl TabOwners {
    #[cfg(test)]
    pub fn record(&self, tab: u64, session: &str) {
        self.inner
            .lock()
            .unwrap()
            .assign(tab, Owner::Session(session.to_owned()));
    }

    /// A `tab.open` is about to be sent; returns its ticket.
    pub(crate) fn begin_open(&self) -> u64 {
        let mut inner = self.inner.lock().unwrap();
        inner.next_ticket += 1;
        let ticket = inner.next_ticket;
        inner.opens.insert(ticket, None);
        ticket
    }

    /// The driver stopped waiting for the open `ticket` (timeout): its
    /// answer may still come, so popups of unowned tabs stay held back for
    /// [`ABANDONED_OPEN_GRACE`].
    pub(crate) fn abandon_open(&self, ticket: u64) {
        self.abandon_open_until(ticket, Instant::now() + ABANDONED_OPEN_GRACE);
    }

    fn abandon_open_until(&self, ticket: u64, deadline: Instant) {
        if let Some(slot) = self.inner.lock().unwrap().opens.get_mut(&ticket) {
            *slot = Some(deadline);
        }
    }

    /// The open `ticket` ended. `tab` is the tab it created, if any:
    /// `owner` takes it and its pending popups (returned, `tab` first);
    /// with no owner they are shared.
    pub(crate) fn finish_open(
        &self,
        ticket: u64,
        tab: Option<u64>,
        owner: Option<Owner>,
    ) -> Vec<u64> {
        let mut inner = self.inner.lock().unwrap();
        inner.opens.remove(&ticket);
        let assigned = match (tab, owner) {
            (Some(tab), Some(owner)) => inner.assign(tab, owner),
            (Some(tab), None) => {
                inner.release(tab);
                Vec::new()
            }
            (None, _) => Vec::new(),
        };
        inner.settle(Instant::now());
        assigned
    }

    pub fn owner(&self, tab: u64) -> Option<Owner> {
        self.inner.lock().unwrap().owners.get(&tab).cloned()
    }

    /// Shared tabs are visible to every session, owned ones only to their
    /// session, retired and pending ones to nobody.
    pub fn visible_to(&self, tab: u64, session: &str) -> bool {
        let mut inner = self.inner.lock().unwrap();
        inner.settle(Instant::now());
        if inner.pending.contains_key(&tab) {
            return false;
        }
        match inner.owners.get(&tab) {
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
        inner.release(tab);
    }

    /// A popup takes its opener's owner. An opener with no owner while a
    /// `tab.open` is unresolved may be that open's tab: the popup is pending
    /// (visible to nobody) until [`finish_open`](Self::finish_open) settles
    /// it. Otherwise a popup of a shared tab stays shared.
    pub fn inherit(&self, tab: u64, opener: u64) {
        let mut inner = self.inner.lock().unwrap();
        inner.settle(Instant::now());
        match inner.owners.get(&opener).cloned() {
            Some(owner) => {
                inner.assign(tab, owner);
            }
            None if !inner.opens.is_empty() => {
                inner.pending.insert(tab, opener);
            }
            None => {}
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
        let open = owners.begin_open();
        // tab.opened for 3 (and its own popup 4) before tab.open of 2 answers.
        owners.inherit(3, 2);
        owners.inherit(4, 3);
        assert_eq!(owners.owner(3), None);
        assert!(!owners.visible_to(3, "a") && !owners.visible_to(3, "b"));
        let a = Some(Owner::Session("a".into()));
        assert_eq!(owners.finish_open(open, Some(2), a), vec![2, 3, 4]);
        assert_eq!(owners.owned_by("a"), vec![2, 3, 4]);
        assert!(!owners.visible_to(3, "b") && !owners.visible_to(4, "b"));
        assert!(owners.visible_to(3, "a"));
        // An opener that closes before it is recorded leaves its popup shared.
        let open = owners.begin_open();
        owners.inherit(6, 5);
        owners.forget(5);
        assert!(owners.visible_to(6, "b"));
        owners.finish_open(open, Some(5), Some(Owner::Session("b".into())));
        assert_eq!(owners.owner(6), None);
    }

    #[test]
    fn popups_of_unowned_tabs_wait_only_while_an_open_is_unresolved() {
        let owners = TabOwners::default();
        // No open in flight: a popup of an unowned tab is shared at once.
        owners.inherit(3, 1);
        assert!(owners.visible_to(3, "b"));
        let open = owners.begin_open();
        owners.inherit(5, 4);
        assert!(!owners.visible_to(5, "a") && !owners.visible_to(5, "b"));
        // The caller gave up (timeout): still held back during the grace.
        owners.abandon_open_until(open, Instant::now() + Duration::from_secs(3600));
        assert!(!owners.visible_to(5, "b"));
        // Past the grace, popups of unowned tabs are shared again...
        owners.abandon_open_until(open, Instant::now());
        assert!(owners.visible_to(5, "b"));
        // ...and a late answer still retires the tab it opened.
        assert_eq!(
            owners.finish_open(open, Some(4), Some(Owner::Retired)),
            vec![4]
        );
        assert!(!owners.visible_to(4, "a") && !owners.visible_to(4, "b"));
        // A shared open (no owner) releases its pending popups at once even
        // while another open is still in flight.
        let other = owners.begin_open();
        let shared = owners.begin_open();
        owners.inherit(8, 7);
        assert!(!owners.visible_to(8, "b"));
        assert!(owners.finish_open(shared, Some(7), None).is_empty());
        assert!(owners.visible_to(8, "b"));
        owners.finish_open(other, None, None);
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
