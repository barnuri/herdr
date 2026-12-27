use super::*;
use serde_json::json;

fn inventory(addresses: &[&str]) -> Inventory {
    let terminals: Vec<_> = addresses
        .iter()
        .map(|address| json!({"address":address,"state":"live"}))
        .collect();
    serde_json::from_value(json!({"terminals": terminals})).unwrap()
}

#[test]
fn keeps_visible_local_terminals_in_app_order() {
    let layout = serde_json::from_value(json!({"spaces":[
        {"id":"remote","machine":"pc","name":"other","tabs":[
            {"id":"r","name":"remote","terminals":[{"terminal":"t1"}]}]},
        {"id":"sp-1","name":"repo","machine":null,"tabs":[
            {"id":"tb_a","name":"build","terminals":[
                {"terminal":"t2","app":"opencode","status":"working"},
                {"terminal":"pc/t1"},{"terminal":"t3"},{"terminal":"t4"},
                {"terminal":"t5"},{"terminal":"t6"},{"terminal":"t7"},{"terminal":"t1"}]},
            {"id":"tb_b","name":"2","terminals":[{"terminal":"ta"}]},
            {"id":"tb_c","name":"Welcome","terminals":[]}]}
    ]}))
    .unwrap();
    let mut core = inventory(&["t1", "t2", "t3", "t4", "t5", "t6", "pc/t1", "ta"]);
    core.terminals[0].agent = Some("sh".into());
    core.terminals[5].state = "finished".into();
    core.terminals[7].agent = Some("codex".into());
    core.terminals[7].status = Some("blocked".into());
    let result = snapshot(
        layout,
        core,
        [inventory(&["t3"]), inventory(&["t4"]), inventory(&["t5"])],
    )
    .unwrap();
    assert_eq!(result.spaces.len(), 1);
    let space = &result.spaces[0];
    assert_eq!(space.id, "sp-1");
    assert_eq!(space.name, "repo");
    assert_eq!(space.tabs.len(), 2);
    let tab = &space.tabs[0];
    assert_eq!(tab.id, "tb_a");
    assert_eq!(tab.name, "build");
    assert_eq!(tab.terminals.len(), 2);
    assert_eq!(tab.terminals[0].address, "t2");
    assert_eq!(tab.terminals[0].agent.as_deref(), Some("opencode"));
    assert_eq!(tab.terminals[0].status.as_deref(), Some("working"));
    assert_eq!(tab.terminals[1].address, "t1");
    assert!(tab.terminals[1].agent.is_none());
    assert!(space.tabs[1].name.is_empty());
    let fallback = &space.tabs[1].terminals[0];
    assert_eq!(fallback.agent.as_deref(), Some("codex"));
    assert_eq!(fallback.status.as_deref(), Some("blocked"));
}

#[test]
fn incomplete_listings_are_errors() {
    for value in [
        json!({}),
        json!({"spaces":[{"id":"a","name":"x"}]}),
        json!({"spaces":[{"id":"a","name":"x","tabs":[{"id":"b","name":"y"}]}]}),
    ] {
        assert!(serde_json::from_value::<Layout>(value).is_err());
    }
    for value in [
        json!({}),
        json!({"terminals":[{"address":"t1"}]}),
        json!({"terminals":[{"state":"live"}]}),
    ] {
        assert!(serde_json::from_value::<Inventory>(value).is_err());
    }
}

#[test]
fn rejects_ambiguous_ids_and_invalid_addresses() {
    let mut ids = HashSet::new();
    check_id("sp1", &mut ids).unwrap();
    for id in ["sp1", "", "a b"] {
        assert!(check_id(id, &mut ids).is_err());
    }
    for address in ["", "t", "--help", "t1 x"] {
        assert!(local_address(address).is_err());
    }
}

#[tokio::test]
async fn unavailable_binary_fails_collection() {
    let error = listing::<Inventory>(OsStr::new("herdr-missing-test-binary"), &["ls"])
        .await
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

#[test]
fn groups_unplaced_live_terminals_by_folder() {
    let layout = serde_json::from_value(json!({"spaces":[
        {"id":"sp-1","name":"repo","tabs":[{"id":"tb_a","name":"a","terminals":[{"terminal":"t1"}]}]}
    ]}))
    .unwrap();
    let core = serde_json::from_value(json!({"terminals":[
        {"address":"t1","state":"live","cwd":"/x/repo"},
        {"address":"t2","state":"live","agent":"opencode","status":"idle","cwd":"/x/keystone"},
        {"address":"t3","state":"live","agent":"zsh","cwd":"/x/keystone"},
        {"address":"t4","state":"live","cwd":"/x/orch"},
        {"address":"t5","state":"finished","cwd":"/x/keystone"}
    ]}))
    .unwrap();
    let result = snapshot(layout, core, [inventory(&["t4"]), inventory(&[]), inventory(&[])]).unwrap();
    assert_eq!(result.spaces.len(), 2);
    let space = &result.spaces[1];
    assert_eq!(space.id, "hc-_x_keystone");
    assert_eq!(space.name, "keystone");
    let addresses: Vec<_> = space.tabs.iter().map(|t| t.terminals[0].address.as_str()).collect();
    assert_eq!(addresses, ["t2", "t3"]);
    assert_eq!(space.tabs[0].terminals[0].agent.as_deref(), Some("opencode"));
    assert!(space.tabs[1].terminals[0].agent.is_none());
}
