use engram::config::Config;
use engram::mcp::handle_rpc_checked;
use serde_json::{json, Value};
use tempfile::TempDir;

#[test]
fn compact_catalog_preserves_search_defaults_and_opt_in_guidance() {
    let kb = TempDir::new().unwrap();
    let cfg = Config {
        sources_only: true,
        ..Config::default()
    };
    let listed = handle_rpc_checked(&cfg, kb.path(), "tools/list", &json!({})).unwrap();
    let tools = listed["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 10);
    // The compact JSON was 12,932 bytes in v2.0.0. Check growth without a tokenizer dependency.
    let bytes = serde_json::to_vec(tools).unwrap().len();
    assert!(bytes <= 9_000, "tools/list grew to {bytes} bytes");

    let properties = |name: &str| {
        &tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"]["properties"]
    };
    let search = properties("engram_search");
    assert_eq!(search["limit"]["default"], 1);
    assert_eq!(search["limit"]["minimum"], 1);
    assert_eq!(search["limit"]["maximum"], 20);
    assert_eq!(search["offset"]["default"], 0);
    assert_eq!(search["use_synonyms"]["default"], true);

    let opt_in = |flag: &Value| {
        flag["description"]
            .as_str()
            .unwrap()
            .contains("explicit user request")
    };
    for name in [
        "engram_recall",
        "engram_search",
        "engram_context",
        "engram_decisions",
        "engram_inbox",
        "engram_show",
        "engram_read_topic",
        "engram_related",
    ] {
        let gate = &properties(name)["force_gate"];
        assert_eq!(gate["default"], false, "{name}");
        assert!(opt_in(gate), "{name}");
    }
    assert!(opt_in(&properties("engram_read_topic")["force_full"]));
    let any = &properties("engram_inbox")["any_term"];
    assert_eq!(any["default"], false);
    assert!(opt_in(any));
    assert!(any["description"]
        .as_str()
        .unwrap()
        .contains("never as fallback"));
}
