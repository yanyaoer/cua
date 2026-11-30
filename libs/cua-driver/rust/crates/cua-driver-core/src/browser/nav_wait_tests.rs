// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.
//! linux-sbx: tests for the navigation wait, `ready_state`, outline `href`
//! and the typed value a semantic_v2 snapshot reads back (#550 F2c). The
//! `v2_tests` fixture answers `Page.navigate` and the navigation probe
//! through [`navigate`] and [`probe`].

use std::collections::VecDeque;
use std::time::Instant;

use serde_json::{json, Value};

use super::mock_cdp::MockReply;
use super::semantic::{
    build_dom_index, compose_accessibility_tree, LayoutIndex, Viewport,
    DEFAULT_SEMANTIC_NODE_BUDGET,
};
use super::store::FrameRef;
use super::tools::BrowserNavigateTool;
use super::v2_tests::{
    bind, find, fixture_with, recorded_calls, semantic_snapshot, structured, Fixture,
};
use crate::tool::Tool;

const SESSION: &str = "run-v2";

/// The fixture tab's document as the navigation probe sees it.
#[derive(Debug, Clone)]
pub(super) struct NavFixture {
    /// Ready states the new document reports, one per probe; the last one
    /// repeats.
    pub(super) states: VecDeque<&'static str>,
    pub(super) error_text: Option<&'static str>,
    pub(super) same_document: bool,
    /// Probes after `Page.navigate` that still reach the old document, as
    /// while Chromium commits the navigation.
    pub(super) stale_probes: u32,
    /// Probes answered since the last `Page.navigate`.
    pub(super) probes_after_navigate: usize,
    /// The probe before `Page.navigate` fails (a renderer that did not
    /// answer in time).
    pub(super) first_probe_fails: bool,
    navigated: bool,
    /// Bumped by every cross-document navigation (`performance.timeOrigin`).
    document: u32,
    url: Option<String>,
    pending_url: Option<String>,
}

impl Default for NavFixture {
    fn default() -> Self {
        Self {
            states: VecDeque::from(["complete"]),
            error_text: None,
            same_document: false,
            stale_probes: 0,
            probes_after_navigate: 0,
            first_probe_fails: false,
            navigated: false,
            document: 0,
            url: None,
            pending_url: None,
        }
    }
}

pub(super) fn navigate(nav: &mut NavFixture, params: &Value) -> MockReply {
    if let Some(error_text) = nav.error_text {
        return MockReply::ok(json!({
            "frameId": "F_MAIN",
            "loaderId": "L_MAIN_FAILED",
            "errorText": error_text,
        }));
    }
    nav.navigated = true;
    nav.probes_after_navigate = 0;
    if nav.stale_probes == 0 || nav.same_document {
        nav.url = params["url"].as_str().map(str::to_owned);
    } else {
        nav.pending_url = params["url"].as_str().map(str::to_owned);
    }
    if nav.same_document {
        return MockReply::ok(json!({ "frameId": "F_MAIN" }));
    }
    if nav.stale_probes == 0 {
        nav.document += 1;
    }
    MockReply::ok(json!({
        "frameId": "F_MAIN",
        "loaderId": "L_MAIN_NAVIGATED",
    }))
}

/// The main frame's committed `loaderId` for `Page.getFrameTree`, when a
/// navigation of this fixture committed one; `None` keeps the fixture's own.
/// Before the commit it counts as one of the `stale_probes`.
pub(super) fn frame_tree_loader(nav: &mut NavFixture) -> Option<&'static str> {
    if !nav.navigated || nav.same_document {
        return None;
    }
    if nav.stale_probes > 0 {
        stale_answer(nav);
        return None;
    }
    Some("L_MAIN_NAVIGATED")
}

/// One more answer from the old document; the navigation commits after the
/// last one.
fn stale_answer(nav: &mut NavFixture) {
    nav.stale_probes -= 1;
    if nav.stale_probes == 0 {
        nav.document += 1;
        nav.url = nav.pending_url.take();
    }
}

pub(super) fn probe(nav: &mut NavFixture, main_url: &str) -> MockReply {
    if !nav.navigated && nav.first_probe_fails {
        return MockReply::err(-32000, "Execution context was destroyed.");
    }
    if nav.navigated {
        nav.probes_after_navigate += 1;
    }
    if nav.navigated && nav.stale_probes > 0 {
        let reply = old_document(nav, main_url);
        stale_answer(nav);
        return reply;
    }
    let ready_state = if nav.document == 0 && !nav.same_document {
        "complete"
    } else if nav.states.len() > 1 {
        nav.states.pop_front().unwrap()
    } else {
        nav.states.front().copied().unwrap_or("complete")
    };
    MockReply::ok(json!({
        "result": {
            "type": "object",
            "value": {
                "ready_state": ready_state,
                "url": nav.url.clone().unwrap_or_else(|| main_url.to_owned()),
                "time_origin": 1000.0 + f64::from(nav.document),
            }
        }
    }))
}

