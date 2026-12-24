use super::*;
use crate::workspace::Workspace;

fn app() -> App {
    let (_, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(
        &crate::config::Config::default(),
        crate::app::AppPolicy::TEST,
        None,
        rx,
        crate::api::EventHub::default(),
    );
    app.state.workspaces.push(Workspace::test_new("local"));
    app.state.active = Some(0);
    app.state.ensure_test_terminals();
    app
}

fn spawn(_: &App, _: PaneId, _: &[String]) -> io::Result<TerminalRuntime> {
    Ok(TerminalRuntime::test_with_screen_bytes(80, 24, b""))
}

fn snapshot() -> Snapshot {
    Snapshot {
        spaces: vec![Space {
            id: "s".into(),
            name: "space".into(),
            tabs: vec![Tab {
                id: "t".into(),
                name: "tab".into(),
                terminals: ["one", "two", "one"]
                    .map(|address| Terminal {
                        address: address.into(),
                        ..Default::default()
                    })
                    .to_vec(),
            }],
        }],
    }
}

#[tokio::test]
async fn stale_snapshot_waits_for_desktop_to_adopt_new_shells() {
    let mut app = app();
    let snapshot = snapshot();
    let mut pending = app.apply_hc(&snapshot, &Bindings::new(), spawn, |_| true);
    for binding in pending.values_mut() {
        binding.pending_until = Some(now_seconds() + 30);
    }
    assert_eq!(
        app.apply_hc(&Snapshot::default(), &pending, spawn, |_| true),
        pending
    );
    let adopted = app.apply_hc(&snapshot, &pending, spawn, |_| true);
    assert_eq!(adopted.len(), 2);
    assert!(adopted.values().all(|b| b.pending_until.is_none()));
    assert!(app
        .apply_hc(&Snapshot::default(), &adopted, spawn, |_| true)
        .is_empty());
}

#[tokio::test]
async fn repeated_snapshots_keep_focus_and_local_tabs() {
    let mut app = app();
    let local = app.state.workspaces[0].focused_pane_id();
    let mut snapshot = snapshot();
    let old = app.apply_hc(&snapshot, &Bindings::new(), spawn, |_| true);
    assert_eq!(old.len(), 2);
    assert_eq!(app.state.workspaces.len(), 2);
    assert_eq!(app.state.workspaces[1].tabs[0].panes.len(), 2);
    let local_tab = app.state.workspaces[1].test_add_tab(Some("mine"));
    app.state.workspaces[1].active_tab = local_tab;
    app.state.ensure_test_terminals();
    snapshot.spaces[0].name = "updated".into();
    snapshot.spaces[0].tabs[0].name = "updated tab".into();
    let new = app.apply_hc(
        &snapshot,
        &old,
        |_, _, _| panic!("duplicate attachment"),
        |_| true,
    );
    assert_eq!(old, new);
    assert_eq!(
        app.state.workspaces[1].custom_name.as_deref(),
        Some("updated")
    );
    assert_eq!(
        app.state.workspaces[1].tabs[0].custom_name.as_deref(),
        Some("updated tab")
    );
    assert!(app
        .apply_hc(&Snapshot::default(), &new, spawn, |_| true)
        .is_empty());
    assert_eq!(app.state.workspaces[1].tabs.len(), 1);
    assert_eq!(
        app.state.workspaces[1].tabs[0].custom_name.as_deref(),
        Some("mine")
    );
    assert_eq!(app.state.active, Some(0));
    assert_eq!(app.state.workspaces[0].focused_pane_id(), local);
    app.state.assert_invariants_for_test();
}

#[tokio::test]
async fn moves_keep_terminal_identity_and_update_agent() {
    let mut app = app();
    let mut snapshot = snapshot();
    let old = app.apply_hc(&snapshot, &Bindings::new(), spawn, |_| true);
    let (_, pane) = app.parse_pane_id(&old["one"].pane_id).unwrap();
    app.state.focus_pane_in_workspace(1, pane);
    let terminal_id = app.state.workspaces[1].terminal_id(pane).unwrap().clone();
    snapshot.spaces[0].tabs[0].terminals.truncate(2);
    let mut terminal = snapshot.spaces[0].tabs[0].terminals.remove(0);
    terminal.agent = Some("opencode".into());
    terminal.status = Some("working".into());
    snapshot.spaces.push(Space {
        id: "other".into(),
        name: "other".into(),
        tabs: vec![Tab {
            id: "new".into(),
            name: "new".into(),
            terminals: vec![terminal],
        }],
    });
    let next = app.apply_hc(
        &snapshot,
        &old,
        |_, _, _| panic!("move spawned a runtime"),
        |_| true,
    );
    assert_eq!(next["one"].space, "other");
    let (wi, moved) = app.parse_pane_id(&next["one"].pane_id).unwrap();
    assert_eq!(pane, moved);
    assert_eq!(app.state.active, Some(wi));
    assert_eq!(
        app.state.workspaces[wi].terminal_id(pane),
        Some(&terminal_id)
    );
    assert_eq!(app.state.terminals[&terminal_id].state, AgentState::Working);
    for (status, seen) in [("done", false), ("idle", true), ("done", false)] {
        snapshot.spaces[1].tabs[0].terminals[0].status = Some(status.into());
        app.apply_hc(&snapshot, &next, spawn, |_| true);
        assert_eq!(app.find_pane(pane).unwrap().1.seen, seen);
    }
    snapshot.spaces[1].tabs[0].terminals[0].agent = None;
    app.apply_hc(&snapshot, &next, spawn, |_| true);
    assert!(app.state.terminals[&terminal_id].hook_authority.is_none());
    app.state.assert_invariants_for_test();
}

#[tokio::test]
async fn restored_shell_is_never_closed_or_reused() {
    let mut app = app();
    let snapshot = snapshot();
    let old = app.apply_hc(&snapshot, &Bindings::new(), spawn, |_| true);
    let (wi, pane) = app.parse_pane_id(&old["one"].pane_id).unwrap();
    let id = app.state.workspaces[wi].terminal_id(pane).unwrap().clone();
    app.state.terminals.get_mut(&id).unwrap().launch_argv = None;
    let next = app.apply_hc(&snapshot, &old, spawn, |_| true);
    assert_ne!(next["one"].pane_id, old["one"].pane_id);
    app.apply_hc(&Snapshot::default(), &next, spawn, |_| true);
    assert_eq!(app.state.workspaces[wi].terminal_id(pane), Some(&id));
    app.state.assert_invariants_for_test();
}

#[tokio::test]
async fn failed_restore_retries_in_place_after_sidecar_reload() {
    let mut app = app();
    let mut snapshot = snapshot();
    snapshot.spaces[0].tabs[0].name.clear();
    let bindings = app.apply_hc(&snapshot, &Bindings::new(), spawn, |_| true);
    let file = std::env::temp_dir().join(format!(
        "herdr-hc-sync-{}-{}.json",
        std::process::id(),
        crate::workspace::generate_workspace_id()
    ));
    save(&file, &bindings).unwrap();
    let old = read(&file).unwrap();
    std::fs::remove_file(file).unwrap();
    let (wi, pane) = app.parse_pane_id(&old["one"].pane_id).unwrap();
    assert_eq!(
        app.state.workspaces[wi].tab_display_name(0).as_deref(),
        Some("1")
    );
    let id = app.state.workspaces[wi].terminal_id(pane).unwrap().clone();
    app.terminal_runtimes.remove(&id).unwrap().shutdown();
    app.state.terminals.get_mut(&id).unwrap().restore_error = Some("offline".into());
    let retry = app.apply_hc(
        &snapshot,
        &old,
        |_, _, _| Err(io::ErrorKind::NotConnected.into()),
        |_| true,
    );
    assert_eq!(retry, old);
    let new = app.apply_hc(&snapshot, &retry, spawn, |_| true);
    assert_eq!(new, old);
    assert!(app.terminal_runtimes.get(&id).is_some());
    assert!(app.state.terminals[&id].restore_error.is_none());
    app.state.assert_invariants_for_test();
}

#[tokio::test]
async fn unowned_viewers_and_local_runtimes_are_untouched() {
    let mut app = app();
    let snapshot = snapshot();
    let old = app.apply_hc(&snapshot, &Bindings::new(), spawn, |_| true);
    let next = app.apply_hc(
        &snapshot,
        &Bindings::new(),
        |_, _, _| panic!("duplicated manual viewer"),
        |_| true,
    );
    assert!(next.is_empty());
    app.apply_hc(&Snapshot::default(), &old, spawn, |_| false);
    for binding in old.values() {
        assert!(app.parse_current_public_pane_id(&binding.pane_id).is_some());
    }
    app.state.assert_invariants_for_test();
}

#[tokio::test]
async fn zoom_defers_move_and_mixed_tab_removal_keeps_local_pane() {
    let mut app = app();
    let mut snapshot = snapshot();
    let old = app.apply_hc(&snapshot, &Bindings::new(), spawn, |_| true);
    let (wi, pane) = app.parse_pane_id(&old["one"].pane_id).unwrap();
    let local = app.state.workspaces[wi].test_split(ratatui::layout::Direction::Vertical);
    app.state.ensure_test_terminals();
    app.state.focus_pane_in_workspace(wi, local);
    app.state.workspaces[wi].tabs[0].zoomed = true;
    snapshot.spaces[0].tabs[0].terminals.truncate(2);
    let terminal = snapshot.spaces[0].tabs[0].terminals.remove(0);
    snapshot.spaces[0].tabs.push(Tab {
        id: "other".into(),
        name: "other".into(),
        terminals: vec![terminal],
    });
    let deferred = app.apply_hc(&snapshot, &old, spawn, |_| true);
    assert_eq!(deferred, old);
    app.state.workspaces[wi].tabs[0].zoomed = false;
    let moved = app.apply_hc(&snapshot, &deferred, spawn, |_| true);
    assert_eq!(moved["one"].tab, "other");
    assert_eq!(
        app.state.workspaces[wi].find_tab_index_for_pane(pane),
        Some(1)
    );
    app.apply_hc(&Snapshot::default(), &moved, spawn, |_| true);
    assert_eq!(app.state.workspaces[wi].focused_pane_id(), Some(local));
    assert_eq!(app.state.workspaces[wi].tabs.len(), 1);
    app.state.assert_invariants_for_test();
}
