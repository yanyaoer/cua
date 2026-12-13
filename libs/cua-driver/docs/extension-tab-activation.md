# Focusing a task's browser tab on linux-sbx

The host assigns a distinct driver session to each task. Prepare and bind the
existing profile in that session, then keep the `target_id` and the `tab_id`
returned by `browser_tab` with `action` set to `open`. End the session when the
task finishes so the driver retires and closes its tabs. A shared tab returned
by `list` is never eligible for activation.

Keep this call in the trusted host's handover path. Expose only the individually
allowed browser actions to the model. The raw driver tool accepts this request
under the `browser_bound_input` adapter with action class `tab_activate`.

```json
{"action":"activate","session":"task-a","target_id":"<binding>","tab_id":"<owned tab>"}
```

The driver resolves the binding within the session, checks current ownership,
and sends `tab.activate` to that extension endpoint. Success returns `status`
of `ok`, `activated` of `true`, and the same target and tab IDs. No new tab is
created. No snapshot is taken.

Treat a missing action in the driver schema or `extension_bridge_required` as
unsupported. A missing tab or `tab_gone` yields `browser_tab_not_found`.
`tab_not_owned_by_session` rejects shared or retired tabs still in the binding.
Stale bindings require a fresh bind. `tab_activate_timeout` means focus may
already have changed. Other extension failures return `tab_activate_failed`.
Continue handover on failure without retrying or selecting a different tab.