fn old_document(nav: &NavFixture, main_url: &str) -> MockReply {
    MockReply::ok(json!({
        "result": {
            "type": "object",
            "value": {
                "ready_state": "complete",
                "url": nav.url.clone().unwrap_or_else(|| main_url.to_owned()),
                "time_origin": 1000.0 + f64::from(nav.document),
            }
        }
    }))
}

async fn navigate_with(f: &Fixture, extra: Value) -> (Value, bool, u128) {
    let (target, tab) = bind(f).await;
    let mut args = json!({
        "target_id": target,
        "tab_id": tab,
        "url": "https://fixture.test/next",
        "session": SESSION,
    });
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let started = Instant::now();
    let result = BrowserNavigateTool::new(f.engine.clone())
        .invoke(args)
        .await;
    let elapsed = started.elapsed().as_millis();
    (
        result.structured_content.clone().unwrap_or(Value::Null),
        result.is_error == Some(true),
        elapsed,
    )
}

fn probes_after_navigate(f: &Fixture) -> usize {
    f.state.lock().unwrap().nav.probes_after_navigate
}

#[tokio::test]
async fn navigate_waits_for_domcontentloaded_by_default() {
    let f = fixture_with(|st| {
        st.nav.states = VecDeque::from(["loading", "loading", "interactive", "complete"]);
    })
    .await;
    let (result, is_error, _) = navigate_with(&f, json!({})).await;
    assert!(!is_error, "{result}");
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["loaded"], true, "{result}");
    assert_eq!(result["wait_until"], "domcontentloaded", "{result}");
    assert_eq!(result["ready_state"], "interactive", "{result}");
    assert_eq!(result["url"], "https://fixture.test/next", "{result}");
    assert_eq!(result["refs_invalidated"], true, "{result}");
    assert_eq!(
        probes_after_navigate(&f),
        3,
        "two loading probes, then interactive"
    );
}

#[tokio::test]
async fn navigate_wait_until_load_waits_for_complete_and_commit_does_not_wait() {
    let f = fixture_with(|st| {
        st.nav.states = VecDeque::from(["loading", "interactive", "complete"]);
    })
    .await;
    let (result, _, _) = navigate_with(&f, json!({"wait_until": "load"})).await;
    assert_eq!(result["loaded"], true, "{result}");
    assert_eq!(result["ready_state"], "complete", "{result}");
    assert_eq!(probes_after_navigate(&f), 3);

    let f = fixture_with(|st| st.nav.states = VecDeque::from(["loading"])).await;
    let (result, _, _) = navigate_with(&f, json!({"wait_until": "commit"})).await;
    assert_eq!(result["loaded"], true, "{result}");
    assert_eq!(result["ready_state"], "loading", "{result}");
    assert_eq!(probes_after_navigate(&f), 1);
}

#[tokio::test]
async fn a_page_stuck_loading_times_out_without_stopping_the_load() {
    let f = fixture_with(|st| st.nav.states = VecDeque::from(["loading"])).await;
    let (result, is_error, elapsed) = navigate_with(&f, json!({"timeout_ms": 600})).await;
    assert!(!is_error, "a slow page is not an error: {result}");
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["loaded"], false, "{result}");
    assert_eq!(result["ready_state"], "loading", "{result}");
    assert_eq!(result["timeout_ms"], 600, "{result}");
    assert_eq!(result["next"], super::nav_wait::NOT_LOADED_NEXT, "{result}");
    assert!(
        elapsed >= 550,
        "returned after {elapsed} ms, before the timeout"
    );
    assert!(elapsed < 3_000, "took {elapsed} ms");
    assert!(probes_after_navigate(&f) >= 3, "it polled");
    assert!(
        recorded_calls(&f, "Page.stopLoading").is_empty(),
        "a timeout must not stop the page"
    );
}

#[tokio::test]
async fn the_old_document_finishing_does_not_end_the_wait() {
    // While Chromium commits the navigation the probe can still reach the
    // old, complete document. Only the new one may end the wait.
    let f = fixture_with(|st| {
        st.nav.stale_probes = 2;
        st.nav.states = VecDeque::from(["loading", "interactive"]);
    })
    .await;
    let (result, _, _) = navigate_with(&f, json!({})).await;
    assert_eq!(result["loaded"], true, "{result}");
    assert_eq!(result["ready_state"], "interactive", "{result}");
    assert_eq!(result["url"], "https://fixture.test/next", "{result}");
    assert_eq!(
        probes_after_navigate(&f),
        4,
        "two stale, loading, interactive"
    );
}

#[tokio::test]
async fn navigating_to_the_current_url_waits_for_the_new_document() {
    // Same URL before and after (a reload by navigate): only
    // `performance.timeOrigin` tells the old, complete document apart.
    let f = fixture_with(|st| {
        st.nav.stale_probes = 2;
        st.nav.states = VecDeque::from(["loading", "interactive"]);
    })
    .await;
    let (result, _, _) = navigate_with(
        &f,
        json!({ "url": "https://fixture.test/", "timeout_ms": 1000 }),
    )
    .await;
    assert_eq!(result["loaded"], true, "{result}");
    assert_eq!(result["ready_state"], "interactive", "{result}");
    assert_eq!(result["url"], "https://fixture.test/", "{result}");
    assert_eq!(
        probes_after_navigate(&f),
        4,
        "two stale, loading, interactive"
    );
}

#[tokio::test]
async fn an_unanswered_first_probe_waits_for_the_committed_loader() {
    // Without the first probe the old document cannot be recognised by its
    // probe; its `complete` must not end the wait (#550 F2c verifier F1).
    let f = fixture_with(|st| {
        st.nav.first_probe_fails = true;
        st.nav.stale_probes = 2;
        st.nav.states = VecDeque::from(["loading", "interactive"]);
    })
    .await;
    let (result, _, _) = navigate_with(&f, json!({ "timeout_ms": 2000 })).await;
    assert_eq!(result["loaded"], true, "{result}");
    assert_eq!(result["ready_state"], "interactive", "{result}");
    assert_eq!(result["url"], "https://fixture.test/next", "{result}");
    assert_eq!(
        probes_after_navigate(&f),
        2,
        "the old document is not probed: loading, interactive"
    );
}

#[tokio::test]
async fn an_unanswered_first_probe_and_no_commit_is_not_loaded() {
    let f = fixture_with(|st| {
        st.nav.first_probe_fails = true;
        st.nav.stale_probes = u32::MAX;
    })
    .await;
    let (result, is_error, elapsed) = navigate_with(&f, json!({ "timeout_ms": 600 })).await;
    assert!(!is_error, "{result}");
    assert_eq!(result["loaded"], false, "{result}");
    assert_eq!(
        result["ready_state"],
        Value::Null,
        "the old document's state is not reported: {result}"
    );
    assert_eq!(result["url"], "https://fixture.test/next", "{result}");
    assert!(elapsed >= 550, "returned after {elapsed} ms");
}

#[tokio::test]
async fn a_same_document_navigation_returns_without_a_new_document() {
    let f = fixture_with(|st| st.nav.same_document = true).await;
    let (result, _, elapsed) = navigate_with(&f, json!({})).await;
    assert_eq!(result["loaded"], true, "{result}");
    assert_eq!(result["ready_state"], "complete", "{result}");
    assert!(elapsed < 1_000, "took {elapsed} ms");
}

#[tokio::test]
async fn an_error_text_is_navigation_not_committed() {
    let f = fixture_with(|st| st.nav.error_text = Some("net::ERR_NAME_NOT_RESOLVED")).await;
    let (result, is_error, _) = navigate_with(&f, json!({})).await;
    assert!(is_error, "{result}");
    assert_eq!(result["code"], "navigation_not_committed", "{result}");
    assert_eq!(
        result["error_text"], "net::ERR_NAME_NOT_RESOLVED",
        "{result}"
    );
    assert_eq!(
        result["next"],
        super::nav_wait::NOT_COMMITTED_NEXT,
        "{result}"
    );
    assert_eq!(
        probes_after_navigate(&f),
        0,
        "no wait after a failed address"
    );
}

#[tokio::test]
async fn bad_wait_options_are_refused_before_navigating() {
    let f = fixture_with(|_| {}).await;
    let (_, is_error, _) = navigate_with(&f, json!({"wait_until": "networkidle"})).await;
    assert!(is_error);
    let (_, is_error, _) = navigate_with(&f, json!({"timeout_ms": 600_000})).await;
    assert!(is_error);
    assert!(recorded_calls(&f, "Page.navigate").is_empty());
}

#[tokio::test]
async fn state_and_find_report_the_ready_state() {
    let f = fixture_with(|st| st.nav.states = VecDeque::from(["interactive"])).await;
    let (target, tab) = bind(&f).await;
    let snap = semantic_snapshot(&f, &target, &tab).await;
    assert_eq!(snap["page"]["ready_state"], "complete", "{snap}");

    let navigated = BrowserNavigateTool::new(f.engine.clone())
        .invoke(json!({
            "target_id": target, "tab_id": tab, "url": "https://fixture.test/next",
            "session": SESSION,
        }))
        .await;
    assert_eq!(structured(&navigated)["ready_state"], "interactive");
    let snap = semantic_snapshot(&f, &target, &tab).await;
    assert_eq!(snap["page"]["ready_state"], "interactive", "{snap}");
    let found = find(
        &f,
        &target,
        &tab,
        json!({"query": "no such thing", "scroll": false}),
    )
    .await;
    assert_eq!(found["match"], "none", "{found}");
    assert_eq!(found["ready_state"], "interactive", "{found}");
}

#[test]
fn a_typed_value_reads_back_in_the_semantic_outline() {
    // browser_type's recovery hints say to read the field back with
    // get_browser_state. dom_refs_v1 refs carry no value; semantic_v2 lines
    // carry the accessibility value Chromium reports for the field, and the
    // host always asks for semantic_v2 (#550 F2b finding 1).
    let dom = build_dom_index(&json!({
        "nodeType": 9, "documentURL": "https://fixture.test/",
        "children": [{"nodeType": 1, "nodeName": "INPUT", "backendNodeId": 5,
                      "attributes": ["aria-label", "City"]}]
    }));
    let ax = json!({"nodes": [
        {"nodeId": "root", "ignored": false, "role": {"value": "RootWebArea"},
         "childIds": ["city"]},
        {"nodeId": "city", "parentId": "root", "ignored": false,
         "backendDOMNodeId": 5, "role": {"value": "textbox"},
         "name": {"value": "City"}, "value": {"type": "string", "value": "abc"},
         "properties": [{"name": "editable", "value": {"type": "token", "value": "plaintext"}}]}
    ]});
    let document = compose_accessibility_tree(
        &ax,
        &dom,
        &LayoutIndex::default(),
        &Viewport::default(),
        FrameRef::main_unproven(),
    );
    let page = document.page(0, DEFAULT_SEMANTIC_NODE_BUDGET, None, None);
    assert!(
        page.outline.starts_with("- textbox \"City\": abc"),
        "{}",
        page.outline
    );
    assert!(!page.outline.contains("href="), "{}", page.outline);
}

fn link_page(links: usize, href: &str) -> (Value, Value) {
    let mut dom_children = Vec::new();
    let mut ax_nodes = vec![json!({
        "nodeId": "root", "ignored": false, "role": {"value": "RootWebArea"},
        "childIds": (0..links).map(|i| format!("a{i}")).collect::<Vec<_>>(),
    })];
    for i in 0..links {
        let backend = 10 + i as i64;
        dom_children.push(json!({
            "nodeType": 1, "nodeName": "A", "backendNodeId": backend,
            "attributes": ["href", format!("{href}{i}#frag")],
        }));
        ax_nodes.push(json!({
            "nodeId": format!("a{i}"), "parentId": "root", "ignored": false,
            "backendDOMNodeId": backend, "role": {"value": "link"},
            "name": {"value": format!("Result {i}")},
        }));
    }
    (
        json!({
            "nodeType": 9, "documentURL": "https://shop.test/list?q=1",
            "baseURL": "https://shop.test/list?q=1", "children": dom_children,
        }),
        json!({ "nodes": ax_nodes }),
    )
}

#[test]
fn link_lines_carry_the_resolved_href_without_its_fragment() {
    let (dom, ax) = link_page(2, "item/");
    let document = compose_accessibility_tree(
        &ax,
        &build_dom_index(&dom),
        &LayoutIndex::default(),
        &Viewport::default(),
        FrameRef::main_unproven(),
    );
    let page = document.page(0, DEFAULT_SEMANTIC_NODE_BUDGET, None, None);
    assert!(
        page.outline
            .contains("- link \"Result 0\" href=https://shop.test/item/0\n"),
        "{}",
        page.outline
    );
    assert!(
        page.outline
            .ends_with("- link \"Result 1\" href=https://shop.test/item/1"),
        "{}",
        page.outline
    );
}

#[test]
fn long_hrefs_keep_the_outline_within_its_budget() {
    let long = format!("https://shop.test/{}?", "p".repeat(2_000));
    let (dom, ax) = link_page(DEFAULT_SEMANTIC_NODE_BUDGET + 50, &long);
    let document = compose_accessibility_tree(
        &ax,
        &build_dom_index(&dom),
        &LayoutIndex::default(),
        &Viewport::default(),
        FrameRef::main_unproven(),
    );
    let page = document.page(0, DEFAULT_SEMANTIC_NODE_BUDGET, None, None);
    assert_eq!(page.selected_nodes, DEFAULT_SEMANTIC_NODE_BUDGET);
    let lines: Vec<&str> = page.outline.lines().collect();
    assert_eq!(lines.len(), DEFAULT_SEMANTIC_NODE_BUDGET);
    for line in lines {
        let href = line.split(" href=").nth(1).expect(line);
        assert!(
            href.chars().count() <= super::outline_href::MAX_HREF_CHARS,
            "{href}"
        );
    }
    // Every line stays bounded: role, a short name and at most 160 href chars.
    assert!(page.outline.len() < DEFAULT_SEMANTIC_NODE_BUDGET * 220);
}
